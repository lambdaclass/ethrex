//! A persistent cache of account states and storage slots at the state after the last block
//! applied to it.
//!
//! A block's [`CachingDatabase`](ethrex_vm::backends::CachingDatabase) holds what that block
//! reads and goes away with it. [`FlatStateCache`] stays: a block that extends the state it holds
//! reads from it and fills it, and once the block is validated its state changes are applied
//! to it, so the next block starts from what the earlier ones read and wrote.
//!
//! # Layout
//!
//! Slots and accounts are each spread over [`SHARD_COUNT`] shards, every shard behind its own
//! `RwLock` on its own cache line. A key is hashed once with the cache's seeded hasher: the top
//! 8 bits pick the shard, and the shard's `HashTable` of slab positions is probed with the same
//! hash rotated by 8 bits. hashbrown tags entries with the top 7 bits of the hash it is given and
//! picks buckets from the low bits, so the rotation keeps every entry of a shard from carrying
//! the same tag. Entries sit in a slab that grows on demand up to the shard's share of the byte
//! budget, which counts the capacity of the slab and of its metadata and the table's
//! allocation. The table is sized for twice the entries the slab can hold, so the tombstones
//! eviction leaves are cleared by an in-place rehash and the table never grows past its share.
//!
//! Eviction is SIEVE with a 2-bit count per entry: a hit raises the count, saturating at 3,
//! under the read lock, and the hand lowers counts as it sweeps, evicting the first entry it
//! finds at 0. An entry read a few times outlives a sweep of keys read once.
//!
//! # Staying at one state
//!
//! The cache describes the state after the block `tip`. `epoch` is a sequence lock: even while
//! the cache is stable, odd while a block's changes, an unwind or a clear are being applied. A
//! [`FlatStateView`] pins the even epoch it was created at. A read checks the epoch before and
//! after looking a key up, and a fill checks it before and again under the shard's write lock,
//! the lock any change to that shard takes. So a read never returns a value from another state,
//! and a value read from the store at the pinned state never lands once the cache has moved on.
//!
//! A slot is cached with its account's wipe generation and is visible only while the account
//! still has that generation. Clearing an account's storage gives it a fresh generation, which
//! hides every slot cached for it at once. Generations are never reused, so an unwind can bring
//! an old one back without exposing slots cached under a later one.
//!
//! # Following the chain
//!
//! Each applied block leaves an [`UndoBlock`] in a ring of the last [`UNDO_DEPTH`]: what each
//! key the block changed held before it, present or not. A block whose parent is one of the
//! states in the ring runs on a read-only [`ForkOverlay`] that puts those entries in front of
//! the cache. A block whose parent is a block seen off the tip moves the cache to that branch:
//! it unwinds to where the branch leaves and applies the branch's blocks. A block whose parent
//! the cache cannot reach and that extends the canonical chain empties it.

use std::collections::VecDeque;
use std::fmt;
use std::hash::BuildHasher;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockWriteGuard};

use ethrex_common::constants::EMPTY_TRIE_HASH;
use ethrex_common::seeded_hash::{SeededHashMap, SeededState};
use ethrex_common::types::block_access_list::{
    AccountChanges, BalanceChange, BlockAccessList, CodeChange, NonceChange, SlotChange,
    StorageChange, synthesize_bal_updates,
};
use ethrex_common::types::{AccountInfo, AccountState, AccountUpdate, Fork};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, H256, U256};
pub use ethrex_storage::FlatStateCacheBudget;
use ethrex_vm::backends::{FlatAccount, FlatStateLayer};
use hashbrown::HashTable;
use tracing::debug;

/// Shards per entry kind. The shard is picked from the top 8 bits of a key's hash.
pub const SHARD_COUNT: usize = 256;

/// Most applied blocks the cache can unwind, or run a block forked off, without emptying.
pub const UNDO_DEPTH: usize = 64;

/// Most bytes the undo ring keeps. The oldest blocks leave first when a run of large blocks
/// would exceed it, shortening how far the cache can unwind.
pub const UNDO_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Most recent blocks whose changes the cache keeps, applied or not, so it can move to a branch
/// made of them.
const KNOWN_BLOCKS: usize = 8;

/// Most validated blocks waiting to be applied. Past it a block is dropped, and the cache
/// empties itself at the next block it cannot reach.
const MAX_QUEUED: usize = 64;

/// Most bytes, as [`changes_bytes`] counts them, the validated blocks waiting to be applied
/// may hold. Past it a block is dropped, as past [`MAX_QUEUED`].
const MAX_QUEUED_BYTES: usize = 32 * 1024 * 1024;

/// Most bytes, as [`changes_bytes`] counts them, the recent blocks kept for a move to their
/// branch may hold. The oldest leave first.
const KNOWN_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Most accounts with a wipe generation. Past it, once a block is applied, every cached slot,
/// the generations and the undo ring are dropped, which keeps the map bounded. Storage clears
/// are rare since Cancun limited `SELFDESTRUCT`, so this mostly bounds replays of older blocks.
const WIPE_GENS_MAX_ENTRIES: usize = 4096;

/// Entries a slab first grows to.
const MIN_SLAB_ENTRIES: usize = 16;

/// Metadata bit marking a slab position as holding an entry.
const OCCUPIED: u8 = 0x80;
/// Metadata bits holding an entry's SIEVE count.
const COUNT_MASK: u8 = 0x03;

/// [`AccountEntry::flags`] bit of an account that does not exist at the cached state.
const ACCOUNT_ABSENT: u32 = 1;

/// What a block changed, applied to the cache once the block is validated and stored.
#[derive(Debug)]
pub struct BlockStateChanges {
    pub block_hash: H256,
    pub parent_hash: H256,
    pub fork: Fork,
    /// [`FlatStateCache::generation`] when the block began executing. Changes taken before
    /// the cache was last emptied are dropped instead of applied.
    pub generation: u64,
    pub changes: StateChanges,
    /// `(keccak(address), storage root)` of every account whose storage merkleization resolved:
    /// the root it wrote into the account's state trie leaf.
    pub storage_roots: Vec<(H256, H256)>,
    /// Storage roots at the parent state of accounts the block removed or whose storage it
    /// cleared, where the block's cache held the account.
    pub prior_storage_roots: Vec<(Address, H256)>,
}

/// A block's state changes, as execution recorded them or as its access list states them.
#[derive(Debug)]
pub enum StateChanges {
    /// The state changes of each transaction and system call, in execution order.
    Updates(Vec<AccountUpdate>),
    /// The block's access list, whose post-values cover every change the block made.
    AccessList(Arc<BlockAccessList>),
}

/// Crate-internal representation of a block's state changes, keeping the shared per-transaction
/// batch representation private so [`StateChanges`] stays source-compatible for external callers.
#[derive(Debug)]
pub(crate) struct InternalBlockStateChanges {
    pub(crate) block_hash: H256,
    pub(crate) parent_hash: H256,
    pub(crate) fork: Fork,
    pub(crate) generation: u64,
    pub(crate) changes: InternalStateChanges,
    pub(crate) storage_roots: Vec<(H256, H256)>,
    pub(crate) prior_storage_roots: Vec<(Address, H256)>,
}

/// Crate-internal variant of [`StateChanges`] that also accepts tight `Arc<[AccountUpdate]>`
/// batches shared with the streaming merkleizer.
#[derive(Debug)]
pub(crate) enum InternalStateChanges {
    Updates(Vec<AccountUpdate>),
    BatchedUpdates(Vec<Arc<[AccountUpdate]>>),
    AccessList(Arc<BlockAccessList>),
}

impl From<BlockStateChanges> for InternalBlockStateChanges {
    fn from(value: BlockStateChanges) -> Self {
        let changes = match value.changes {
            StateChanges::Updates(updates) => InternalStateChanges::Updates(updates),
            StateChanges::AccessList(bal) => InternalStateChanges::AccessList(bal),
        };
        Self {
            block_hash: value.block_hash,
            parent_hash: value.parent_hash,
            fork: value.fork,
            generation: value.generation,
            changes,
            storage_roots: value.storage_roots,
            prior_storage_roots: value.prior_storage_roots,
        }
    }
}

/// A slab entry, keyed by [`Keyed::Key`].
trait Keyed: Copy {
    type Key: Copy + Eq;
    fn key(&self) -> Self::Key;
}

/// A cached storage slot. The value of an absent or zeroed slot is cached as zero too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SlotEntry {
    address: [u8; 20],
    /// The account's wipe generation when the slot was cached; see the module docs.
    wipe_gen: u32,
    slot: [u8; 32],
    /// Native little-endian limbs (`U256.0`), avoiding big-endian byte swaps on hits and fills.
    value: [u64; 4],
}

const _: () = assert!(size_of::<SlotEntry>() == 88);

impl Keyed for SlotEntry {
    type Key = ([u8; 20], [u8; 32]);

    fn key(&self) -> Self::Key {
        (self.address, self.slot)
    }
}

/// A cached account state. An absent account is cached as the default state.
#[derive(Clone, Copy, Debug, PartialEq)]
struct AccountEntry {
    address: [u8; 20],
    flags: u32,
    /// `keccak(address)`, kept so a slot read for the account does not hash the address again.
    hashed_address: [u8; 32],
    state: AccountState,
}

impl Keyed for AccountEntry {
    type Key = [u8; 20];

    fn key(&self) -> Self::Key {
        self.address
    }
}

impl AccountEntry {
    fn with_hash(address: Address, hashed_address: H256, state: AccountState) -> Self {
        let flags = if state == AccountState::default() {
            ACCOUNT_ABSENT
        } else {
            0
        };
        Self {
            address: address.0,
            flags,
            hashed_address: hashed_address.0,
            state,
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Run by this thread right after a read's or fill's first epoch check, so a test can move
    /// the cache inside that window.
    static AFTER_EPOCH_CHECK: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs [`AFTER_EPOCH_CHECK`]; nothing outside tests.
#[inline(always)]
fn pause_after_epoch_check() {
    #[cfg(test)]
    AFTER_EPOCH_CHECK.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook();
        }
    });
}

#[cfg(test)]
thread_local! {
    /// Set by a test to make this thread's next account write while applying a block panic,
    /// with the shard's write lock held.
    static PANIC_WHILE_APPLYING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Panics if [`PANIC_WHILE_APPLYING`] asks for it; nothing outside tests.
#[inline(always)]
fn panic_while_applying() {
    #[cfg(test)]
    if PANIC_WHILE_APPLYING.with(|armed| armed.replace(false)) {
        panic!("panic injected while applying a block");
    }
}

fn updates_payload_bytes(updates: &[AccountUpdate]) -> usize {
    updates.iter().fold(0usize, |total, update| {
        total
            .saturating_add(
                update
                    .added_storage
                    .capacity()
                    .saturating_mul(size_of::<(H256, U256)>().saturating_add(1)),
            )
            .saturating_add(update.code.as_ref().map_or(0, |code| code.size()))
    })
}

fn updates_bytes(updates: &Vec<AccountUpdate>) -> usize {
    updates
        .capacity()
        .saturating_mul(size_of::<AccountUpdate>())
        .saturating_add(updates_payload_bytes(updates))
}

/// Strong + weak refcount header of an `Arc` allocation.
const ARC_HEADER_BYTES: usize = 2 * size_of::<usize>();

/// Bytes owned by one `Arc<[AccountUpdate]>` allocation: strong + weak refcounts, the inline
/// slice elements (with no spare `Vec` capacity), and each update's storage map and bytecode.
fn batched_slice_bytes(updates: &[AccountUpdate]) -> usize {
    ARC_HEADER_BYTES
        .saturating_add(updates.len().saturating_mul(size_of::<AccountUpdate>()))
        .saturating_add(updates_payload_bytes(updates))
}

/// What a block's changes take in memory, roughly: what the queue and the recent blocks
/// count against their byte caps. Vectors and maps count by their allocated capacity, spare
/// room included, and bytecode by its length. A pure function of the changes, which never
/// change once queued, so it adds and subtracts alike.
fn changes_bytes(changes: &InternalBlockStateChanges) -> usize {
    let body = match &changes.changes {
        InternalStateChanges::Updates(updates) => updates_bytes(updates),
        InternalStateChanges::BatchedUpdates(batches) => batches
            .capacity()
            .saturating_mul(size_of::<Arc<[AccountUpdate]>>())
            .saturating_add(batches.iter().fold(0usize, |total, updates| {
                total.saturating_add(batched_slice_bytes(updates))
            })),
        InternalStateChanges::AccessList(bal) => ARC_HEADER_BYTES
            .saturating_add(size_of::<BlockAccessList>())
            .saturating_add(
                bal.accounts().iter().fold(
                    bal.accounts_capacity()
                        .saturating_mul(size_of::<AccountChanges>()),
                    |total, account| {
                        let slot_changes: usize = account
                            .storage_changes
                            .iter()
                            .map(|slot| {
                                slot.slot_changes
                                    .capacity()
                                    .saturating_mul(size_of::<StorageChange>())
                            })
                            .fold(0, usize::saturating_add);
                        let code: usize = account
                            .code_changes
                            .iter()
                            .map(|change| change.new_code.len())
                            .fold(0, usize::saturating_add);
                        total
                            .saturating_add(
                                account
                                    .storage_changes
                                    .capacity()
                                    .saturating_mul(size_of::<SlotChange>()),
                            )
                            .saturating_add(slot_changes)
                            .saturating_add(
                                account
                                    .storage_reads
                                    .capacity()
                                    .saturating_mul(size_of::<U256>()),
                            )
                            .saturating_add(
                                account
                                    .balance_changes
                                    .capacity()
                                    .saturating_mul(size_of::<BalanceChange>()),
                            )
                            .saturating_add(
                                account
                                    .nonce_changes
                                    .capacity()
                                    .saturating_mul(size_of::<NonceChange>()),
                            )
                            .saturating_add(
                                account
                                    .code_changes
                                    .capacity()
                                    .saturating_mul(size_of::<CodeChange>()),
                            )
                            .saturating_add(code)
                    },
                ),
            ),
    };
    // Include the outer `Arc<InternalBlockStateChanges>` refcount header and its pointer slot
    // inside `Control::queue` / `Control::known`.
    body.saturating_add(ARC_HEADER_BYTES)
        .saturating_add(size_of::<InternalBlockStateChanges>())
        .saturating_add(size_of::<Arc<InternalBlockStateChanges>>())
        .saturating_add(
            changes
                .storage_roots
                .capacity()
                .saturating_mul(size_of::<(H256, H256)>()),
        )
        .saturating_add(
            changes
                .prior_storage_roots
                .capacity()
                .saturating_mul(size_of::<(Address, H256)>()),
        )
}

/// The table hash of a key whose full hash is `hash`; see the module docs.
fn probe_hash(hash: u64) -> u64 {
    hash.rotate_right(8)
}

/// The shard of a key whose full hash is `hash`.
fn shard_index(hash: u64) -> usize {
    usize::try_from(hash >> 56).unwrap_or(0) % SHARD_COUNT
}

/// Upper bound of the bytes hashbrown allocates for a table of `buckets` `u32` positions: the
/// positions, rounded up to the control bytes' 16-byte alignment, and a control byte per bucket
/// plus one 16-byte group.
fn table_bytes_bound(buckets: usize) -> usize {
    buckets
        .saturating_mul(size_of::<u32>())
        .saturating_add(15)
        .saturating_add(buckets)
        .saturating_add(16)
}

/// Most entries of `entry_size` bytes a shard of `shard_bytes` can hold: the slab and its
/// metadata, plus a table of a power-of-two bucket count whose capacity stays above twice the
/// entries, so eviction's tombstones are always cleared in place.
fn max_entries_for(shard_bytes: usize, entry_size: usize) -> usize {
    let per_entry = entry_size.saturating_add(1);
    let mut best = 0;
    let mut buckets = 16usize;
    loop {
        let table = table_bytes_bound(buckets);
        if table > shard_bytes {
            return best;
        }
        // hashbrown's capacity for `buckets` of 8 or more is 7/8 of them, and it rehashes in
        // place only while the entries plus the one being inserted fit in half of that.
        let by_table = (buckets / 8 * 7 / 2).saturating_sub(1);
        let by_bytes = (shard_bytes - table) / per_entry;
        best = best.max(by_table.min(by_bytes));
        let Some(next) = buckets.checked_mul(2) else {
            return best;
        };
        buckets = next;
    }
}

/// One shard's entries: see the module docs.
struct Slab<E> {
    entries: Vec<E>,
    meta: Vec<AtomicU8>,
    table: HashTable<u32>,
    hand: usize,
    live: usize,
}

impl<E: Keyed> Slab<E> {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            meta: Vec::new(),
            table: HashTable::new(),
            hand: 0,
            live: 0,
        }
    }

    /// Bytes the shard has allocated.
    fn bytes(&self) -> usize {
        self.entries
            .capacity()
            .saturating_mul(size_of::<E>())
            .saturating_add(self.meta.capacity())
            .saturating_add(self.table.allocation_size())
    }

    fn position(&self, probe: u64, key: E::Key) -> Option<usize> {
        let entries = &self.entries;
        self.table
            .find(probe, |&i| {
                usize::try_from(i)
                    .ok()
                    .and_then(|i| entries.get(i))
                    .is_some_and(|entry| entry.key() == key)
            })
            .and_then(|&i| usize::try_from(i).ok())
    }

    /// The entry under `key`, raising its SIEVE count. Takes `&self`: callers hold the read lock.
    fn get(&self, probe: u64, key: E::Key) -> Option<E> {
        let i = self.position(probe, key)?;
        if let Some(meta) = self.meta.get(i) {
            let current = meta.load(Ordering::Relaxed);
            if current & COUNT_MASK < COUNT_MASK {
                meta.store(current.saturating_add(1), Ordering::Relaxed);
            }
        }
        self.entries.get(i).copied()
    }

    /// The entry under `key`, leaving its count alone.
    fn peek(&self, probe: u64, key: E::Key) -> Option<E> {
        self.entries.get(self.position(probe, key)?).copied()
    }

    /// Stores `entry`, replacing the entry under its key if there is one (keeping its count),
    /// or as a new entry with a count of 0, evicting one if the shard is full. A shard that can
    /// hold no entry stores nothing.
    fn upsert(&mut self, probe: u64, entry: E, max_entries: usize, rehash: &impl Fn(&E) -> u64) {
        if let Some(i) = self.position(probe, entry.key()) {
            if let Some(slot) = self.entries.get_mut(i) {
                *slot = entry;
            }
            return;
        }
        self.insert_new(probe, entry, max_entries, rehash);
    }

    /// Stores `entry` unless its key is already held.
    fn insert_if_absent(
        &mut self,
        probe: u64,
        entry: E,
        max_entries: usize,
        rehash: &impl Fn(&E) -> u64,
    ) {
        if self.position(probe, entry.key()).is_none() {
            self.insert_new(probe, entry, max_entries, rehash);
        }
    }

    fn insert_new(
        &mut self,
        probe: u64,
        entry: E,
        max_entries: usize,
        rehash: &impl Fn(&E) -> u64,
    ) {
        if self.entries.len() == self.entries.capacity() && self.entries.capacity() < max_entries {
            self.grow(max_entries, rehash);
        }
        let index = if self.entries.len() < self.entries.capacity() {
            self.entries.push(entry);
            self.meta.push(AtomicU8::new(OCCUPIED));
            self.entries.len().saturating_sub(1)
        } else {
            let Some(index) = self.evict(rehash) else {
                return;
            };
            let (Some(slot), Some(meta)) = (self.entries.get_mut(index), self.meta.get_mut(index))
            else {
                return;
            };
            *slot = entry;
            *meta.get_mut() = OCCUPIED;
            index
        };
        let Ok(position) = u32::try_from(index) else {
            return;
        };
        let entries = &self.entries;
        self.table.insert_unique(probe, position, |&i| {
            usize::try_from(i)
                .ok()
                .and_then(|i| entries.get(i))
                .map_or(0, rehash)
        });
        self.live = self.live.saturating_add(1);
    }

    /// Doubles the slab's capacity, up to `max_entries`, and reserves the table for twice that
    /// many entries plus two, so inserting into a full slab never grows the table.
    fn grow(&mut self, max_entries: usize, rehash: &impl Fn(&E) -> u64) {
        let target = self
            .entries
            .capacity()
            .saturating_mul(2)
            .max(MIN_SLAB_ENTRIES)
            .min(max_entries);
        let additional = target.saturating_sub(self.entries.len());
        self.entries.reserve_exact(additional);
        self.meta
            .reserve_exact(target.saturating_sub(self.meta.len()));
        let wanted = target.saturating_mul(2).saturating_add(2);
        if self.table.capacity() < wanted {
            let entries = &self.entries;
            self.table
                .reserve(wanted.saturating_sub(self.table.len()), |&i| {
                    usize::try_from(i)
                        .ok()
                        .and_then(|i| entries.get(i))
                        .map_or(0, rehash)
                });
        }
    }

    /// Frees a slab position by SIEVE: the hand lowers counts as it passes and stops at the
    /// first free position or entry at 0, which it evicts.
    fn evict(&mut self, rehash: &impl Fn(&E) -> u64) -> Option<usize> {
        let len = self.entries.len();
        if len == 0 {
            return None;
        }
        // Every pass lowers each count by one, so the hand stops within four passes.
        let limit = len.saturating_mul(4).saturating_add(1);
        for _ in 0..limit {
            let index = self.hand % len;
            self.hand = (index.saturating_add(1)) % len;
            let meta = self.meta.get_mut(index)?.get_mut();
            if *meta & OCCUPIED == 0 {
                return Some(index);
            }
            if *meta & COUNT_MASK > 0 {
                *meta = meta.saturating_sub(1);
                continue;
            }
            *meta = 0;
            let probe = self.entries.get(index).map_or(0, rehash);
            if let Ok(found) = self
                .table
                .find_entry(probe, |&i| usize::try_from(i).is_ok_and(|i| i == index))
            {
                found.remove();
            }
            self.live = self.live.saturating_sub(1);
            return Some(index);
        }
        None
    }

    /// Drops the entry under `key`, if any, leaving its position free.
    fn remove(&mut self, probe: u64, key: E::Key) {
        let Some(index) = self.position(probe, key) else {
            return;
        };
        if let Ok(found) = self
            .table
            .find_entry(probe, |&i| usize::try_from(i).is_ok_and(|i| i == index))
        {
            found.remove();
        }
        if let Some(meta) = self.meta.get_mut(index) {
            *meta.get_mut() = 0;
        }
        self.live = self.live.saturating_sub(1);
    }

    /// Calls `f` on every entry held.
    fn for_each(&self, mut f: impl FnMut(&E)) {
        for (entry, meta) in self.entries.iter().zip(&self.meta) {
            if meta.load(Ordering::Relaxed) & OCCUPIED != 0 {
                f(entry);
            }
        }
    }
}

/// A shard on its own cache line, so readers of neighbouring shards do not contend on the line
/// holding a lock word.
#[repr(align(64))]
struct Shard<E>(RwLock<Slab<E>>);

impl<E: Keyed> Shard<E> {
    fn new() -> Self {
        Self(RwLock::new(Slab::new()))
    }

    /// The write guard, recovered from a poisoned lock: every slab change leaves the slab
    /// consistent before anything that could panic.
    fn write(&self) -> RwLockWriteGuard<'_, Slab<E>> {
        self.0.write().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The block whose post-state the cache holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tip {
    hash: H256,
    fork: Fork,
}

/// What an applied block's keys held before it, so the block can be undone.
struct UndoBlock {
    block_hash: H256,
    /// The tip before the block.
    parent: Tip,
    accounts: Vec<(Address, Option<AccountEntry>)>,
    slots: Vec<(Address, H256, Option<SlotEntry>)>,
    /// Wipe generations the block replaced; `None` for an account that had none.
    gens: Vec<(Address, Option<u32>)>,
}

impl UndoBlock {
    fn bytes(&self) -> usize {
        self.accounts
            .len()
            .saturating_mul(size_of::<(Address, Option<AccountEntry>)>())
            .saturating_add(self.slots.len().saturating_mul(size_of::<(
                Address,
                H256,
                Option<SlotEntry>,
            )>()))
            .saturating_add(
                self.gens
                    .len()
                    .saturating_mul(size_of::<(Address, Option<u32>)>()),
            )
            .saturating_add(size_of::<Self>())
    }
}

/// The entries a block's parent state held where they differ from the cache's: what the blocks
/// from that state to the tip replaced. A key mapped to `None` was not cached before them.
struct ForkOverlay {
    accounts: SeededHashMap<Address, Option<AccountEntry>>,
    slots: SeededHashMap<(Address, H256), Option<SlotEntry>>,
    /// Wipe generations at the parent state of accounts the blocks wiped.
    gens: SeededHashMap<Address, u32>,
}

#[derive(Default)]
struct Control {
    tip: Option<Tip>,
    ring: VecDeque<UndoBlock>,
    ring_bytes: usize,
    /// Recent blocks' changes, applied or not, newest last.
    known: VecDeque<Arc<InternalBlockStateChanges>>,
    /// [`changes_bytes`] summed over `known`.
    known_bytes: usize,
    queue: VecDeque<Arc<InternalBlockStateChanges>>,
    /// [`changes_bytes`] summed over `queue`.
    queue_bytes: usize,
}

/// A window in which the epoch is odd while the cache changes, closed by [`Self::finish`].
/// Unwinding out of the change empties every shard and the wipe generations and still closes
/// the window on an even epoch, so the cache never stays odd or half-changed; the poisoned
/// control lock then drops the tip, the undo ring and the queues when next taken.
struct OddEpoch<'a> {
    cache: &'a FlatStateCache,
    open: bool,
}

impl OddEpoch<'_> {
    fn finish(mut self) {
        self.open = false;
        self.cache.epoch.fetch_add(1, Ordering::AcqRel);
    }
}

impl Drop for OddEpoch<'_> {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        let freed = self.cache.empty_entries();
        self.cache.epoch.fetch_add(1, Ordering::AcqRel);
        drop(freed);
    }
}

/// Everything [`FlatStateCache::empty_entries`] took out, dropped off the locks.
type FreedEntries = (
    Vec<Slab<SlotEntry>>,
    Vec<Slab<AccountEntry>>,
    SeededHashMap<Address, u32>,
);

/// A block's changes reduced to what the cache applies: per key, the final effect.
#[derive(Default)]
struct NormalizedChanges {
    /// Accounts whose storage the block cleared while it may have held slots.
    wipes: Vec<Address>,
    /// Post-state of each account the block changed, with its hashed address; `None` when it
    /// is not known in full.
    accounts: Vec<(Address, H256, Option<AccountState>)>,
    /// Final value of each slot written after the account's last wipe.
    slots: Vec<(Address, H256, U256)>,
}

/// Persistent flat state cache. See the module docs.
pub struct FlatStateCache {
    slots: Box<[Shard<SlotEntry>]>,
    accounts: Box<[Shard<AccountEntry>]>,
    hasher: SeededState,
    budget: FlatStateCacheBudget,
    slot_max_entries: usize,
    account_max_entries: usize,
    /// Whether attaching needs the store's flat key-value table to be complete.
    needs_complete_flat_key_values: bool,
    epoch: AtomicU64,
    /// Bumped each time the cache is emptied; see [`BlockStateChanges::generation`].
    generation: AtomicU64,
    /// Whether a worker is scheduled to apply the queue. Kept out of `control`, so a worker
    /// that panics can clear it on its way out without taking the lock.
    worker_running: AtomicBool,
    wipes: RwLock<SeededHashMap<Address, u32>>,
    /// Whether `wipes` may hold any entry, so slot reads skip its lock while it is empty.
    has_wipes: AtomicBool,
    next_wipe_gen: AtomicU32,
    control: Mutex<Control>,
}

impl fmt::Debug for FlatStateCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlatStateCache")
            .field("budget", &self.budget)
            .field("slot_max_entries", &self.slot_max_entries)
            .field("account_max_entries", &self.account_max_entries)
            .field("epoch", &self.epoch.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Default for FlatStateCache {
    fn default() -> Self {
        Self::new(FlatStateCacheBudget::default(), true)
    }
}

impl FlatStateCache {
    /// A cache holding at most `budget`, allocating nothing until entries arrive. A zero budget
    /// disables it. With `needs_complete_flat_key_values`, blocks run without it while the
    /// store's flat key-value table is still being generated.
    pub fn new(budget: FlatStateCacheBudget, needs_complete_flat_key_values: bool) -> Self {
        let slot_shard = budget.slot_bytes / SHARD_COUNT;
        let account_shard = budget.account_bytes / SHARD_COUNT;
        Self {
            slots: (0..SHARD_COUNT).map(|_| Shard::new()).collect(),
            accounts: (0..SHARD_COUNT).map(|_| Shard::new()).collect(),
            hasher: SeededState::default(),
            budget,
            slot_max_entries: max_entries_for(slot_shard, size_of::<SlotEntry>()),
            account_max_entries: max_entries_for(account_shard, size_of::<AccountEntry>()),
            needs_complete_flat_key_values,
            epoch: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            worker_running: AtomicBool::new(false),
            wipes: RwLock::new(SeededHashMap::default()),
            has_wipes: AtomicBool::new(false),
            next_wipe_gen: AtomicU32::new(1),
            control: Mutex::new(Control::default()),
        }
    }

    /// Whether the cache can hold anything.
    pub fn is_enabled(&self) -> bool {
        self.slot_max_entries > 0 || self.account_max_entries > 0
    }

    /// Whether attaching needs the store's flat key-value table to be complete.
    pub fn needs_complete_flat_key_values(&self) -> bool {
        self.needs_complete_flat_key_values
    }

    pub fn budget(&self) -> FlatStateCacheBudget {
        self.budget
    }

    fn control(&self) -> MutexGuard<'_, Control> {
        match self.control.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                // A panic in the middle of applying a block may have left anything behind.
                let mut guard = poisoned.into_inner();
                self.clear_locked(&mut guard);
                self.control.clear_poison();
                guard
            }
        }
    }

    fn slot_hash(&self, address: &[u8; 20], slot: &[u8; 32]) -> u64 {
        self.hasher.hash_one((address, slot))
    }

    fn account_hash(&self, address: &[u8; 20]) -> u64 {
        self.hasher.hash_one(address)
    }

    fn slot_shard(&self, hash: u64) -> Option<&Shard<SlotEntry>> {
        self.slots.get(shard_index(hash))
    }

    fn account_shard(&self, hash: u64) -> Option<&Shard<AccountEntry>> {
        self.accounts.get(shard_index(hash))
    }

    fn epoch_is(&self, epoch: u64) -> bool {
        self.epoch.load(Ordering::Acquire) == epoch
    }

    /// The account's current wipe generation, or `None` if the map is unreadable.
    fn gen_of(&self, address: &Address) -> Option<u32> {
        if !self.has_wipes.load(Ordering::Acquire) {
            return Some(0);
        }
        Some(self.wipes.read().ok()?.get(address).copied().unwrap_or(0))
    }

    fn read_account(&self, epoch: u64, address: Address) -> Option<AccountEntry> {
        if !self.epoch_is(epoch) {
            return None;
        }
        pause_after_epoch_check();
        let hash = self.account_hash(&address.0);
        let found = self
            .account_shard(hash)?
            .0
            .read()
            .ok()?
            .get(probe_hash(hash), address.0);
        self.epoch_is(epoch).then_some(found)?
    }

    fn read_slot(
        &self,
        epoch: u64,
        address: Address,
        key: H256,
        gen_override: Option<u32>,
    ) -> Option<U256> {
        if !self.epoch_is(epoch) {
            return None;
        }
        pause_after_epoch_check();
        let wipe_gen = match gen_override {
            Some(wipe_gen) => wipe_gen,
            None => self.gen_of(&address)?,
        };
        let hash = self.slot_hash(&address.0, &key.0);
        let found = self
            .slot_shard(hash)?
            .0
            .read()
            .ok()?
            .get(probe_hash(hash), (address.0, key.0));
        if !self.epoch_is(epoch) {
            return None;
        }
        found
            .filter(|entry| entry.wipe_gen == wipe_gen)
            .map(|entry| U256(entry.value))
    }

    fn fill_account(&self, epoch: u64, address: Address, state: AccountState) -> Option<H256> {
        if self.account_max_entries == 0 || !self.epoch_is(epoch) {
            return None;
        }
        pause_after_epoch_check();
        let hashed_address = keccak(address);
        let entry = AccountEntry::with_hash(address, hashed_address, state);
        let hash = self.account_hash(&address.0);
        let Some(shard) = self.account_shard(hash) else {
            return Some(hashed_address);
        };
        // A fill is optional: one that would wait for the shard is skipped, so cold fills
        // never queue behind each other or behind a block being applied.
        let Ok(mut slab) = shard.0.try_write() else {
            return Some(hashed_address);
        };
        if !self.epoch_is(epoch) {
            return Some(hashed_address);
        }
        slab.insert_if_absent(
            probe_hash(hash),
            entry,
            self.account_max_entries,
            &|entry: &AccountEntry| probe_hash(self.account_hash(&entry.address)),
        );
        Some(hashed_address)
    }

    fn fill_slot(&self, epoch: u64, address: Address, key: H256, value: U256) {
        if self.slot_max_entries == 0 || !self.epoch_is(epoch) {
            return;
        }
        pause_after_epoch_check();
        // Read before the shard lock: a generation changed by an apply this fill races is
        // either missed, and the entry stays hidden under the new one, or seen, and then the
        // epoch check under the lock sees the apply too.
        let Some(wipe_gen) = self.gen_of(&address) else {
            return;
        };
        let entry = SlotEntry {
            address: address.0,
            wipe_gen,
            slot: key.0,
            value: value.0,
        };
        let hash = self.slot_hash(&address.0, &key.0);
        let Some(shard) = self.slot_shard(hash) else {
            return;
        };
        // Optional, like an account fill.
        let Ok(mut slab) = shard.0.try_write() else {
            return;
        };
        if !self.epoch_is(epoch) {
            return;
        }
        let probe = probe_hash(hash);
        let rehash = |entry: &SlotEntry| probe_hash(self.slot_hash(&entry.address, &entry.slot));
        match slab.peek(probe, (address.0, key.0)) {
            Some(held) if held.wipe_gen == wipe_gen => {}
            Some(_) => slab.upsert(probe, entry, self.slot_max_entries, &rehash),
            None => slab.insert_new(probe, entry, self.slot_max_entries, &rehash),
        }
    }

    fn view(self: &Arc<Self>, fills: bool, overlay: Option<ForkOverlay>) -> Arc<FlatStateView> {
        Arc::new(FlatStateView {
            cache: Arc::clone(self),
            epoch: self.epoch.load(Ordering::Acquire),
            fills: AtomicBool::new(fills),
            overlay,
        })
    }

    /// A view for executing a child of `parent_hash` under `fork`, moving the cache if needed:
    ///
    /// - at `parent_hash`: a view that reads and, with `fills`, fills;
    /// - at a descendant of `parent_hash` within the undo ring: a read-only view through a
    ///   [`ForkOverlay`];
    /// - when `parent_hash` heads a branch of recently seen blocks leaving the ring: unwinds
    ///   to the branch point, applies the branch and gives a view at `parent_hash`;
    /// - otherwise, if `parent_is_canonical` says the parent extends the canonical chain,
    ///   empties the cache and gives a view at `parent_hash`; if not, no view.
    ///
    /// A change of fork at the tip empties the cache too. Waits for any block being applied
    /// and applies the queued ones first.
    pub fn attach(
        self: &Arc<Self>,
        parent_hash: H256,
        fork: Fork,
        fills: bool,
        parent_is_canonical: impl FnOnce() -> bool,
    ) -> Option<Arc<FlatStateView>> {
        self.attach_with_generation(parent_hash, fork, fills, parent_is_canonical)
            .0
    }

    /// [`Self::attach`], also returning the [`Self::generation`] the cache had when the attach
    /// finished, read before the control lock is released. A block's changes stamped with it
    /// are dropped if the cache is emptied at any point after its attach, even one landing
    /// right after the lock is released.
    pub fn attach_with_generation(
        self: &Arc<Self>,
        parent_hash: H256,
        fork: Fork,
        fills: bool,
        parent_is_canonical: impl FnOnce() -> bool,
    ) -> (Option<Arc<FlatStateView>>, u64) {
        if !self.is_enabled() {
            return (None, self.generation());
        }
        let mut control = self.control();
        let view = self.attach_locked(&mut control, parent_hash, fork, fills, parent_is_canonical);
        (view, self.generation())
    }

    fn attach_locked(
        self: &Arc<Self>,
        control: &mut Control,
        parent_hash: H256,
        fork: Fork,
        fills: bool,
        parent_is_canonical: impl FnOnce() -> bool,
    ) -> Option<Arc<FlatStateView>> {
        self.drain_queue(control);
        let parent = Tip {
            hash: parent_hash,
            fork,
        };
        match control.tip {
            Some(tip) if tip == parent => return Some(self.view(fills, None)),
            Some(tip) if tip.hash == parent_hash => {
                self.clear_locked(control);
                self.adopt(control, parent);
                return Some(self.view(fills, None));
            }
            None => {
                self.adopt(control, parent);
                return Some(self.view(fills, None));
            }
            Some(_) => {}
        }
        if let Some(overlay) = self.overlay_for(control, parent_hash) {
            return Some(self.view(false, Some(overlay)));
        }
        if let Some((depth, branch)) = self.branch_to(control, parent_hash) {
            for _ in 0..depth {
                self.unwind_one(control);
            }
            for changes in branch.iter().rev() {
                self.apply_block(control, changes);
            }
            if control.tip == Some(parent) {
                return Some(self.view(fills, None));
            }
        }
        if parent_is_canonical() {
            self.clear_locked(control);
            self.adopt(control, parent);
            return Some(self.view(fills, None));
        }
        None
    }

    /// A reading and filling view if the cache is at `parent_hash` under `fork`, after applying
    /// the queued blocks; never moves the cache otherwise.
    pub fn view_at(self: &Arc<Self>, parent_hash: H256, fork: Fork) -> Option<Arc<FlatStateView>> {
        if !self.is_enabled() {
            return None;
        }
        let mut control = self.control();
        self.drain_queue(&mut control);
        (control.tip
            == Some(Tip {
                hash: parent_hash,
                fork,
            }))
        .then(|| self.view(true, None))
    }

    /// Whether `view` still reads the cache's current state.
    pub fn is_current(&self, view: &FlatStateView) -> bool {
        view.overlay.is_none() && self.epoch_is(view.epoch)
    }

    /// How many times the cache has been emptied; see [`BlockStateChanges::generation`].
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Queues a validated block's changes, applied in order off the caller's thread.
    pub fn enqueue(self: &Arc<Self>, changes: BlockStateChanges) {
        self.enqueue_internal(changes.into());
    }

    /// Crate-internal entry point for [`InternalBlockStateChanges`] (including `BatchedUpdates`).
    pub(crate) fn enqueue_internal(self: &Arc<Self>, changes: InternalBlockStateChanges) {
        if !self.is_enabled() {
            return;
        }
        if !self.push_queued(&mut self.control(), changes) {
            return;
        }
        if self.worker_running.swap(true, Ordering::AcqRel) {
            return;
        }
        #[cfg(feature = "rayon")]
        {
            let cache = Arc::clone(self);
            if !ethrex_vm::backends::levm::spawn_warm_priority(move || cache.run_queue()) {
                // Left queued: the next attach applies it.
                self.worker_running.store(false, Ordering::Release);
            }
        }
        #[cfg(not(feature = "rayon"))]
        self.run_queue();
    }

    /// Queues `changes` unless they were taken before the cache was last emptied, or the queue
    /// is full by count or by bytes. Returns whether they were queued.
    fn push_queued(
        &self,
        control: &mut Control,
        changes: impl Into<InternalBlockStateChanges>,
    ) -> bool {
        let changes = changes.into();
        if changes.generation != self.generation.load(Ordering::Acquire) {
            debug!("Dropping a block's changes taken before the flat state cache was emptied");
            return false;
        }
        let bytes = changes_bytes(&changes);
        if control.queue.len() >= MAX_QUEUED
            || control.queue_bytes.saturating_add(bytes) > MAX_QUEUED_BYTES
        {
            debug!("Flat state cache queue full, dropping a block's changes");
            return false;
        }
        control.queue_bytes = control.queue_bytes.saturating_add(bytes);
        control.queue.push_back(Arc::new(changes));
        true
    }

    fn run_queue(&self) {
        /// Clears `worker_running` when the worker panics, so later blocks still get one.
        struct WorkerExit<'a>(&'a AtomicBool);
        impl Drop for WorkerExit<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    self.0.store(false, Ordering::Release);
                }
            }
        }
        let _exit = WorkerExit(&self.worker_running);
        let mut control = self.control();
        self.drain_queue(&mut control);
        // Cleared under the lock, so a block queued after this drain schedules a new worker.
        self.worker_running.store(false, Ordering::Release);
    }

    /// Applies every queued block that extends the tip, in order, and keeps each block's
    /// changes for a later move to its branch. An empty cache takes the first block's parent
    /// as its state.
    fn drain_queue(&self, control: &mut Control) {
        while let Some(changes) = control.queue.pop_front() {
            control.queue_bytes = control.queue_bytes.saturating_sub(changes_bytes(&changes));
            match control.tip {
                Some(tip) if tip.hash == changes.parent_hash => {
                    self.apply_block(control, &changes);
                }
                None => {
                    let parent = Tip {
                        hash: changes.parent_hash,
                        fork: changes.fork,
                    };
                    self.adopt(control, parent);
                    self.apply_block(control, &changes);
                }
                Some(_) => {}
            }
            Self::remember(control, changes);
        }
    }

    /// Keeps a block's changes for a later move to its branch, dropping the oldest past
    /// [`KNOWN_BLOCKS`] blocks or [`KNOWN_MAX_BYTES`].
    fn remember(control: &mut Control, changes: Arc<InternalBlockStateChanges>) {
        control.known_bytes = control.known_bytes.saturating_add(changes_bytes(&changes));
        control.known.push_back(changes);
        while control.known.len() > KNOWN_BLOCKS || control.known_bytes > KNOWN_MAX_BYTES {
            let Some(oldest) = control.known.pop_front() else {
                break;
            };
            control.known_bytes = control.known_bytes.saturating_sub(changes_bytes(&oldest));
        }
    }

    /// Applies the queued blocks now, waiting for any being applied.
    pub fn settle(&self) {
        let mut control = self.control();
        self.drain_queue(&mut control);
    }

    /// Takes `tip` as the state of the (empty) cache, ending every view.
    fn adopt(&self, control: &mut Control, tip: Tip) {
        self.epoch.fetch_add(2, Ordering::AcqRel);
        control.tip = Some(tip);
    }

    /// Empties the cache, freeing its memory off the shard locks.
    pub fn clear(&self) {
        let mut control = self.control();
        self.clear_locked(&mut control);
    }

    /// Empties the cache and forgets every block, queued ones included: changes queued, or
    /// taken, before this point are never applied after it, so an emptying (a deep reorg) can
    /// never be followed by a block of the branch it left.
    fn clear_locked(&self, control: &mut Control) {
        let odd = self.odd_epoch();
        let freed = self.empty_entries();
        control.tip = None;
        control.ring.clear();
        control.ring_bytes = 0;
        control.known.clear();
        control.known_bytes = 0;
        let freed_queue = std::mem::take(&mut control.queue);
        control.queue_bytes = 0;
        self.generation.fetch_add(1, Ordering::AcqRel);
        odd.finish();
        drop(freed_queue);
        drop(freed);
    }

    /// Opens an [`OddEpoch`] window. An epoch left odd by a change that panicked stays odd
    /// instead of turning even here.
    fn odd_epoch(&self) -> OddEpoch<'_> {
        if self.epoch.load(Ordering::Acquire).is_multiple_of(2) {
            self.epoch.fetch_add(1, Ordering::AcqRel);
        }
        OddEpoch {
            cache: self,
            open: true,
        }
    }

    /// Empties every shard and the wipe generations, clearing any poison a panic left on their
    /// locks, so their reads answer again; returns what it took, to free off the locks. Only
    /// inside an [`OddEpoch`] window.
    fn empty_entries(&self) -> FreedEntries {
        let freed_slots = self.empty_slot_shards();
        let mut freed_accounts = Vec::with_capacity(SHARD_COUNT);
        for shard in self.accounts.iter() {
            freed_accounts.push(std::mem::replace(&mut *shard.write(), Slab::new()));
            shard.0.clear_poison();
        }
        (freed_slots, freed_accounts, self.take_wipes())
    }

    fn empty_slot_shards(&self) -> Vec<Slab<SlotEntry>> {
        let mut freed = Vec::with_capacity(SHARD_COUNT);
        for shard in self.slots.iter() {
            freed.push(std::mem::replace(&mut *shard.write(), Slab::new()));
            shard.0.clear_poison();
        }
        freed
    }

    fn take_wipes(&self) -> SeededHashMap<Address, u32> {
        let freed =
            std::mem::take(&mut *self.wipes.write().unwrap_or_else(PoisonError::into_inner));
        self.wipes.clear_poison();
        self.has_wipes.store(false, Ordering::Release);
        freed
    }

    /// Drops every cached slot, the wipe generations and the undo ring, keeping the tip and
    /// the cached accounts. Every account is back at generation 0 afterwards, so no unwind or
    /// overlay may reach a state from before: one could restore generation 0 for an account and
    /// expose, at that older state, slots cached for it after the reset.
    fn reset_slots_locked(&self, control: &mut Control) {
        let odd = self.odd_epoch();
        let freed_slots = self.empty_slot_shards();
        let freed_wipes = self.take_wipes();
        control.ring.clear();
        control.ring_bytes = 0;
        odd.finish();
        debug!(
            accounts = freed_wipes.len(),
            "Dropped the flat state cache's slots to bound its wipe generations"
        );
        drop(freed_wipes);
        drop(freed_slots);
    }

    /// A fresh wipe generation. Generations are never reused; when they run out the cache
    /// empties itself instead.
    fn next_gen(&self) -> Option<u32> {
        let generation = self.next_wipe_gen.fetch_add(1, Ordering::Relaxed);
        (generation != 0 && generation < u32::MAX).then_some(generation)
    }

    /// The account state the cache holds for `address`, without raising its count.
    fn peek_account(&self, address: &Address) -> Option<AccountState> {
        let hash = self.account_hash(&address.0);
        self.account_shard(hash)?
            .0
            .read()
            .ok()?
            .peek(probe_hash(hash), address.0)
            .map(|entry| entry.state)
    }

    fn normalize(&self, changes: &InternalBlockStateChanges) -> NormalizedChanges {
        let roots: SeededHashMap<H256, H256> = changes.storage_roots.iter().copied().collect();
        let reported_root = |hashed_address: &H256| roots.get(hashed_address).copied();
        match &changes.changes {
            InternalStateChanges::Updates(updates) => {
                let prior_roots: SeededHashMap<Address, H256> =
                    changes.prior_storage_roots.iter().copied().collect();
                self.normalize_updates(updates, &prior_roots, reported_root)
            }
            InternalStateChanges::BatchedUpdates(batches) => {
                let prior_roots: SeededHashMap<Address, H256> =
                    changes.prior_storage_roots.iter().copied().collect();
                self.normalize_updates(
                    batches.iter().flat_map(|batch| batch.iter()),
                    &prior_roots,
                    reported_root,
                )
            }
            InternalStateChanges::AccessList(bal) => self.normalize_access_list(bal, reported_root),
        }
    }

    fn normalize_updates<'a>(
        &self,
        updates: impl IntoIterator<Item = &'a AccountUpdate>,
        prior_roots: &SeededHashMap<Address, H256>,
        reported_root: impl Fn(&H256) -> Option<H256>,
    ) -> NormalizedChanges {
        #[derive(Default)]
        struct Progress {
            info: Option<AccountInfo>,
            removed: bool,
            storage_changed: bool,
            /// Storage cleared and not written since.
            cleared: bool,
            /// Slots written since the last wipe, if any.
            wrote: bool,
            wiped: bool,
        }
        let mut progress: SeededHashMap<Address, Progress> = SeededHashMap::default();
        let mut slots: SeededHashMap<(Address, H256), U256> = SeededHashMap::default();
        for update in updates {
            let address = update.address;
            let entry = progress.entry(address).or_default();
            if update.removed || update.removed_storage {
                entry.storage_changed = true;
                entry.cleared = true;
                let prior_root = prior_roots
                    .get(&address)
                    .copied()
                    .or_else(|| self.peek_account(&address).map(|state| state.storage_root));
                if entry.wrote || prior_root != Some(*EMPTY_TRIE_HASH) {
                    entry.wiped = true;
                    if entry.wrote {
                        slots.retain(|(owner, _), _| *owner != address);
                    }
                    entry.wrote = false;
                }
            }
            if update.removed {
                entry.removed = true;
                entry.info = None;
            }
            // Merkleization drops the slots an update removing its account carries, so the
            // cache drops them too.
            if !update.removed && !update.added_storage.is_empty() {
                entry.storage_changed = true;
                entry.cleared = false;
                entry.wrote = true;
                for (key, value) in &update.added_storage {
                    slots.insert((address, *key), *value);
                }
            }
            if let Some(info) = &update.info
                && !update.removed
            {
                entry.info = Some(info.clone());
                entry.removed = false;
            }
        }
        let mut normalized = NormalizedChanges::default();
        for (address, entry) in progress {
            if entry.wiped {
                normalized.wipes.push(address);
            }
            let hashed_address = keccak(address);
            let post = if entry.removed {
                Some(AccountState::default())
            } else {
                let prior = self.peek_account(&address);
                let root = reported_root(&hashed_address)
                    .or_else(|| entry.cleared.then_some(*EMPTY_TRIE_HASH))
                    .or_else(|| {
                        (!entry.storage_changed)
                            .then(|| prior.map(|state| state.storage_root))
                            .flatten()
                    });
                match (entry.info, prior, root) {
                    (Some(info), _, Some(storage_root)) => Some(AccountState {
                        nonce: info.nonce,
                        balance: info.balance,
                        code_hash: info.code_hash,
                        storage_root,
                    }),
                    (None, Some(prior), Some(storage_root)) => Some(AccountState {
                        storage_root,
                        ..prior
                    }),
                    _ => None,
                }
            };
            normalized.accounts.push((address, hashed_address, post));
        }
        normalized.slots = slots
            .into_iter()
            .map(|((address, key), value)| (address, key, value))
            .collect();
        normalized
    }

    fn normalize_access_list(
        &self,
        bal: &BlockAccessList,
        reported_root: impl Fn(&H256) -> Option<H256>,
    ) -> NormalizedChanges {
        let mut normalized = NormalizedChanges::default();
        for (address, item) in synthesize_bal_updates(bal) {
            let hashed_address = keccak(address);
            let prior = self.peek_account(&address);
            let root = reported_root(&hashed_address).or_else(|| {
                item.added_storage
                    .is_empty()
                    .then(|| prior.map(|state| state.storage_root))
                    .flatten()
            });
            let post = match (prior, root) {
                (Some(prior), Some(storage_root)) => Some(AccountState {
                    nonce: item.nonce.unwrap_or(prior.nonce),
                    balance: item.balance.unwrap_or(prior.balance),
                    code_hash: item.code_hash.unwrap_or(prior.code_hash),
                    storage_root,
                }),
                (None, Some(storage_root)) => match (item.nonce, item.balance, item.code_hash) {
                    (Some(nonce), Some(balance), Some(code_hash)) => Some(AccountState {
                        nonce,
                        balance,
                        code_hash,
                        storage_root,
                    }),
                    _ => None,
                },
                _ => None,
            };
            normalized.accounts.push((address, hashed_address, post));
            for (key, value) in item.added_storage {
                normalized.slots.push((address, key, value));
            }
        }
        normalized
    }

    /// Applies a block whose parent is the tip, recording its undo entry, and makes the block
    /// the tip. Waiting readers see the epoch move; fills pinned to the old one are dropped.
    fn apply_block(&self, control: &mut Control, changes: &InternalBlockStateChanges) {
        let Some(parent) = control.tip else {
            return;
        };
        let normalized = self.normalize(changes);
        let mut undo = UndoBlock {
            block_hash: changes.block_hash,
            parent,
            accounts: Vec::with_capacity(normalized.accounts.len()),
            slots: Vec::with_capacity(normalized.slots.len()),
            gens: Vec::with_capacity(normalized.wipes.len()),
        };
        let odd = self.odd_epoch();
        let mut exhausted = false;
        if !normalized.wipes.is_empty() {
            let mut wipes = self.wipes.write().unwrap_or_else(PoisonError::into_inner);
            for address in &normalized.wipes {
                let Some(wipe_gen) = self.next_gen() else {
                    exhausted = true;
                    break;
                };
                undo.gens.push((*address, wipes.insert(*address, wipe_gen)));
            }
            self.has_wipes.store(true, Ordering::Release);
        }
        if !exhausted {
            self.apply_accounts(&normalized.accounts, &mut undo);
            self.apply_slots(&normalized.slots, &mut undo);
        }
        control.tip = Some(Tip {
            hash: changes.block_hash,
            fork: changes.fork,
        });
        control.ring_bytes = control.ring_bytes.saturating_add(undo.bytes());
        control.ring.push_back(undo);
        while control.ring.len() > UNDO_DEPTH || control.ring_bytes > UNDO_MAX_BYTES {
            let Some(oldest) = control.ring.pop_front() else {
                break;
            };
            control.ring_bytes = control.ring_bytes.saturating_sub(oldest.bytes());
        }
        odd.finish();
        if exhausted {
            let tip = control.tip;
            self.clear_locked(control);
            if let Some(tip) = tip {
                self.adopt(control, tip);
            }
            self.next_wipe_gen.store(1, Ordering::Relaxed);
        } else if !normalized.wipes.is_empty()
            && self.wipes.read().map_or(0, |wipes| wipes.len()) > WIPE_GENS_MAX_ENTRIES
        {
            self.reset_slots_locked(control);
        }
        debug!(
            block = %changes.block_hash,
            accounts = normalized.accounts.len(),
            slots = normalized.slots.len(),
            wipes = normalized.wipes.len(),
            depth = control.ring.len(),
            "Applied a block to the flat state cache"
        );
    }

    fn apply_accounts(
        &self,
        accounts: &[(Address, H256, Option<AccountState>)],
        undo: &mut UndoBlock,
    ) {
        let mut ops: Vec<(usize, u64, Address, Option<AccountEntry>)> = accounts
            .iter()
            .map(|&(address, hashed_address, post)| {
                let hash = self.account_hash(&address.0);
                let entry =
                    post.map(|state| AccountEntry::with_hash(address, hashed_address, state));
                (shard_index(hash), hash, address, entry)
            })
            .collect();
        ops.sort_unstable_by_key(|op| op.0);
        let rehash = |entry: &AccountEntry| probe_hash(self.account_hash(&entry.address));
        for run in ops.chunk_by(|a, b| a.0 == b.0) {
            let Some(shard) = run.first().and_then(|op| self.accounts.get(op.0)) else {
                continue;
            };
            let mut slab = shard.write();
            for &(_, hash, address, entry) in run {
                panic_while_applying();
                let probe = probe_hash(hash);
                undo.accounts.push((address, slab.peek(probe, address.0)));
                match entry {
                    Some(entry) => slab.upsert(probe, entry, self.account_max_entries, &rehash),
                    None => slab.remove(probe, address.0),
                }
            }
        }
    }

    fn apply_slots(&self, slots: &[(Address, H256, U256)], undo: &mut UndoBlock) {
        let gens: SeededHashMap<Address, u32> = if self.has_wipes.load(Ordering::Acquire) {
            let wipes = self.wipes.read().unwrap_or_else(PoisonError::into_inner);
            slots
                .iter()
                .filter_map(|(address, _, _)| wipes.get(address).map(|g| (*address, *g)))
                .collect()
        } else {
            SeededHashMap::default()
        };
        let mut ops: Vec<(usize, u64, Address, H256, U256)> = slots
            .iter()
            .map(|&(address, key, value)| {
                let hash = self.slot_hash(&address.0, &key.0);
                (shard_index(hash), hash, address, key, value)
            })
            .collect();
        ops.sort_unstable_by_key(|op| op.0);
        let rehash = |entry: &SlotEntry| probe_hash(self.slot_hash(&entry.address, &entry.slot));
        for run in ops.chunk_by(|a, b| a.0 == b.0) {
            let Some(shard) = run.first().and_then(|op| self.slots.get(op.0)) else {
                continue;
            };
            let mut slab = shard.write();
            for &(_, hash, address, key, value) in run {
                let probe = probe_hash(hash);
                undo.slots
                    .push((address, key, slab.peek(probe, (address.0, key.0))));
                let entry = SlotEntry {
                    address: address.0,
                    wipe_gen: gens.get(&address).copied().unwrap_or(0),
                    slot: key.0,
                    value: value.0,
                };
                slab.upsert(probe, entry, self.slot_max_entries, &rehash);
            }
        }
    }

    /// Undoes the newest applied block, making its parent the tip.
    fn unwind_one(&self, control: &mut Control) -> bool {
        let Some(undo) = control.ring.pop_back() else {
            return false;
        };
        control.ring_bytes = control.ring_bytes.saturating_sub(undo.bytes());
        let odd = self.odd_epoch();
        if !undo.gens.is_empty() {
            let mut wipes = self.wipes.write().unwrap_or_else(PoisonError::into_inner);
            for (address, prior) in undo.gens.iter().rev() {
                match prior {
                    Some(wipe_gen) => wipes.insert(*address, *wipe_gen),
                    None => wipes.remove(address),
                };
            }
        }
        let account_rehash = |entry: &AccountEntry| probe_hash(self.account_hash(&entry.address));
        for (address, prior) in undo.accounts.iter().rev() {
            let hash = self.account_hash(&address.0);
            let Some(shard) = self.account_shard(hash) else {
                continue;
            };
            let mut slab = shard.write();
            match prior {
                Some(entry) => {
                    slab.upsert(
                        probe_hash(hash),
                        *entry,
                        self.account_max_entries,
                        &account_rehash,
                    );
                }
                None => slab.remove(probe_hash(hash), address.0),
            }
        }
        let slot_rehash =
            |entry: &SlotEntry| probe_hash(self.slot_hash(&entry.address, &entry.slot));
        for (address, key, prior) in undo.slots.iter().rev() {
            let hash = self.slot_hash(&address.0, &key.0);
            let Some(shard) = self.slot_shard(hash) else {
                continue;
            };
            let mut slab = shard.write();
            match prior {
                Some(entry) => {
                    slab.upsert(
                        probe_hash(hash),
                        *entry,
                        self.slot_max_entries,
                        &slot_rehash,
                    );
                }
                None => slab.remove(probe_hash(hash), (address.0, key.0)),
            }
        }
        control.tip = Some(undo.parent);
        odd.finish();
        debug!(block = %undo.block_hash, "Unwound a block from the flat state cache");
        true
    }

    /// The overlay for a block whose parent is the state before one of the ring's blocks.
    fn overlay_for(&self, control: &Control, parent_hash: H256) -> Option<ForkOverlay> {
        let depth = control
            .ring
            .iter()
            .rev()
            .position(|undo| undo.parent.hash == parent_hash)?
            .saturating_add(1);
        let mut overlay = ForkOverlay {
            accounts: SeededHashMap::default(),
            slots: SeededHashMap::default(),
            gens: SeededHashMap::default(),
        };
        // Newest first, so each key ends with what the oldest of the blocks found.
        for undo in control.ring.iter().rev().take(depth) {
            for (address, prior) in &undo.accounts {
                overlay.accounts.insert(*address, *prior);
            }
            for (address, key, prior) in &undo.slots {
                overlay.slots.insert((*address, *key), *prior);
            }
            for (address, prior) in &undo.gens {
                overlay.gens.insert(*address, prior.unwrap_or(0));
            }
        }
        Some(overlay)
    }

    /// The branch of known blocks that `head` tops, newest first, and how many blocks to unwind
    /// to reach the state it leaves from; `None` if it does not lead back to the tip or into the
    /// ring.
    fn branch_to(
        &self,
        control: &Control,
        head: H256,
    ) -> Option<(usize, Vec<Arc<InternalBlockStateChanges>>)> {
        let mut branch = Vec::new();
        let mut cursor = head;
        for _ in 0..=KNOWN_BLOCKS {
            if control.tip.is_some_and(|tip| tip.hash == cursor) {
                return (!branch.is_empty()).then_some((0, branch));
            }
            if let Some(position) = control
                .ring
                .iter()
                .rev()
                .position(|undo| undo.parent.hash == cursor)
            {
                return Some((position.saturating_add(1), branch));
            }
            let changes = control
                .known
                .iter()
                .rev()
                .find(|changes| changes.block_hash == cursor)?;
            cursor = changes.parent_hash;
            branch.push(Arc::clone(changes));
        }
        None
    }

    /// Calls `f` on every account entry, and `g` on every slot visible under its account's
    /// current wipe generation, with the tip they describe. For checks against the store.
    pub fn for_each_entry(
        &self,
        mut f: impl FnMut(Address, AccountState),
        mut g: impl FnMut(Address, H256, U256),
    ) -> Option<H256> {
        let control = self.control();
        let tip = control.tip?.hash;
        for shard in self.accounts.iter() {
            if let Ok(slab) = shard.0.read() {
                slab.for_each(|entry| f(Address::from(entry.address), entry.state));
            }
        }
        let wipes = self.wipes.read().ok()?.clone();
        for shard in self.slots.iter() {
            if let Ok(slab) = shard.0.read() {
                slab.for_each(|entry| {
                    let address = Address::from(entry.address);
                    if wipes.get(&address).copied().unwrap_or(0) == entry.wipe_gen {
                        g(address, H256(entry.slot), U256(entry.value));
                    }
                });
            }
        }
        Some(tip)
    }

    /// Entries held and bytes allocated, summed over the shards.
    pub fn usage(&self) -> (usize, usize) {
        let mut entries = 0usize;
        let mut bytes = 0usize;
        for shard in self.slots.iter() {
            if let Ok(slab) = shard.0.read() {
                entries = entries.saturating_add(slab.live);
                bytes = bytes.saturating_add(slab.bytes());
            }
        }
        for shard in self.accounts.iter() {
            if let Ok(slab) = shard.0.read() {
                entries = entries.saturating_add(slab.live);
                bytes = bytes.saturating_add(slab.bytes());
            }
        }
        (entries, bytes)
    }

    /// The block whose post-state the cache holds.
    pub fn tip(&self) -> Option<H256> {
        self.control().tip.map(|tip| tip.hash)
    }

    /// The changes applied for `block_hash`, while it is among the recent blocks kept.
    #[cfg(test)]
    pub(crate) fn applied_changes(
        &self,
        block_hash: H256,
    ) -> Option<Arc<InternalBlockStateChanges>> {
        self.control()
            .known
            .iter()
            .find(|changes| changes.block_hash == block_hash)
            .cloned()
    }
}

/// A [`FlatStateCache`] pinned at one state; see [`FlatStateCache::attach`].
pub struct FlatStateView {
    cache: Arc<FlatStateCache>,
    epoch: u64,
    fills: AtomicBool,
    overlay: Option<ForkOverlay>,
}

impl fmt::Debug for FlatStateView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlatStateView")
            .field("epoch", &self.epoch)
            .field("fills", &self.fills.load(Ordering::Relaxed))
            .field("overlay", &self.overlay.is_some())
            .finish()
    }
}

impl FlatStateView {
    /// The epoch the view reads at.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Whether the view reads through a [`ForkOverlay`].
    pub fn is_overlay(&self) -> bool {
        self.overlay.is_some()
    }

    /// Whether reads the cache missed are stored into it.
    pub fn fills(&self) -> bool {
        self.fills.load(Ordering::Relaxed)
    }

    /// Turns fills on or off. An overlay view never fills.
    pub fn set_fills(&self, fills: bool) {
        self.fills
            .store(fills && self.overlay.is_none(), Ordering::Relaxed);
    }
}

impl FlatStateLayer for FlatStateView {
    fn account(&self, address: Address) -> Option<FlatAccount> {
        let entry = match self
            .overlay
            .as_ref()
            .and_then(|overlay| overlay.accounts.get(&address))
        {
            Some(prior) => {
                // The overlay holds the parent state only while the cache stays where it was
                // built.
                if !self.cache.epoch_is(self.epoch) {
                    return None;
                }
                (*prior)?
            }
            None => self.cache.read_account(self.epoch, address)?,
        };
        Some(FlatAccount {
            state: entry.state,
            hashed_address: H256(entry.hashed_address),
        })
    }

    fn storage(&self, address: Address, key: H256) -> Option<U256> {
        let Some(overlay) = &self.overlay else {
            return self.cache.read_slot(self.epoch, address, key, None);
        };
        let gen_override = overlay.gens.get(&address).copied();
        let Some(prior) = overlay.slots.get(&(address, key)) else {
            return self.cache.read_slot(self.epoch, address, key, gen_override);
        };
        if !self.cache.epoch_is(self.epoch) {
            return None;
        }
        let wipe_gen = match gen_override {
            Some(wipe_gen) => wipe_gen,
            None => self.cache.gen_of(&address)?,
        };
        let value = prior
            .filter(|entry| entry.wipe_gen == wipe_gen)
            .map(|entry| U256(entry.value));
        if !self.cache.epoch_is(self.epoch) {
            return None;
        }
        value
    }

    fn fill_account(&self, address: Address, state: AccountState) {
        let _ = self.fill_account_with_hash(address, state);
    }

    fn fill_account_with_hash(&self, address: Address, state: AccountState) -> Option<H256> {
        if self.overlay.is_none() && self.fills.load(Ordering::Relaxed) {
            self.cache.fill_account(self.epoch, address, state)
        } else {
            None
        }
    }

    fn fill_storage(&self, address: Address, key: H256, value: U256) {
        if self.overlay.is_none() && self.fills.load(Ordering::Relaxed) {
            self.cache.fill_slot(self.epoch, address, key, value);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use ethrex_common::constants::EMPTY_KECCAK_HASH;

    const FORK: Fork = Fork::Prague;

    fn cache(slot_bytes: usize, account_bytes: usize) -> Arc<FlatStateCache> {
        Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes,
                account_bytes,
            },
            false,
        ))
    }

    fn hash(n: u64) -> H256 {
        H256::from_low_u64_be(n)
    }

    fn address(n: u64) -> Address {
        Address::from_low_u64_be(n)
    }

    /// A view at the cache's tip, which must be `tip`.
    fn view(cache: &Arc<FlatStateCache>, tip: u64) -> Arc<FlatStateView> {
        cache
            .view_at(hash(tip), FORK)
            .expect("the cache is at the tip")
    }

    fn info(nonce: u64, balance: u64) -> Option<AccountInfo> {
        Some(AccountInfo {
            code_hash: *EMPTY_KECCAK_HASH,
            balance: U256::from(balance),
            nonce,
        })
    }

    /// Block `number` on `parent`, its hash being `hash(number)`, with `updates` and the
    /// storage root `root` reported for every account whose storage it wrote.
    fn block(
        number: u64,
        parent: u64,
        updates: Vec<AccountUpdate>,
        root: H256,
    ) -> BlockStateChanges {
        let storage_roots = updates
            .iter()
            .filter(|update| !update.added_storage.is_empty() || update.removed_storage)
            .map(|update| (keccak(update.address), root))
            .collect();
        BlockStateChanges {
            block_hash: hash(number),
            parent_hash: hash(parent),
            fork: FORK,
            generation: 0,
            changes: StateChanges::Updates(updates),
            storage_roots,
            prior_storage_roots: Vec::new(),
        }
    }

    /// An update setting `slots` of `owner` to `value` and its balance to `value`.
    fn write(owner: u64, slots: impl IntoIterator<Item = u64>, value: u64) -> AccountUpdate {
        let mut update = AccountUpdate::new(address(owner));
        update.info = info(1, value);
        for slot in slots {
            update.added_storage.insert(hash(slot), U256::from(value));
        }
        update
    }

    /// Queues `changes` as taken now and applies them.
    fn apply(cache: &Arc<FlatStateCache>, mut changes: BlockStateChanges) {
        changes.generation = cache.generation();
        cache.enqueue(changes);
        cache.settle();
    }

    fn slot(view: &FlatStateView, owner: u64, key: u64) -> Option<u64> {
        view.storage(address(owner), hash(key))
            .map(|v| u64::try_from(v).unwrap())
    }

    fn balance(view: &FlatStateView, owner: u64) -> Option<u64> {
        view.account(address(owner))
            .map(|a| u64::try_from(a.state.balance).unwrap())
    }

    /// A cache with no budget attaches nothing and queues nothing.
    #[test]
    fn a_zero_budget_disables_the_cache() {
        let cache = cache(0, 0);
        assert!(!cache.is_enabled());
        assert!(cache.attach(hash(0), FORK, true, || true).is_none());
        cache.enqueue(block(1, 0, vec![write(1, [1], 1)], hash(9)));
        assert!(cache.tip().is_none());
    }

    /// Every shard layout fits its byte share, with the table's allocation bounded by the
    /// table sized for twice the entries, and tombstones never growing it.
    #[test]
    fn shard_layouts_fit_their_budget() {
        for shard_bytes in [0, 100, 8 << 10, 64 << 10, 6 << 20, 12 << 20] {
            for entry_size in [size_of::<SlotEntry>(), size_of::<AccountEntry>()] {
                let max = max_entries_for(shard_bytes, entry_size);
                if max == 0 {
                    continue;
                }
                let mut slab: Slab<SlotEntry> = Slab::new();
                let rehash = |entry: &SlotEntry| {
                    u64::from(entry.wipe_gen).wrapping_mul(0x9e37_79b9_7f4a_7c15)
                };
                // Fill past capacity with distinct keys, many times over.
                let rounds = if shard_bytes > 1 << 20 { 3 } else { 50 };
                let mut table_bytes = None;
                for i in 0..max.saturating_mul(rounds) {
                    let i = u32::try_from(i).unwrap();
                    let entry = SlotEntry {
                        address: [0; 20],
                        wipe_gen: i,
                        slot: [0; 32],
                        value: [0; 4],
                    };
                    slab.insert_new(rehash(&entry), entry, max, &rehash);
                    if slab.entries.len() == max {
                        let allocated = slab.table.allocation_size();
                        assert_eq!(*table_bytes.get_or_insert(allocated), allocated);
                    }
                }
                assert_eq!(slab.live, max);
                assert_eq!(slab.entries.capacity(), max);
                let slab_bytes = slab.entries.capacity().saturating_mul(entry_size)
                    + slab.meta.capacity()
                    + slab.table.allocation_size();
                assert!(
                    slab_bytes <= shard_bytes,
                    "{slab_bytes} > {shard_bytes} for entries of {entry_size} bytes"
                );
            }
        }
    }

    /// The whole cache stays within its budget while far more keys than it holds go
    /// through it.
    #[test]
    fn churn_never_takes_the_cache_over_budget() {
        let budget = 4 << 20;
        let cache = cache(budget, budget);
        let view = cache.attach(hash(0), FORK, true, || true).unwrap();
        let capacity = cache.slot_max_entries * SHARD_COUNT;
        for i in 0..capacity as u64 * 20 {
            view.fill_storage(address(i % 97), hash(i), U256::from(i));
        }
        for i in 0..cache.account_max_entries as u64 * SHARD_COUNT as u64 * 5 {
            view.fill_account(address(i), AccountState::default());
        }
        let (entries, bytes) = cache.usage();
        assert!(
            bytes <= 2 * budget,
            "{bytes} bytes for a budget of {}",
            2 * budget
        );
        assert!(entries > capacity / 2);
    }

    /// Keys read a few times outlive a sweep of as many new keys as the cache holds, which
    /// evicts the keys read once instead.
    #[test]
    fn hot_keys_survive_a_cold_sweep() {
        let cache = cache(2 << 20, 1 << 20);
        let view = cache.attach(hash(0), FORK, true, || true).unwrap();
        let capacity = (cache.slot_max_entries * SHARD_COUNT) as u64;
        let hot: Vec<u64> = (0..capacity / 10).collect();
        for &key in &hot {
            view.fill_storage(address(1), hash(key), U256::from(key));
        }
        for _ in 0..3 {
            for &key in &hot {
                assert_eq!(slot(&view, 1, key), Some(key));
            }
        }
        for key in 0..capacity {
            view.fill_storage(address(2), hash(key), U256::one());
        }
        let survivors = hot
            .iter()
            .filter(|&&key| slot(&view, 1, key).is_some())
            .count();
        assert_eq!(survivors, hot.len(), "hot keys evicted by a cold sweep");
        let cold_left = (0..capacity)
            .filter(|&key| slot(&view, 2, key).is_some())
            .count();
        assert!(cold_left < capacity as usize);
    }

    /// Applied blocks update cached entries in place, insert what they wrote with a known
    /// post-state, and drop accounts whose post-state they cannot tell.
    #[test]
    fn applying_a_block_brings_the_cache_to_its_post_state() {
        let cache = cache(1 << 20, 1 << 20);
        let view0 = cache.attach(hash(0), FORK, true, || true).unwrap();
        view0.fill_account(address(1), AccountState::default());
        view0.fill_account(address(3), AccountState::default());
        view0.fill_storage(address(1), hash(1), U256::from(5));

        let mut balance_only = AccountUpdate::new(address(3));
        balance_only.info = info(4, 40);
        let mut unknown = AccountUpdate::new(address(4));
        unknown.info = info(1, 1);
        apply(
            &cache,
            block(
                1,
                0,
                vec![write(1, [1, 2], 9), balance_only, unknown],
                hash(77),
            ),
        );
        assert!(!cache.is_current(&view0));
        assert_eq!(slot(&view0, 1, 1), None, "a stale view answers nothing");

        let view1 = view(&cache, 1);
        assert_eq!(slot(&view1, 1, 1), Some(9));
        assert_eq!(slot(&view1, 1, 2), Some(9));
        let written = view1.account(address(1)).unwrap();
        assert_eq!(written.state.storage_root, hash(77));
        assert_eq!(written.state.balance, U256::from(9));
        assert_eq!(written.hashed_address, keccak(address(1)));
        assert_eq!(balance(&view1, 3), Some(40));
        assert_eq!(
            view1.account(address(3)).unwrap().state.storage_root,
            *EMPTY_TRIE_HASH
        );
        assert!(view1.account(address(4)).is_none(), "storage root unknown");
    }

    /// A cached account whose storage the block wrote without a reported root is dropped:
    /// its cached root is stale and the new one unknown.
    #[test]
    fn an_account_with_an_unknown_root_is_dropped() {
        let cache = cache(1 << 20, 1 << 20);
        let view0 = cache.attach(hash(0), FORK, true, || true).unwrap();
        let held = AccountState {
            nonce: 3,
            storage_root: hash(55),
            ..AccountState::default()
        };
        view0.fill_account(address(1), held);
        let mut changes = block(1, 0, vec![write(1, [1], 1)], hash(1));
        changes.storage_roots.clear();
        apply(&cache, changes);
        let after = view(&cache, 1);
        assert!(after.account(address(1)).is_none());
        assert_eq!(slot(&after, 1, 1), Some(1));
    }

    /// A block applied from its access list takes each account's post-values over what the
    /// cache held, keeps the cached root of an account whose storage it left alone, takes the
    /// reported root of one whose storage it wrote, adds an uncached account whose fields it
    /// sets in full, and leaves out one it only partly describes.
    #[test]
    fn applying_an_access_list_brings_the_cache_to_its_post_state() {
        use ethrex_common::types::block_access_list::{
            AccountChanges, BalanceChange, CodeChange, NonceChange, SlotChange, StorageChange,
        };
        let cache = cache(1 << 20, 1 << 20);
        let view0 = cache.attach(hash(0), FORK, true, || true).unwrap();
        for (owner, root) in [(1, hash(201)), (4, hash(204))] {
            view0.fill_account(
                address(owner),
                AccountState {
                    nonce: 1,
                    balance: U256::from(5),
                    storage_root: root,
                    ..AccountState::default()
                },
            );
        }
        let code = bytes::Bytes::from_static(&[0x60, 0x00]);
        let slot_change = |slot: u64, value: u64| {
            SlotChange::with_changes(
                U256::from(slot),
                vec![StorageChange::new(1, U256::from(value))],
            )
        };
        let bal = BlockAccessList::from_accounts(vec![
            AccountChanges::new(address(1))
                .with_balance_changes(vec![BalanceChange::new(1, U256::from(9))])
                .with_storage_changes(vec![slot_change(3, 7)]),
            AccountChanges::new(address(2))
                .with_balance_changes(vec![BalanceChange::new(1, U256::from(2))])
                .with_nonce_changes(vec![NonceChange::new(1, 1)])
                .with_code_changes(vec![CodeChange::new(1, code.clone())])
                .with_storage_changes(vec![slot_change(4, 8)]),
            AccountChanges::new(address(3))
                .with_balance_changes(vec![BalanceChange::new(1, U256::from(3))]),
            AccountChanges::new(address(4))
                .with_balance_changes(vec![BalanceChange::new(1, U256::from(6))]),
        ]);
        apply(
            &cache,
            BlockStateChanges {
                block_hash: hash(1),
                parent_hash: hash(0),
                fork: FORK,
                generation: 0,
                changes: StateChanges::AccessList(Arc::new(bal)),
                storage_roots: vec![
                    (keccak(address(1)), hash(301)),
                    (keccak(address(2)), hash(302)),
                ],
                prior_storage_roots: Vec::new(),
            },
        );
        let after = view(&cache, 1);
        let one = after.account(address(1)).unwrap().state;
        assert_eq!(
            (one.nonce, one.balance, one.storage_root),
            (1, U256::from(9), hash(301))
        );
        assert_eq!(slot(&after, 1, 3), Some(7));
        let two = after.account(address(2)).unwrap().state;
        assert_eq!(
            (two.nonce, two.balance, two.code_hash, two.storage_root),
            (1, U256::from(2), keccak(&code), hash(302))
        );
        assert_eq!(slot(&after, 2, 4), Some(8));
        assert!(after.account(address(3)).is_none());
        let four = after.account(address(4)).unwrap().state;
        assert_eq!(
            (four.balance, four.storage_root),
            (U256::from(6), hash(204))
        );
    }

    /// No read returns a value from a state other than the one its view pinned, while
    /// blocks are applied and unwound and stale fills race them.
    #[test]
    fn views_never_see_another_state() {
        const KEYS: u64 = 64;
        let cache = cache(1 << 20, 1 << 20);
        cache.attach(hash(0), FORK, true, || true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        // Reads the readers have checked at a state the writer applied, all of them together.
        let progress = Arc::new(AtomicU64::new(0));
        let mut threads = Vec::new();
        for reader in 0..4u64 {
            let cache = Arc::clone(&cache);
            let stop = Arc::clone(&stop);
            let progress = Arc::clone(&progress);
            threads.push(std::thread::spawn(move || {
                let mut checked = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let Some(tip) = cache.tip() else { continue };
                    let Some(view) = cache.view_at(tip, FORK) else {
                        continue;
                    };
                    let value = tip.to_low_u64_be();
                    for key in 0..KEYS {
                        if let Some(seen) = slot(&view, 1, key) {
                            assert_eq!(seen, value, "a read crossed states");
                            checked += 1;
                            // A read at the attached genesis state can come before the
                            // writer applies anything, so it doesn't count as progress.
                            if value != 0 {
                                progress.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        // What the store holds at the view's state, offered late.
                        if (key + reader) % 3 == 0 {
                            std::thread::yield_now();
                            view.fill_storage(address(1), hash(key), U256::from(value));
                        }
                    }
                }
                checked
            }));
        }
        let mut parent = 0u64;
        // At least 399 blocks, and then more until a reader has checked a read while blocks
        // were being applied: on a loaded runner the readers may not be scheduled until the
        // first 399 are in. Past 399 the writer waits a millisecond between blocks, so a
        // reader gets through a view before the next block replaces it. Stops early if a
        // reader has failed, and gives up 60 s after the first 399 are in.
        let mut paced_since = None;
        let mut number = 0u64;
        while number < 399
            || (progress.load(Ordering::Relaxed) == 0
                && !threads.iter().any(|thread| thread.is_finished())
                && paced_since
                    .get_or_insert_with(std::time::Instant::now)
                    .elapsed()
                    < std::time::Duration::from_secs(60))
        {
            if number >= 399 {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            number += 1;
            apply(
                &cache,
                block(number, parent, vec![write(1, 0..KEYS, number)], hash(1)),
            );
            if number % 7 == 0 {
                // A sibling of `number`, then a child of the sibling: the cache moves to it.
                let sibling = 1_000_000 + number;
                apply(
                    &cache,
                    block(sibling, parent, vec![write(1, 0..KEYS, sibling)], hash(1)),
                );
                assert!(cache.attach(hash(sibling), FORK, true, || false).is_some());
                assert_eq!(cache.tip(), Some(hash(sibling)));
                parent = sibling;
            } else {
                parent = number;
            }
        }
        stop.store(true, Ordering::Relaxed);
        let checked: u64 = threads.into_iter().map(|t| t.join().unwrap()).sum();
        assert!(checked > 0);
        assert!(
            progress.load(Ordering::Relaxed) > 0,
            "no reader checked a read at a state the writer applied"
        );
    }

    /// Five blocks each writing slot 1 and the balance of account 1 to their number, block 2
    /// also writing slot 2.
    fn five_blocks() -> Arc<FlatStateCache> {
        let cache = cache(1 << 20, 1 << 20);
        cache.attach(hash(0), FORK, true, || true).unwrap();
        for number in 1..=5 {
            let mut updates = vec![write(1, [1], number)];
            if number == 2 {
                updates.push(write(2, [2], 2));
            }
            apply(
                &cache,
                block(number, number - 1, updates, hash(100 + number)),
            );
        }
        cache
    }

    /// A block forked off a state in the undo ring reads that state through an overlay,
    /// never filling the cache. A key a later block wrote while it was not cached reads as
    /// a miss, not as the later value.
    #[test]
    fn a_side_fork_reads_its_parent_state_through_an_overlay() {
        let cache = five_blocks();
        let tip_view = view(&cache, 5);
        let overlay = cache.attach(hash(3), FORK, true, || false).unwrap();
        assert!(overlay.is_overlay() && !overlay.fills());
        assert_eq!(
            cache.tip(),
            Some(hash(5)),
            "an overlay leaves the cache in place"
        );
        assert!(cache.is_current(&tip_view));

        assert_eq!(slot(&overlay, 1, 1), Some(3));
        assert_eq!(balance(&overlay, 1), Some(3));
        assert_eq!(
            overlay.account(address(1)).unwrap().state.storage_root,
            hash(103)
        );
        assert_eq!(
            slot(&overlay, 2, 2),
            Some(2),
            "unchanged since: read from the cache"
        );
        assert_eq!(slot(&tip_view, 1, 1), Some(5));

        // Slot 9 was not cached before block 5 wrote it.
        apply(&cache, block(6, 5, vec![write(1, [1, 9], 6)], hash(106)));
        let overlay = cache.attach(hash(5), FORK, true, || false).unwrap();
        assert_eq!(slot(&overlay, 1, 9), None);
        assert_eq!(slot(&view(&cache, 6), 1, 9), Some(6));
        overlay.fill_storage(address(1), hash(42), U256::one());
        assert_eq!(slot(&view(&cache, 6), 1, 42), None, "overlays never fill");
    }

    /// A child of a seen sibling moves the cache to the sibling's branch in place, and back.
    #[test]
    fn a_shallow_reorg_unwinds_and_applies_in_place() {
        let cache = five_blocks();
        // Sibling of block 5, writing slot 1 and a slot block 5 did not.
        apply(&cache, block(55, 4, vec![write(1, [1, 7], 55)], hash(155)));
        assert_eq!(cache.tip(), Some(hash(5)), "a block off the tip waits");

        let moved = cache.attach(hash(55), FORK, true, || false).unwrap();
        assert!(!moved.is_overlay());
        assert_eq!(cache.tip(), Some(hash(55)));
        assert_eq!(slot(&moved, 1, 1), Some(55));
        assert_eq!(slot(&moved, 1, 7), Some(55));
        assert_eq!(balance(&moved, 1), Some(55));

        let back = cache.attach(hash(5), FORK, true, || false).unwrap();
        assert_eq!(cache.tip(), Some(hash(5)));
        assert_eq!(slot(&back, 1, 1), Some(5));
        assert_eq!(slot(&back, 1, 7), None, "the sibling's write is undone");
        assert_eq!(slot(&back, 2, 2), Some(2));
    }

    /// A parent the cache cannot reach empties it when it extends the canonical chain, and
    /// leaves it alone otherwise; past the undo depth a state is out of reach.
    #[test]
    fn an_unreachable_parent_clears_only_for_the_canonical_chain() {
        let cache = five_blocks();
        assert!(cache.attach(hash(999), FORK, true, || false).is_none());
        assert_eq!(cache.tip(), Some(hash(5)));
        assert_eq!(slot(&view(&cache, 5), 1, 1), Some(5));

        let fresh = cache.attach(hash(999), FORK, true, || true).unwrap();
        assert_eq!(cache.tip(), Some(hash(999)));
        assert_eq!(slot(&fresh, 1, 1), None);
        assert_eq!(cache.usage().0, 0);

        let cache = cache_with_blocks(UNDO_DEPTH as u64 + 6);
        assert!(cache.attach(hash(3), FORK, true, || false).is_none());
        assert!(cache.attach(hash(10), FORK, true, || false).is_some());
    }

    fn cache_with_blocks(count: u64) -> Arc<FlatStateCache> {
        let cache = cache(1 << 20, 1 << 20);
        cache.attach(hash(0), FORK, true, || true).unwrap();
        for number in 1..=count {
            apply(
                &cache,
                block(number, number - 1, vec![write(1, [1], number)], hash(1)),
            );
        }
        cache
    }

    /// A fork change at the tip empties the cache.
    #[test]
    fn a_fork_change_empties_the_cache() {
        let cache = five_blocks();
        let view = cache.attach(hash(5), Fork::Osaka, true, || false).unwrap();
        assert_eq!(slot(&view, 1, 1), None);
        assert_eq!(cache.usage().0, 0);
    }

    /// Clearing an account's storage hides every slot cached for it at once, the slots
    /// written after the clear stay, and undoing the block brings the old ones back.
    #[test]
    fn a_cleared_account_hides_its_cached_slots_at_once() {
        let cache = cache(1 << 20, 1 << 20);
        cache.attach(hash(0), FORK, true, || true).unwrap();
        apply(&cache, block(1, 0, vec![write(1, 1..=100, 1)], hash(101)));

        // Destroyed and created again at the same address in one block, writing slot 1.
        let recreated = AccountUpdate {
            removed_storage: true,
            info: info(1, 0),
            ..AccountUpdate::new(address(1))
        };
        apply(
            &cache,
            block(2, 1, vec![recreated, write(1, [1], 7)], hash(102)),
        );
        let after = view(&cache, 2);
        assert_eq!(slot(&after, 1, 1), Some(7));
        for key in 2..=100 {
            assert_eq!(slot(&after, 1, key), None, "slot {key} survived the clear");
        }
        assert_eq!(
            after.account(address(1)).unwrap().state.storage_root,
            hash(102)
        );

        // Undo block 2 by moving to a sibling that leaves the account alone.
        apply(&cache, block(22, 1, vec![write(5, [1], 22)], hash(122)));
        let sibling = cache.attach(hash(22), FORK, true, || false).unwrap();
        for key in 1..=100 {
            assert_eq!(slot(&sibling, 1, key), Some(1));
        }
    }

    /// A removed account hides every slot cached for it, so a child block reads none of them;
    /// the access list of the same block, which tells nothing of the removal, would leave
    /// them visible. This is why the cache applies the updates the merkleizer read whenever
    /// it read updates.
    #[test]
    fn a_removed_account_hides_its_cached_slots_from_a_child() {
        let cache = cache(1 << 20, 1 << 20);
        cache.attach(hash(0), FORK, true, || true).unwrap();
        apply(&cache, block(1, 0, vec![write(1, 1..=10, 1)], hash(101)));
        let mut removed = AccountUpdate::new(address(1));
        removed.removed = true;
        let mut changes = block(2, 1, vec![removed], hash(102));
        changes.prior_storage_roots = vec![(address(1), hash(101))];
        apply(&cache, changes);

        let child = view(&cache, 2);
        for key in 1..=10 {
            assert_eq!(
                slot(&child, 1, key),
                None,
                "slot {key} survived the removal"
            );
        }
        assert_eq!(
            child.account(address(1)).unwrap().state,
            AccountState::default()
        );
    }

    /// Slots carried by the update that removes their account are dropped, as merkleization
    /// drops them, so the child sees neither them nor the slots cached before the removal.
    #[test]
    fn a_removal_publishes_none_of_the_slots_it_carries() {
        let cache = cache(1 << 20, 1 << 20);
        cache.attach(hash(0), FORK, true, || true).unwrap();
        apply(&cache, block(1, 0, vec![write(1, 1..=3, 1)], hash(101)));
        let mut removed = write(1, [3, 4], 9);
        removed.info = None;
        removed.removed = true;
        let mut changes = block(2, 1, vec![removed], hash(102));
        changes.prior_storage_roots = vec![(address(1), hash(101))];
        apply(&cache, changes);

        let child = view(&cache, 2);
        for key in 1..=4 {
            assert_eq!(
                slot(&child, 1, key),
                None,
                "slot {key} visible after the removal"
            );
        }
        assert_eq!(
            child.account(address(1)).unwrap().state,
            AccountState::default()
        );
    }

    /// An account whose storage root was empty before the block is cleared without a new
    /// generation, unless the block wrote its storage first.
    #[test]
    fn clearing_empty_storage_needs_no_generation() {
        let cache = cache(1 << 20, 1 << 20);
        let view0 = cache.attach(hash(0), FORK, true, || true).unwrap();
        view0.fill_account(address(1), AccountState::default());
        view0.fill_account(address(2), AccountState::default());
        let mut removed = AccountUpdate::new(address(1));
        removed.removed = true;
        apply(&cache, block(1, 0, vec![removed], hash(1)));
        assert!(!cache.has_wipes.load(Ordering::Relaxed));
        assert_eq!(
            view(&cache, 1).account(address(1)).unwrap().state,
            AccountState::default()
        );

        // Written, then removed in a later transaction of the same block.
        let mut removed = AccountUpdate::new(address(2));
        removed.removed = true;
        apply(
            &cache,
            block(2, 1, vec![write(2, [3], 3), removed], hash(2)),
        );
        let after = view(&cache, 2);
        assert_eq!(slot(&after, 2, 3), None);
        assert_eq!(
            after.account(address(2)).unwrap().state,
            AccountState::default()
        );
    }

    /// A thread running `f` that stops right after its first epoch check until released.
    struct Paused<T> {
        thread: std::thread::JoinHandle<T>,
        go: std::sync::mpsc::Sender<()>,
    }

    impl<T> Paused<T> {
        /// Lets the thread go on and returns what `f` returned.
        fn release(self) -> T {
            self.go.send(()).unwrap();
            self.thread.join().unwrap()
        }
    }

    /// Starts `f` on a thread and returns once it has passed its first epoch check.
    fn paused<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Paused<T> {
        let (reached_tx, reached_rx) = std::sync::mpsc::channel();
        let (go, go_rx) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            AFTER_EPOCH_CHECK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    reached_tx.send(()).unwrap();
                    go_rx.recv().unwrap();
                }));
            });
            f()
        });
        reached_rx.recv().unwrap();
        Paused { thread, go }
    }

    /// A fill that passed its first epoch check before the cache unwound the block it read
    /// is dropped under the shard lock, rather than putting back what the unwind removed.
    #[test]
    fn a_fill_racing_an_unwind_never_lands() {
        let cache = cache(1 << 20, 1 << 20);
        cache.attach(hash(0), FORK, true, || true).unwrap();
        // Block 1 writes slot 5 of account 1, neither cached before it.
        apply(&cache, block(1, 0, vec![write(1, [5], 1)], hash(101)));
        // A sibling that leaves both alone.
        apply(&cache, block(11, 0, vec![write(2, [1], 11)], hash(111)));
        let at_one = view(&cache, 1);
        // What the store holds at block 1, offered by fills that started there.
        let account_at_one = at_one.account(address(1)).unwrap().state;
        let slot_filler = {
            let at_one = Arc::clone(&at_one);
            paused(move || at_one.fill_storage(address(1), hash(5), U256::one()))
        };
        let account_filler = {
            let at_one = Arc::clone(&at_one);
            paused(move || at_one.fill_account(address(1), account_at_one))
        };
        assert!(cache.attach(hash(11), FORK, true, || false).is_some());
        slot_filler.release();
        account_filler.release();
        let at_sibling = view(&cache, 11);
        assert_eq!(slot(&at_sibling, 1, 5), None, "a stale slot fill landed");
        assert!(
            at_sibling.account(address(1)).is_none(),
            "a stale account fill landed"
        );
    }

    /// A read that passed its first epoch check before a block was applied answers nothing,
    /// rather than the value the block wrote.
    #[test]
    fn a_read_racing_an_apply_answers_nothing() {
        let cache = five_blocks();
        let at_five = view(&cache, 5);
        let slot_reader = {
            let at_five = Arc::clone(&at_five);
            paused(move || slot(&at_five, 1, 1))
        };
        let account_reader = {
            let at_five = Arc::clone(&at_five);
            paused(move || balance(&at_five, 1))
        };
        apply(&cache, block(6, 5, vec![write(1, [1], 6)], hash(106)));
        assert_eq!(slot_reader.release(), None);
        assert_eq!(account_reader.release(), None);
    }

    /// A fill whose view the cache moved past is dropped.
    #[test]
    fn a_late_fill_never_lands() {
        let cache = five_blocks();
        let old = view(&cache, 5);
        apply(&cache, block(6, 5, vec![write(1, [1], 6)], hash(1)));
        old.fill_storage(address(1), hash(1), U256::from(5));
        old.fill_storage(address(3), hash(3), U256::from(5));
        old.fill_account(address(3), AccountState::default());
        let now = view(&cache, 6);
        assert_eq!(slot(&now, 1, 1), Some(6));
        assert_eq!(slot(&now, 3, 3), None);
        assert!(now.account(address(3)).is_none());
    }

    /// Waits until no worker is scheduled, so a block a test queues by hand is applied only
    /// where the test applies it.
    fn quiesce(cache: &FlatStateCache) {
        while cache.worker_running.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
    }

    /// `changes`, as taken from the cache's current state.
    fn stamped(cache: &FlatStateCache, mut changes: BlockStateChanges) -> BlockStateChanges {
        changes.generation = cache.generation();
        changes
    }

    /// Emptying the cache (a deep reorg) forgets the blocks still queued, and changes taken
    /// before it and queued after it are dropped: neither moves the cache onto the branch the
    /// emptying left.
    #[test]
    fn changes_from_before_an_emptying_are_never_applied() {
        let cache = cache(1 << 20, 1 << 20);
        cache.attach(hash(0), FORK, true, || true).unwrap();
        apply(&cache, block(1, 0, vec![write(1, [1], 1)], hash(101)));
        quiesce(&cache);
        let queued = stamped(&cache, block(2, 1, vec![write(1, [1], 2)], hash(102)));
        assert!(cache.push_queued(&mut cache.control(), queued));
        let taken = stamped(&cache, block(3, 2, vec![write(1, [1], 3)], hash(103)));

        cache.clear();
        cache.enqueue(taken);
        cache.settle();

        assert_eq!(
            cache.tip(),
            None,
            "a block from before the emptying moved the cache"
        );
        let fresh = cache.attach(hash(9), FORK, true, || true).unwrap();
        assert_eq!(slot(&fresh, 1, 1), None);
        assert_eq!(cache.tip(), Some(hash(9)));
    }

    /// Past [`WIPE_GENS_MAX_ENTRIES`] accounts with a wipe generation, the cache drops its
    /// slots, the generations and the undo ring, and keeps its accounts and tip. The state
    /// before the block is out of reach afterwards, so a slot filled after the reset is never
    /// read at it.
    #[test]
    fn bounding_wipe_generations_drops_slots_and_the_undo_ring() {
        let cache = cache(8 << 20, 8 << 20);
        cache.attach(hash(0), FORK, true, || true).unwrap();
        apply(&cache, block(1, 0, vec![write(1, [5], 1)], hash(101)));
        let clears: Vec<AccountUpdate> = (1..=WIPE_GENS_MAX_ENTRIES as u64 + 1)
            .map(|n| AccountUpdate {
                removed_storage: true,
                info: info(1, n),
                ..AccountUpdate::new(address(n))
            })
            .collect();
        apply(&cache, block(2, 1, clears, *EMPTY_TRIE_HASH));

        let at_two = view(&cache, 2);
        assert!(cache.wipes.read().unwrap().len() <= WIPE_GENS_MAX_ENTRIES);
        assert_eq!(slot(&at_two, 1, 5), None);
        assert_eq!(balance(&at_two, 1), Some(1));
        // What block 2 left in the slot, filled after the reset.
        at_two.fill_storage(address(1), hash(5), U256::zero());
        assert_eq!(slot(&at_two, 1, 5), Some(0));
        if let Some(at_one) = cache.attach(hash(1), FORK, true, || false) {
            assert_ne!(
                slot(&at_one, 1, 5),
                Some(0),
                "a slot filled after the reset was read at the state before it"
            );
        }
    }

    /// The queue refuses a block past its byte cap, and the recent blocks drop their oldest
    /// past theirs.
    #[test]
    fn the_queue_and_the_recent_blocks_are_bounded_by_bytes() {
        let cache = cache(1 << 20, 1 << 20);
        let code = ethrex_common::types::Code::from_bytecode_unchecked(
            bytes::Bytes::from(vec![0u8; MAX_QUEUED_BYTES / 3]),
            hash(7),
        );
        let big = |number: u64| {
            let mut update = AccountUpdate::new(address(number));
            update.code = Some(code.clone());
            block(number, number - 1, vec![update], hash(100))
        };
        let bytes = changes_bytes(&big(1).into());
        assert!(2 * bytes <= MAX_QUEUED_BYTES && 3 * bytes > MAX_QUEUED_BYTES);
        assert!(2 * bytes <= KNOWN_MAX_BYTES && 3 * bytes > KNOWN_MAX_BYTES);

        let mut control = cache.control();
        assert!(cache.push_queued(&mut control, big(1)));
        assert!(cache.push_queued(&mut control, big(2)));
        assert!(
            !cache.push_queued(&mut control, big(3)),
            "the queue went over its byte cap"
        );
        assert_eq!(control.queue_bytes, 2 * bytes);

        for number in 1..=3 {
            FlatStateCache::remember(&mut control, Arc::new(big(number).into()));
        }
        assert_eq!(control.known.len(), 2);
        assert!(control.known_bytes <= KNOWN_MAX_BYTES);
        assert_eq!(control.known.front().unwrap().block_hash, hash(2));
    }

    /// A block whose apply panics with a shard locked leaves an even epoch and no entries,
    /// before anything takes the control lock again; taking it then drops the tip, and the
    /// cache works again.
    #[test]
    fn a_panic_while_applying_closes_the_epoch_and_empties_the_cache() {
        let cache = five_blocks();
        let before = view(&cache, 5);
        assert_eq!(slot(&before, 1, 1), Some(5));
        quiesce(&cache);
        let next = stamped(&cache, block(6, 5, vec![write(1, [1], 6)], hash(106)));
        assert!(cache.push_queued(&mut cache.control(), next));

        PANIC_WHILE_APPLYING.with(|armed| armed.set(true));
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut control = cache.control();
            cache.drain_queue(&mut control);
        }));
        assert!(outcome.is_err());
        assert!(
            cache.epoch.load(Ordering::Acquire).is_multiple_of(2),
            "the epoch stayed odd"
        );
        assert!(cache.control.is_poisoned());
        assert_eq!(
            cache.usage().0,
            0,
            "entries of a half-applied block survived"
        );
        assert_eq!(slot(&before, 1, 1), None);

        assert_eq!(cache.tip(), None);
        assert!(!cache.control.is_poisoned());
        cache.attach(hash(6), FORK, true, || true).unwrap();
        apply(&cache, block(7, 6, vec![write(1, [1], 7)], hash(107)));
        let after = view(&cache, 7);
        assert_eq!(slot(&after, 1, 1), Some(7));
        // The account shard the panic poisoned answers again.
        assert_eq!(balance(&after, 1), Some(7));
    }

    /// A fill whose shard another thread holds is skipped instead of waiting for it.
    #[test]
    fn a_fill_never_waits_for_a_locked_shard() {
        let cache = five_blocks();
        let at_five = view(&cache, 5);
        let hash_of_slot = cache.slot_hash(&address(9).0, &hash(9).0);
        let held = cache.slots.get(shard_index(hash_of_slot)).unwrap().write();
        let (done, filled) = std::sync::mpsc::channel();
        let filler = {
            let at_five = Arc::clone(&at_five);
            std::thread::spawn(move || {
                at_five.fill_storage(address(9), hash(9), U256::from(9));
                done.send(()).unwrap();
            })
        };
        let waited = filled
            .recv_timeout(std::time::Duration::from_secs(10))
            .is_err();
        drop(held);
        filler.join().unwrap();
        assert!(!waited, "a fill waited for a locked shard");
        assert_eq!(slot(&at_five, 9, 9), None);
    }

    /// A worker whose apply panics clears its flag on the way out, so the next queued block
    /// schedules a worker again.
    #[test]
    fn a_worker_that_panics_lets_the_next_block_schedule_one() {
        let cache = five_blocks();
        quiesce(&cache);
        let next = stamped(&cache, block(6, 5, vec![write(1, [1], 6)], hash(106)));
        assert!(cache.push_queued(&mut cache.control(), next));
        cache.worker_running.store(true, Ordering::Release);

        PANIC_WHILE_APPLYING.with(|armed| armed.set(true));
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cache.run_queue()));
        assert!(outcome.is_err());
        assert!(
            !cache.worker_running.load(Ordering::Acquire),
            "a panicking worker left its flag set"
        );
    }

    /// The generation an attach returns is read under the attach's own lock: after the
    /// emptying the attach itself did, so its block keeps its changes, and before an emptying
    /// that lands right after the lock is released, which drops them.
    #[test]
    fn the_generation_an_attach_returns_is_taken_under_its_lock() {
        let cache = five_blocks();
        quiesce(&cache);
        // An unreachable canonical parent: the attach empties the cache and moves it there.
        let (view, generation) = cache.attach_with_generation(hash(9), FORK, true, || true);
        assert!(view.is_some());
        assert_eq!(
            generation,
            cache.generation(),
            "the generation was read before the attach's own emptying"
        );
        let mut kept = block(10, 9, vec![write(1, [1], 10)], hash(110));
        kept.generation = generation;
        cache.enqueue(kept);
        cache.settle();
        assert_eq!(cache.tip(), Some(hash(10)));

        // An emptying started while the next attach holds the lock lands right after it.
        let mut clearer = None;
        let (view, generation) = cache.attach_with_generation(hash(19), FORK, true, || {
            let cache = Arc::clone(&cache);
            clearer = Some(std::thread::spawn(move || cache.clear()));
            true
        });
        assert!(view.is_some());
        clearer
            .expect("the attach asked about the parent")
            .join()
            .unwrap();
        assert_ne!(generation, cache.generation());
        let mut dropped = block(20, 19, vec![write(1, [1], 20)], hash(120));
        dropped.generation = generation;
        cache.enqueue(dropped);
        cache.settle();
        assert_eq!(
            cache.tip(),
            None,
            "changes stamped before an emptying were applied after it"
        );
    }

    /// Bytecode an access list deploys counts against both byte caps, and so does a vector's
    /// spare room.
    #[test]
    fn deployed_bytecode_and_spare_capacity_count_against_the_byte_caps() {
        use ethrex_common::types::block_access_list::{AccountChanges, CodeChange};
        let cache = cache(1 << 20, 1 << 20);
        let code = bytes::Bytes::from(vec![0u8; MAX_QUEUED_BYTES / 3]);
        let deploying = |number: u64| BlockStateChanges {
            block_hash: hash(number),
            parent_hash: hash(number - 1),
            fork: FORK,
            generation: 0,
            changes: StateChanges::AccessList(Arc::new(BlockAccessList::from_accounts(vec![
                AccountChanges::new(address(number))
                    .with_code_changes(vec![CodeChange::new(1, code.clone())]),
            ]))),
            storage_roots: Vec::new(),
            prior_storage_roots: Vec::new(),
        };
        let bytes = changes_bytes(&deploying(1).into());
        assert!(2 * bytes <= MAX_QUEUED_BYTES && 3 * bytes > MAX_QUEUED_BYTES);
        assert!(2 * bytes <= KNOWN_MAX_BYTES && 3 * bytes > KNOWN_MAX_BYTES);

        let mut control = cache.control();
        assert!(cache.push_queued(&mut control, deploying(1)));
        assert!(cache.push_queued(&mut control, deploying(2)));
        assert!(
            !cache.push_queued(&mut control, deploying(3)),
            "deployed bytecode took the queue over its byte cap"
        );
        assert_eq!(control.queue_bytes, 2 * bytes);
        for number in 1..=3 {
            FlatStateCache::remember(&mut control, Arc::new(deploying(number).into()));
        }
        assert_eq!(control.known.len(), 2);
        assert!(control.known_bytes <= KNOWN_MAX_BYTES);

        // An update list with room for more updates than the cap holds, and none in it.
        let roomy = block(
            4,
            3,
            Vec::with_capacity(MAX_QUEUED_BYTES / size_of::<AccountUpdate>() + 1),
            hash(100),
        );
        assert!(
            changes_bytes(&InternalBlockStateChanges::from(block(
                4,
                3,
                Vec::with_capacity(MAX_QUEUED_BYTES / size_of::<AccountUpdate>() + 1),
                hash(100),
            ))) > MAX_QUEUED_BYTES
        );
        assert!(
            !cache.push_queued(&mut control, roomy),
            "spare capacity took the queue over its byte cap"
        );

        // An access list with room for more accounts than the cap holds, and none in it.
        let roomy_list = BlockStateChanges {
            changes: StateChanges::AccessList(Arc::new(BlockAccessList::with_capacity(
                MAX_QUEUED_BYTES / size_of::<AccountChanges>() + 1,
            ))),
            ..deploying(5)
        };
        assert!(
            changes_bytes(&InternalBlockStateChanges::from(BlockStateChanges {
                changes: StateChanges::AccessList(Arc::new(BlockAccessList::with_capacity(
                    MAX_QUEUED_BYTES / size_of::<AccountChanges>() + 1,
                ))),
                ..deploying(5)
            })) > MAX_QUEUED_BYTES
        );
        assert!(
            !cache.push_queued(&mut control, roomy_list),
            "an access list's spare capacity took the queue over its byte cap"
        );
    }

    /// Freezing sparse `Vec<AccountUpdate>` batches into `Arc<[AccountUpdate]>` drops spare
    /// vector capacity, while many small batches still count their per-`Arc` header and pointer
    /// overhead against both queue and recent-block byte caps.
    #[test]
    fn batched_updates_trim_spare_capacity_and_account_for_arc_overhead() {
        let cache = cache(1 << 20, 1 << 20);
        // Sparse Vec (huge capacity, 1 element) converted to Arc<[AccountUpdate]> sheds spare room.
        let mut sparse = Vec::with_capacity(MAX_QUEUED_BYTES / size_of::<AccountUpdate>() + 1);
        sparse.push(AccountUpdate::new(address(1)));
        let frozen: Arc<[AccountUpdate]> = Arc::from(sparse);
        let sparse_block = InternalBlockStateChanges {
            block_hash: hash(1),
            parent_hash: hash(0),
            fork: FORK,
            generation: 0,
            changes: InternalStateChanges::BatchedUpdates(vec![frozen]),
            storage_roots: Vec::new(),
            prior_storage_roots: Vec::new(),
        };
        assert!(
            changes_bytes(&sparse_block) < 1024,
            "frozen slice must not retain spare Vec capacity"
        );
        // Empty block changes still account for the outer `Arc` header, struct body, and deque
        // pointer slot so near-limit admissions cannot overshoot the nominal cap.
        let empty_block = InternalBlockStateChanges {
            block_hash: hash(99),
            parent_hash: hash(98),
            fork: FORK,
            generation: 0,
            changes: InternalStateChanges::BatchedUpdates(Vec::new()),
            storage_roots: Vec::new(),
            prior_storage_roots: Vec::new(),
        };
        assert_eq!(
            changes_bytes(&empty_block),
            ARC_HEADER_BYTES
                + size_of::<InternalBlockStateChanges>()
                + size_of::<Arc<InternalBlockStateChanges>>()
        );
        let mut control = cache.control();
        assert!(cache.push_queued(&mut control, sparse_block));

        // Many tiny 1-element batches: each carries Arc<[AccountUpdate]> fat pointer + 2*usize
        // Arc header + 1 AccountUpdate, which must trip MAX_QUEUED_BYTES and KNOWN_MAX_BYTES.
        let per_batch_min =
            size_of::<Arc<[AccountUpdate]>>() + 2 * size_of::<usize>() + size_of::<AccountUpdate>();
        let batch_count = MAX_QUEUED_BYTES / per_batch_min + 1;
        let small_batches = |number: u64, count: usize| {
            let batches: Vec<Arc<[AccountUpdate]>> = (0..count)
                .map(|i| Arc::from(vec![AccountUpdate::new(address(i as u64))]))
                .collect();
            InternalBlockStateChanges {
                block_hash: hash(number),
                parent_hash: hash(number - 1),
                fork: FORK,
                generation: 0,
                changes: InternalStateChanges::BatchedUpdates(batches),
                storage_roots: Vec::new(),
                prior_storage_roots: Vec::new(),
            }
        };
        let huge_small = small_batches(2, batch_count);
        assert!(changes_bytes(&huge_small) > MAX_QUEUED_BYTES);
        assert!(
            !cache.push_queued(&mut control, huge_small),
            "many small Arc batches must trip the queue byte cap"
        );

        let third_count = (KNOWN_MAX_BYTES / 3) / per_batch_min + 1;
        for number in 10..=13 {
            FlatStateCache::remember(&mut control, Arc::new(small_batches(number, third_count)));
        }
        assert!(control.known_bytes <= KNOWN_MAX_BYTES);
        assert!(control.known.len() < 4);
    }

    /// Native `[u64; 4]` slot values round-trip identically through fills, block applies,
    /// fork overlays, and `for_each_entry`, and `InternalStateChanges::BatchedUpdates` applies
    /// identically to `StateChanges::Updates`.
    #[test]
    fn native_limbs_and_batched_updates_round_trip() {
        let cache = cache(4 << 20, 4 << 20);
        let view0 = cache.attach(hash(0), FORK, true, || true).unwrap();
        let filled_val = U256([
            0x0123_4567_89ab_cdef,
            0xfedc_ba98_7654_3210,
            0x1122_3344_5566_7788,
            0x99aa_bbcc_ddee_ff00,
        ]);
        let updated_val = U256([
            0xaaaa_bbbb_cccc_dddd,
            0x1111_2222_3333_4444,
            0x5555_6666_7777_8888,
            0x9999_0000_eeee_ffff,
        ]);
        let slot1 = hash(1);
        let slot2 = hash(2);
        let filled_hash = view0.fill_account_with_hash(address(1), AccountState::default());
        assert_eq!(filled_hash, Some(keccak(address(1))));
        view0.fill_storage(address(1), slot1, filled_val);
        assert_eq!(view0.storage(address(1), slot1), Some(filled_val));

        let mut u1 = AccountUpdate::new(address(1));
        u1.info = info(1, 50);
        u1.added_storage.insert(slot1, updated_val);
        let mut u2 = AccountUpdate::new(address(1));
        u2.info = info(2, 75);
        u2.added_storage.insert(slot2, filled_val);
        let changes = InternalBlockStateChanges {
            block_hash: hash(1),
            parent_hash: hash(0),
            fork: FORK,
            generation: cache.generation(),
            changes: InternalStateChanges::BatchedUpdates(vec![
                Arc::from(vec![u1]),
                Arc::from(vec![u2]),
            ]),
            storage_roots: vec![(keccak(address(1)), hash(99))],
            prior_storage_roots: Vec::new(),
        };
        assert!(changes_bytes(&changes) > size_of::<InternalBlockStateChanges>());
        cache.enqueue_internal(changes);
        cache.settle();

        let view1 = view(&cache, 1);
        assert_eq!(view1.storage(address(1), slot1), Some(updated_val));
        assert_eq!(view1.storage(address(1), slot2), Some(filled_val));
        assert_eq!(view1.account(address(1)).unwrap().state.nonce, 2);

        // ForkOverlay at parent hash(0) must restore `filled_val` for `slot1`.
        let overlay = cache.attach(hash(0), FORK, false, || false).unwrap();
        assert!(overlay.is_overlay());
        assert_eq!(overlay.storage(address(1), slot1), Some(filled_val));
        assert_eq!(overlay.storage(address(1), slot2), None);

        // `for_each_entry` reports native limbs accurately too.
        let mut seen = std::collections::HashMap::new();
        cache.for_each_entry(
            |_, _| {},
            |addr, key, val| {
                seen.insert((addr, key), val);
            },
        );
        assert_eq!(seen.get(&(address(1), slot1)), Some(&updated_val));
        assert_eq!(seen.get(&(address(1), slot2)), Some(&filled_val));
    }
}
