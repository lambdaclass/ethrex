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
//! budget, which caps the retained capacity of the slab, its metadata (and wide-value pool for
//! slots), and the table's allocation (old and replacement buffers overlap briefly during shard
//! growth). Storage slot entries are packed into a single 64-byte cache-line-aligned
//! [`SlotEntry`] holding the full 20-byte address, full 32-byte slot key, 4-byte wipe
//! generation, 1-byte atomic SIEVE/encoding metadata, and 7-byte inline value window (with a
//! per-shard 32-byte-aligned `wide_values` pool for values whose significant bytes span > 7
//! bytes). The table is
//! capped at 75% live occupancy of its power-of-two bucket count (below hashbrown's 87.5%
//! nominal load limit), and whenever eviction or removal tombstones exhaust its remaining
//! growth headroom it is cleared and repopulated in place from the slab so it never grows past
//! its share.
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
use std::mem::{align_of, size_of};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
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
/// Shift of the 5-bit [`SlotEntry`] value encoding tag inside `SlotEntry::meta`.
const SLOT_KIND_SHIFT: u8 = 2;
/// Mask of the 5-bit [`SlotEntry`] value encoding tag after shifting by [`SLOT_KIND_SHIFT`].
const SLOT_KIND_MASK: u8 = 0x1F;
/// Maximum byte offset for inline 7-byte little-endian window encodings (`0..=25`).
/// `kind == 0` covers `0`, booleans, counters, timestamps, and 6-decimal balances `< 2^56`;
/// `kind == 1..=25` covers shifted values whose non-zero bytes fit in `bytes[kind..kind + 7]`.
const SLOT_KIND_INLINE_MAX_SHIFT: u8 = 25;
/// Inline encoding where bytes `0..7` are stored in `payload` and bytes `7..32` are all `0xFF`
/// (covers `U256::MAX` infinite approvals and negative `int256` values in `[-2^56, -1]`).
const SLOT_KIND_ONES_HI: u8 = 30;
/// Wide-value encoding: `u32::from_le_bytes(payload[0..4])` indexes `SlotSlab::wide_values`.
const SLOT_KIND_WIDE: u8 = 31;
/// Sentinel head of `SlotSlab::wide_free_head` indicating no freed wide-value slot.
const WIDE_FREE_NONE: u32 = u32::MAX;
/// Sentinel head of `SlotSlab::entry_free_head` indicating no vacant slab entry position.
const ENTRY_FREE_NONE: u32 = u32::MAX;
/// Target wide-value pool share (`5 / 8 = 62.5%` of `max_entries`) when budgeting a slot
/// shard's 64-byte inline entries alongside its 32-byte `wide_values` pool.
const SLOT_WIDE_RATIO_NUM: usize = 5;
const SLOT_WIDE_RATIO_DEN: usize = 8;

/// [`AccountEntry::flags`] bit of an account that does not exist at the cached state.
const ACCOUNT_ABSENT: u32 = 1;

/// Result of [`FlatStateCache::try_view_at`], distinguishing transient control-lock or queue
/// contention from tip mismatch or a disabled cache so callers wait on the right signal.
#[derive(Debug)]
pub enum TryViewOutcome {
    Attached {
        view: Arc<FlatStateView>,
        generation: u64,
        slot_generation: u64,
    },
    /// Control lock is held or block changes are still queued; caller may back off briefly.
    ContendedOrQueued,
    /// Cache tip does not match `(parent_hash, fork)`; caller should wait for a head change.
    TipMismatch,
    /// Cache is disabled.
    Disabled,
}

/// Outcome of a speculative warm-start fill into [`FlatStateView`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmFillOutcome {
    /// Entry was inserted into the cache slab for the current epoch.
    Inserted,
    /// Entry was already present at the current epoch (and wipe generation for slots).
    AlreadyPresent,
    /// Target shard was already at capacity; skipped without running an eviction sweep.
    ShardFull,
    /// Target shard or wipe-map lock was contended by foreground work; skipped without blocking.
    Contended,
    /// Cancelled by foreground activity right before admission.
    Cancelled,
    /// Cache was disabled, view did not permit fills, or epoch changed before insertion.
    Stale,
}

/// Bounded keys-only sample exported from [`FlatStateCache::sample_hot_keys`] for restart
/// warm-start persistence. Contains strictly addresses and storage-slot keys — never state
/// values, balances, nonces, roots, or bytecode.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SampledHotKeys {
    /// Distinct account addresses ordered hottest-first (SIEVE count 3 -> 2 -> 1 -> 0).
    pub accounts: Vec<Address>,
    /// Number of leading entries in `accounts` belonging to the hot core (SIEVE count >= 2
    /// or owners of SIEVE >= 2 slots).
    pub hot_account_count: usize,
    /// Storage slots as `(account_idx, slot)` ordered hottest-first, where every
    /// `account_idx` is a valid index into `accounts`.
    pub slots: Vec<(u32, H256)>,
    /// Number of leading entries in `slots` belonging to the hot core (SIEVE count >= 2).
    pub hot_slot_count: usize,
}

/// Result of [`FlatStateCache::sample_hot_keys_bounded`], carrying shard sampling coverage so
/// callers never overwrite a healthy checkpoint with an incomplete or aborted sample.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SampledHotKeysOutcome {
    pub keys: SampledHotKeys,
    pub account_shards_sampled: usize,
    pub slot_shards_sampled: usize,
    pub account_shards_truncated: usize,
    pub slot_shards_truncated: usize,
    pub total_shards: usize,
    pub wipe_map_sampled: bool,
    /// Observed length of `FlatStateCache::wipes` during this sample so callers can size
    /// future off-lock preallocation buffers without allocating under the wipe read lock.
    pub wipe_map_len: usize,
    pub aborted: bool,
}

impl SampledHotKeysOutcome {
    /// Returns `true` iff sampling finished without foreground abort, read the wipe map cleanly,
    /// and fully sampled at least 75% of shards for each requested table without lock-time or
    /// inspection-cap truncation.
    pub fn is_complete(&self, sampled_accounts: bool, sampled_slots: bool) -> bool {
        if self.aborted || !self.wipe_map_sampled || self.total_shards == 0 {
            return false;
        }
        let min_shards = self.total_shards.saturating_mul(3).div_ceil(4);
        (!sampled_accounts || self.account_shards_sampled >= min_shards)
            && (!sampled_slots || self.slot_shards_sampled >= min_shards)
    }

    pub fn had_contention_or_truncation(
        &self,
        sampled_accounts: bool,
        sampled_slots: bool,
    ) -> bool {
        self.aborted
            || !self.wipe_map_sampled
            || (sampled_accounts
                && (self.account_shards_sampled < self.total_shards
                    || self.account_shards_truncated > 0))
            || (sampled_slots
                && (self.slot_shards_sampled < self.total_shards || self.slot_shards_truncated > 0))
    }
}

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
    fn matches_key(&self, key: &Self::Key) -> bool;
    fn matches_entry(&self, other: &Self) -> bool;
}

/// 32-byte-aligned wide storage slot value stored in `SlotSlab::wide_values`.
///
/// Explicit 32-byte alignment guarantees every wide value starts at byte offset `0` or `32`
/// within a 64-byte cache line and can never straddle two cache lines.
#[repr(C, align(32))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WideSlotValue([u64; 4]);

const _: () = assert!(size_of::<WideSlotValue>() == 32);
const _: () = assert!(align_of::<WideSlotValue>() == 32);

/// Decoded storage slot state returned from a slab lookup or stored in [`UndoBlock`] /
/// [`ForkOverlay`], decoupled from any shard's `wide_values` pool indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CachedSlotValue {
    /// The account's wipe generation when the slot was cached; see the module docs.
    wipe_gen: u32,
    /// Native little-endian limbs (`U256.0`), avoiding big-endian byte swaps on hits and fills.
    value: [u64; 4],
}

#[inline(always)]
fn slot_entry_kind(meta: u8) -> u8 {
    (meta >> SLOT_KIND_SHIFT) & SLOT_KIND_MASK
}

#[inline(always)]
fn slot_meta(kind: u8, count: u8) -> u8 {
    OCCUPIED | ((kind & SLOT_KIND_MASK) << SLOT_KIND_SHIFT) | (count & COUNT_MASK)
}

#[inline(always)]
fn wide_idx_payload(idx: u32) -> [u8; 7] {
    let b = idx.to_le_bytes();
    [b[0], b[1], b[2], b[3], 0, 0, 0]
}

/// Attempts to encode `value` losslessly into `(kind, [u8; 7])` inline inside a 64-byte
/// [`SlotEntry`]. Returns `None` when the significant bytes span > 7 bytes and must be stored
/// in `SlotSlab::wide_values`.
#[inline]
fn encode_slot_inline(value: [u64; 4]) -> Option<(u8, [u8; 7])> {
    // Fast path 1: U256 < 2^56 (zero/absent slots, booleans, counters, timestamps, USDC/USDT).
    if value[1] == 0 && value[2] == 0 && value[3] == 0 && value[0] < (1u64 << 56) {
        let b = value[0].to_le_bytes();
        return Some((0, [b[0], b[1], b[2], b[3], b[4], b[5], b[6]]));
    }
    // Fast path 2: high 25 bytes all 0xFF (`U256::MAX` infinite approvals, negative int256).
    if value[1] == u64::MAX
        && value[2] == u64::MAX
        && value[3] == u64::MAX
        && (value[0] >> 56) == 0xFF
    {
        let b = value[0].to_le_bytes();
        return Some((
            SLOT_KIND_ONES_HI,
            [b[0], b[1], b[2], b[3], b[4], b[5], b[6]],
        ));
    }
    // Fast path 3: shifted 7-byte non-zero window (e.g. exact ETH multiples with trailing zeros).
    let tz_bits = if value[0] != 0 {
        value[0].trailing_zeros()
    } else if value[1] != 0 {
        64 + value[1].trailing_zeros()
    } else if value[2] != 0 {
        128 + value[2].trailing_zeros()
    } else {
        192 + value[3].trailing_zeros()
    };
    let lz_bits = if value[3] != 0 {
        value[3].leading_zeros()
    } else if value[2] != 0 {
        64 + value[2].leading_zeros()
    } else if value[1] != 0 {
        128 + value[1].leading_zeros()
    } else {
        192 + value[0].leading_zeros()
    };
    let first_nz_byte = (tz_bits / 8) as usize;
    let last_nz_byte = 31usize.saturating_sub((lz_bits / 8) as usize);
    if last_nz_byte.saturating_sub(first_nz_byte) < 7 {
        let shift = first_nz_byte.min(usize::from(SLOT_KIND_INLINE_MAX_SHIFT));
        let mut bytes = [0u8; 32];
        bytes[0..8].copy_from_slice(&value[0].to_le_bytes());
        bytes[8..16].copy_from_slice(&value[1].to_le_bytes());
        bytes[16..24].copy_from_slice(&value[2].to_le_bytes());
        bytes[24..32].copy_from_slice(&value[3].to_le_bytes());
        let mut payload = [0u8; 7];
        payload.copy_from_slice(&bytes[shift..shift + 7]);
        return Some((shift as u8, payload));
    }
    None
}

/// Decodes a [`SlotEntry`]'s value from its 5-bit `kind`, 7-byte `payload`, and the shard's
/// `wide_values` pool.
#[inline]
fn decode_slot_value(
    kind: u8,
    payload: [u8; 7],
    wide_values: &[WideSlotValue],
) -> Option<[u64; 4]> {
    if kind == 0 {
        let lo = u64::from_le_bytes([
            payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], payload[6], 0,
        ]);
        return Some([lo, 0, 0, 0]);
    }
    if kind == SLOT_KIND_WIDE {
        let idx = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
        return wide_values.get(idx).map(|w| w.0);
    }
    if kind == SLOT_KIND_ONES_HI {
        let lo = u64::from_le_bytes([
            payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], payload[6],
            0xFF,
        ]);
        return Some([lo, u64::MAX, u64::MAX, u64::MAX]);
    }
    if kind <= SLOT_KIND_INLINE_MAX_SHIFT {
        let shift = usize::from(kind);
        let mut bytes = [0u8; 32];
        bytes[shift..shift + 7].copy_from_slice(&payload);
        return Some([
            u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]),
            u64::from_le_bytes([
                bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
                bytes[15],
            ]),
            u64::from_le_bytes([
                bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22],
                bytes[23],
            ]),
            u64::from_le_bytes([
                bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30],
                bytes[31],
            ]),
        ]);
    }
    None
}

/// A cached storage slot packed into a single 64-byte cache line. The value of an absent or
/// zeroed slot is cached as zero too.
#[repr(C, align(64))]
struct SlotEntry {
    slot: [u8; 32],
    address: [u8; 20],
    /// The account's wipe generation when the slot was cached; see the module docs.
    wipe_gen: u32,
    /// Inline 7-byte value window or little-endian `u32` index into `SlotSlab::wide_values`.
    payload: [u8; 7],
    /// Bit 7: `OCCUPIED`, bits 2..7: 5-bit value encoding kind, bits 0..2: 2-bit SIEVE count.
    meta: AtomicU8,
}

const _: () = assert!(size_of::<SlotEntry>() == 64);
const _: () = assert!(align_of::<SlotEntry>() == 64);

impl SlotEntry {
    #[inline(always)]
    fn new_inline(
        address: [u8; 20],
        slot: [u8; 32],
        wipe_gen: u32,
        kind: u8,
        payload: [u8; 7],
    ) -> Self {
        Self {
            slot,
            address,
            wipe_gen,
            payload,
            meta: AtomicU8::new(slot_meta(kind, 0)),
        }
    }

    #[inline(always)]
    fn new_wide(address: [u8; 20], slot: [u8; 32], wipe_gen: u32, wide_idx: u32) -> Self {
        Self {
            slot,
            address,
            wipe_gen,
            payload: wide_idx_payload(wide_idx),
            meta: AtomicU8::new(slot_meta(SLOT_KIND_WIDE, 0)),
        }
    }

    #[inline(always)]
    fn matches_key(&self, address: &[u8; 20], slot: &[u8; 32]) -> bool {
        self.slot == *slot && self.address == *address
    }

    #[inline(always)]
    fn wide_idx(&self) -> u32 {
        u32::from_le_bytes([
            self.payload[0],
            self.payload[1],
            self.payload[2],
            self.payload[3],
        ])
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

    #[inline(always)]
    fn matches_key(&self, key: &Self::Key) -> bool {
        self.address == *key
    }

    #[inline(always)]
    fn matches_entry(&self, other: &Self) -> bool {
        self.address == other.address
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

/// O(1) lower bound on [`changes_bytes`] covering only the outer headers, root vectors, and
/// top-level change buffer capacity so oversized blocks can be rejected without walking entries.
fn changes_outer_lower_bound(changes: &InternalBlockStateChanges) -> usize {
    let outer_body = match &changes.changes {
        InternalStateChanges::Updates(updates) => updates
            .capacity()
            .saturating_mul(size_of::<AccountUpdate>()),
        InternalStateChanges::BatchedUpdates(batches) => batches
            .capacity()
            .saturating_mul(size_of::<Arc<[AccountUpdate]>>()),
        InternalStateChanges::AccessList(bal) => ARC_HEADER_BYTES
            .saturating_add(size_of::<BlockAccessList>())
            .saturating_add(
                bal.accounts_capacity()
                    .saturating_mul(size_of::<AccountChanges>()),
            ),
    };
    outer_body
        .saturating_add(ARC_HEADER_BYTES)
        .saturating_add(size_of::<InternalBlockStateChanges>())
        .saturating_add(size_of::<SizedChanges>())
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
    // Include the outer `Arc<InternalBlockStateChanges>` refcount header and its `SizedChanges`
    // slot inside `Control::queue` / `Control::known`.
    body.saturating_add(ARC_HEADER_BYTES)
        .saturating_add(size_of::<InternalBlockStateChanges>())
        .saturating_add(size_of::<SizedChanges>())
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

/// Most live entries a table of `buckets` power-of-two buckets holds (75% live load).
///
/// For every representable power-of-two `buckets >= 16` within hashbrown's layout limit
/// (which `u32` slab positions stay well below), hashbrown's nominal capacity is
/// `7/8 * buckets`, leaving at least `1/8 * buckets` of tombstone headroom after every
/// explicit in-place rebuild, and `HashTable::with_capacity(max_live_for_buckets(buckets))`
/// allocates exactly `buckets` buckets.
fn max_live_for_buckets(buckets: usize) -> usize {
    (buckets / 4).saturating_mul(3)
}

/// Smallest power-of-two bucket count (`>= 16`) whose live-load ceiling covers `entries`.
fn table_buckets_for(entries: usize) -> Option<usize> {
    let mut buckets = 16usize;
    while max_live_for_buckets(buckets) < entries {
        buckets = buckets.checked_mul(2)?;
    }
    Some(buckets)
}

/// Most entries of `entry_size` bytes a shard of `shard_bytes` can hold: the slab and its
/// metadata, plus a power-of-two table capped at 75% live load so tombstones can be cleared by
/// an explicit in-place rebuild without growing the table past its share.
fn max_entries_for(shard_bytes: usize, entry_size: usize) -> usize {
    let per_entry = entry_size.saturating_add(1);
    let mut best = 0;
    let mut buckets = 16usize;
    loop {
        let table = table_bytes_bound(buckets);
        if table > shard_bytes {
            return best;
        }
        let by_table = max_live_for_buckets(buckets);
        let by_bytes = (shard_bytes - table) / per_entry;
        best = best.max(by_table.min(by_bytes).min(u32::MAX as usize));
        let Some(next) = buckets.checked_mul(2) else {
            return best;
        };
        buckets = next;
    }
}

/// Computes `(max_entries, max_wide)` for a slot shard of `shard_bytes`, guaranteeing
/// `max_entries * size_of::<SlotEntry>() + max_wide * size_of::<WideSlotValue>()
///  + table_bytes_bound(buckets) <= shard_bytes` for the planned power-of-two `buckets`.
fn slot_shard_limits(shard_bytes: usize) -> (usize, usize) {
    const ENTRY_BYTES: usize = size_of::<SlotEntry>();
    const WIDE_BYTES: usize = size_of::<WideSlotValue>();
    const WEIGHTED_PER_ENTRY: usize =
        ENTRY_BYTES * SLOT_WIDE_RATIO_DEN + WIDE_BYTES * SLOT_WIDE_RATIO_NUM;

    let mut best_entries = 0usize;
    let mut best_wide = 0usize;
    let mut buckets = 16usize;
    loop {
        let table = table_bytes_bound(buckets);
        if table > shard_bytes {
            return (best_entries, best_wide);
        }
        let avail = shard_bytes - table;
        let by_table = max_live_for_buckets(buckets);
        let by_bytes =
            ((avail as u128 * SLOT_WIDE_RATIO_DEN as u128) / WEIGHTED_PER_ENTRY as u128) as usize;
        // Allow a single inline entry in tiny shards that fit 1 `SlotEntry` + 16-bucket table
        // even when there is not enough room for an extra wide slot.
        let by_bytes = if by_bytes == 0 && avail >= ENTRY_BYTES {
            1
        } else {
            by_bytes
        };
        let entries = by_table.min(by_bytes).min(u32::MAX as usize);
        let wide = if entries > 0 {
            let rem = avail.saturating_sub(entries.saturating_mul(ENTRY_BYTES));
            (rem / WIDE_BYTES).min(entries).min(WIDE_FREE_NONE as usize)
        } else {
            0
        };
        if entries > best_entries || (entries == best_entries && wide > best_wide) {
            best_entries = entries;
            best_wide = wide;
        }
        let Some(next) = buckets.checked_mul(2) else {
            return (best_entries, best_wide);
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

    #[inline]
    fn position(&self, probe: u64, key: &E::Key) -> Option<usize> {
        let entries = &self.entries;
        self.table
            .find(probe, |&i| {
                usize::try_from(i)
                    .ok()
                    .and_then(|i| entries.get(i))
                    .is_some_and(|entry| entry.matches_key(key))
            })
            .and_then(|&i| usize::try_from(i).ok())
    }

    #[inline]
    fn position_of_entry(&self, probe: u64, target: &E) -> Option<usize> {
        let entries = &self.entries;
        self.table
            .find(probe, |&i| {
                usize::try_from(i)
                    .ok()
                    .and_then(|i| entries.get(i))
                    .is_some_and(|entry| entry.matches_entry(target))
            })
            .and_then(|&i| usize::try_from(i).ok())
    }

    /// Projects the entry under `key`, raising its SIEVE count. Takes `&self`: callers hold
    /// the read lock.
    #[inline]
    fn get_with<R>(&self, probe: u64, key: &E::Key, f: impl FnOnce(&E) -> R) -> Option<R> {
        let i = self.position(probe, key)?;
        if let Some(meta) = self.meta.get(i) {
            let current = meta.load(Ordering::Relaxed);
            if current & COUNT_MASK < COUNT_MASK {
                meta.store(current.saturating_add(1), Ordering::Relaxed);
            }
        }
        self.entries.get(i).map(f)
    }

    /// Projects the entry under `key`, leaving its count alone.
    #[inline]
    fn peek_with<R>(&self, probe: u64, key: &E::Key, f: impl FnOnce(&E) -> R) -> Option<R> {
        self.entries.get(self.position(probe, key)?).map(f)
    }

    /// The entry under `key`, leaving its count alone.
    #[inline]
    fn peek(&self, probe: u64, key: &E::Key) -> Option<E> {
        self.entries.get(self.position(probe, key)?).copied()
    }

    /// Stores `entry`, replacing the entry under its key if there is one (keeping its count),
    /// or as a new entry with a count of 0, evicting one if the shard is full. A shard that can
    /// hold no entry stores nothing.
    fn upsert(&mut self, probe: u64, entry: E, max_entries: usize, rehash: &impl Fn(&E) -> u64) {
        if let Some(i) = self.position_of_entry(probe, &entry) {
            if let Some(slot) = self.entries.get_mut(i) {
                *slot = entry;
            }
            return;
        }
        self.insert_new(probe, entry, max_entries, rehash);
    }

    /// Stores `entry` unless its key is already held. Returns `true` iff a new entry was inserted.
    fn insert_if_absent(
        &mut self,
        probe: u64,
        entry: E,
        max_entries: usize,
        rehash: &impl Fn(&E) -> u64,
    ) -> bool {
        if self.position_of_entry(probe, &entry).is_none() {
            self.insert_new(probe, entry, max_entries, rehash);
            true
        } else {
            false
        }
    }

    /// Allocates an empty slab with pre-reserved backing vectors and hash table so speculative
    /// warm-start can install it into an empty shard in O(1) without allocating or rehashing
    /// under the shard write lock.
    fn with_preallocated_capacity(target: usize) -> Self {
        let wanted_table = target.saturating_mul(2).saturating_add(2);
        Self {
            table: HashTable::with_capacity(wanted_table),
            entries: Vec::with_capacity(target),
            meta: Vec::with_capacity(target),
            hand: 0,
            live: 0,
        }
    }

    /// Moves all live entries from `self` into a preallocated `fresh` slab with ZERO allocation
    /// under the shard write lock, preserving exact SIEVE counts, and returns the old backing
    /// buffers so the caller drops/frees them strictly outside the lock.
    fn migrate_into_preallocated(
        &mut self,
        mut fresh: Self,
        rehash: &impl Fn(&E) -> u64,
    ) -> Option<(Vec<E>, Vec<AtomicU8>, HashTable<u32>)> {
        if self.live >= fresh.entries.capacity()
            || self.live >= fresh.meta.capacity()
            || self.live >= fresh.table.capacity()
        {
            return None;
        }
        let old_entries = std::mem::take(&mut self.entries);
        let old_meta = std::mem::take(&mut self.meta);
        for (entry, meta) in old_entries.iter().copied().zip(old_meta.iter()) {
            let m = meta.load(Ordering::Relaxed);
            if m & OCCUPIED == 0 {
                continue;
            }
            let pos = fresh.entries.len();
            let Ok(position) = u32::try_from(pos) else {
                break;
            };
            let probe = rehash(&entry);
            fresh.entries.push(entry);
            fresh.meta.push(AtomicU8::new(m));
            let entries_ref = &fresh.entries;
            fresh.table.insert_unique(probe, position, |&i| {
                usize::try_from(i)
                    .ok()
                    .and_then(|i| entries_ref.get(i))
                    .map_or(0, rehash)
            });
            fresh.live = fresh.live.saturating_add(1);
        }
        let old_table = std::mem::replace(&mut self.table, fresh.table);
        self.entries = fresh.entries;
        self.meta = fresh.meta;
        self.hand = 0;
        self.live = fresh.live;
        Some((old_entries, old_meta, old_table))
    }

    /// Whether this slab has pre-reserved capacity for one more entry in `entries`, `meta`, AND
    /// `table` so speculative warm-start insertion performs ZERO allocation, ZERO rehashing,
    /// and ZERO eviction under the shard write lock.
    fn has_free_preallocated_slot(&self, max_entries: usize) -> bool {
        self.entries.len() < max_entries
            && self.entries.len() < self.entries.capacity()
            && self.meta.len() < self.meta.capacity()
            && self.table.len() < self.table.capacity()
    }

    fn insert_preallocated_no_grow(&mut self, probe: u64, entry: E, rehash: &impl Fn(&E) -> u64) {
        self.entries.push(entry);
        self.meta.push(AtomicU8::new(OCCUPIED));
        let index = self.entries.len().saturating_sub(1);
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

    fn insert_if_absent_no_evict(
        &mut self,
        probe: u64,
        entry: E,
        max_entries: usize,
        rehash: &impl Fn(&E) -> u64,
    ) -> Result<bool, ()> {
        if self.position_of_entry(probe, &entry).is_some() {
            return Ok(false);
        }
        if !self.has_free_preallocated_slot(max_entries) {
            return Err(());
        }
        self.insert_preallocated_no_grow(probe, entry, rehash);
        Ok(true)
    }

    fn insert_new(
        &mut self,
        probe: u64,
        entry: E,
        max_entries: usize,
        rehash: &impl Fn(&E) -> u64,
    ) {
        if max_entries == 0 {
            return;
        }
        if self.entries.len() < max_entries
            && (self.entries.len() == self.entries.capacity()
                || self.entries.len() >= max_live_for_buckets(self.table.num_buckets()))
        {
            self.grow(max_entries, rehash);
        }
        let position = if self.entries.len() < max_entries
            && self.entries.len() < self.entries.capacity()
        {
            let Ok(position) = u32::try_from(self.entries.len()) else {
                return;
            };
            self.ensure_table_headroom(rehash);
            self.entries.push(entry);
            self.meta.push(AtomicU8::new(OCCUPIED));
            position
        } else {
            let Some(index) = self.evict(rehash) else {
                return;
            };
            let Ok(position) = u32::try_from(index) else {
                return;
            };
            self.ensure_table_headroom(rehash);
            let (Some(slot), Some(meta)) = (self.entries.get_mut(index), self.meta.get_mut(index))
            else {
                return;
            };
            *slot = entry;
            *meta.get_mut() = OCCUPIED;
            position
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

    /// Rebuilds the index table in place when tombstones from evictions or removals have
    /// exhausted its remaining growth headroom, so the next `insert_unique` cannot grow the
    /// table past the shard's byte share.
    ///
    /// When `self.table.is_empty()` and `capacity() == 0` (every prior entry was removed,
    /// leaving tombstones), `HashTable::clear` is a no-op; skipping the rebuild here is safe
    /// because the subsequent `insert_unique` either reuses a tombstone or triggers
    /// hashbrown's in-place rehash (`new_items = 1 <= full_capacity / 2` for `buckets >= 16`)
    /// without reallocating.
    ///
    /// Must be called before marking the incoming slab position `OCCUPIED`, so the rebuild
    /// does not insert it ahead of the caller's `insert_unique`. If `rehash` unwinds partway
    /// through repopulation, the slab is reset to empty so `Shard::write` never observes a
    /// half-rebuilt index.
    #[inline]
    fn ensure_table_headroom(&mut self, rehash: &impl Fn(&E) -> u64) {
        if !self.table.is_empty() && self.table.capacity() == self.table.len() {
            self.rebuild_table_in_place(rehash);
        }
    }

    #[cold]
    #[inline(never)]
    fn rebuild_table_in_place(&mut self, rehash: &impl Fn(&E) -> u64) {
        struct ResetOnUnwind<'a, E: Keyed> {
            slab: &'a mut Slab<E>,
            armed: bool,
        }
        impl<E: Keyed> Drop for ResetOnUnwind<'_, E> {
            fn drop(&mut self) {
                if self.armed {
                    *self.slab = Slab::new();
                }
            }
        }
        let mut guard = ResetOnUnwind {
            slab: self,
            armed: true,
        };
        guard.slab.table.clear();
        Self::populate_table(
            &mut guard.slab.table,
            &guard.slab.entries,
            &mut guard.slab.meta,
            rehash,
        );
        guard.armed = false;
    }

    fn populate_table(
        table: &mut HashTable<u32>,
        entries: &[E],
        meta: &mut [AtomicU8],
        rehash: &impl Fn(&E) -> u64,
    ) {
        for (index, (entry, meta)) in entries.iter().zip(meta).enumerate() {
            if *meta.get_mut() & OCCUPIED == 0 {
                continue;
            }
            let Ok(position) = u32::try_from(index) else {
                continue;
            };
            let probe = rehash(entry);
            table.insert_unique(probe, position, |&i| {
                usize::try_from(i)
                    .ok()
                    .and_then(|i| entries.get(i))
                    .map_or(0, rehash)
            });
        }
    }

    /// Doubles the slab's capacity, up to `max_entries`, and sizes the table to keep low load
    /// during warm-up (targeting twice `target`) while capping at the bucket count planned for
    /// `max_entries` under the 75% live-load ceiling.
    #[cold]
    #[inline(never)]
    fn grow(&mut self, max_entries: usize, rehash: &impl Fn(&E) -> u64) {
        let target = self
            .entries
            .capacity()
            .saturating_mul(2)
            .max(MIN_SLAB_ENTRIES)
            .min(max_entries);
        let Some(max_buckets) = table_buckets_for(max_entries) else {
            return;
        };
        let wanted_buckets = target
            .checked_mul(2)
            .and_then(table_buckets_for)
            .map_or(max_buckets, |buckets| buckets.min(max_buckets));
        if target > self.entries.capacity() {
            let additional = target.saturating_sub(self.entries.len());
            self.entries.reserve_exact(additional);
            self.meta
                .reserve_exact(target.saturating_sub(self.meta.len()));
        }
        if self.table.num_buckets() < wanted_buckets {
            // Construct the replacement explicitly for `wanted_buckets` and populate it from
            // occupied slab positions so the table lands on the exact planned bucket count
            // under the 75% live-load policy rather than letting `reserve` pick a different
            // size.
            let mut next = HashTable::with_capacity(max_live_for_buckets(wanted_buckets));
            Self::populate_table(&mut next, &self.entries, &mut self.meta, rehash);
            self.table = next;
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
            let probe = self.entries.get(index).map_or(0, rehash);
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
            return Some(index);
        }
        None
    }

    /// Drops the entry under `key`, if any, leaving its position free.
    fn remove(&mut self, probe: u64, key: &E::Key) {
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

/// Old [`SlotSlab`] buffers returned by [`SlotSlab::migrate_into_preallocated`] so the caller
/// drops/frees them strictly outside the shard write lock.
type MigratedSlotBuffers = (Vec<SlotEntry>, Vec<WideSlotValue>, HashTable<u32>);

/// One slot shard's 64-byte single-cache-line entries and 32-byte-aligned wide-value overflow pool.
///
/// SIEVE metadata (`OCCUPIED`, 5-bit value encoding kind, and 2-bit SIEVE count) lives directly
/// inside each 64-byte [`SlotEntry`], avoiding a separate metadata array cache miss on every
/// probe and hot-key scan.
struct SlotSlab {
    entries: Vec<SlotEntry>,
    /// Head of intrusive free list of vacant `entries` positions stored in
    /// `entries[idx].payload[0..4]`, or [`ENTRY_FREE_NONE`].
    entry_free_head: u32,
    wide_values: Vec<WideSlotValue>,
    /// Head of intrusive free list stored in `wide_values[idx].0[0]`, or [`WIDE_FREE_NONE`].
    wide_free_head: u32,
    wide_live: usize,
    table: HashTable<u32>,
    hand: usize,
    live: usize,
}

impl SlotSlab {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            entry_free_head: ENTRY_FREE_NONE,
            wide_values: Vec::new(),
            wide_free_head: WIDE_FREE_NONE,
            wide_live: 0,
            table: HashTable::new(),
            hand: 0,
            live: 0,
        }
    }

    /// Bytes the slot shard has allocated across entries, wide values, and the index table.
    fn bytes(&self) -> usize {
        self.entries
            .capacity()
            .saturating_mul(size_of::<SlotEntry>())
            .saturating_add(
                self.wide_values
                    .capacity()
                    .saturating_mul(size_of::<WideSlotValue>()),
            )
            .saturating_add(self.table.allocation_size())
    }

    #[inline]
    fn position(&self, probe: u64, address: &[u8; 20], slot: &[u8; 32]) -> Option<usize> {
        let entries = &self.entries;
        self.table
            .find(probe, |&i| {
                usize::try_from(i)
                    .ok()
                    .and_then(|i| entries.get(i))
                    .is_some_and(|entry| entry.matches_key(address, slot))
            })
            .and_then(|&i| usize::try_from(i).ok())
    }

    /// Looks up `(address, slot)`, raising its 2-bit SIEVE count in place on the same 64-byte
    /// cache line. Takes `&self`: callers hold the shard read lock.
    #[inline]
    fn get_value(
        &self,
        probe: u64,
        address: &[u8; 20],
        slot: &[u8; 32],
    ) -> Option<CachedSlotValue> {
        let i = self.position(probe, address, slot)?;
        let entry = self.entries.get(i)?;
        let meta = entry.meta.load(Ordering::Relaxed);
        if meta & COUNT_MASK < COUNT_MASK {
            entry.meta.store(meta + 1, Ordering::Relaxed);
        }
        let value = decode_slot_value(slot_entry_kind(meta), entry.payload, &self.wide_values)?;
        Some(CachedSlotValue {
            wipe_gen: entry.wipe_gen,
            value,
        })
    }

    /// Looks up `(address, slot)` without modifying its SIEVE count.
    #[inline]
    fn peek_value(
        &self,
        probe: u64,
        address: &[u8; 20],
        slot: &[u8; 32],
    ) -> Option<CachedSlotValue> {
        let i = self.position(probe, address, slot)?;
        let entry = self.entries.get(i)?;
        let meta = entry.meta.load(Ordering::Relaxed);
        let value = decode_slot_value(slot_entry_kind(meta), entry.payload, &self.wide_values)?;
        Some(CachedSlotValue {
            wipe_gen: entry.wipe_gen,
            value,
        })
    }

    /// Returns only the cached `wipe_gen` for `(address, slot)` without decoding wide values.
    #[inline]
    fn peek_wipe_gen(&self, probe: u64, address: &[u8; 20], slot: &[u8; 32]) -> Option<u32> {
        let i = self.position(probe, address, slot)?;
        self.entries.get(i).map(|entry| entry.wipe_gen)
    }

    fn alloc_wide(&mut self, value: [u64; 4], max_wide: usize) -> Option<u32> {
        if self.wide_free_head != WIDE_FREE_NONE {
            let idx = self.wide_free_head;
            let slot = self.wide_values.get_mut(idx as usize)?;
            self.wide_free_head = slot.0[0] as u32;
            slot.0 = value;
            self.wide_live = self.wide_live.saturating_add(1);
            return Some(idx);
        }
        if self.wide_values.len() >= max_wide {
            return None;
        }
        if self.wide_values.len() == self.wide_values.capacity() {
            let target = self
                .wide_values
                .capacity()
                .saturating_mul(2)
                .max(MIN_SLAB_ENTRIES)
                .min(max_wide);
            if target > self.wide_values.capacity() {
                let additional = target.saturating_sub(self.wide_values.len());
                self.wide_values.reserve_exact(additional);
            }
        }
        if self.wide_values.len() >= self.wide_values.capacity() {
            return None;
        }
        let idx = u32::try_from(self.wide_values.len()).ok()?;
        if idx == WIDE_FREE_NONE {
            return None;
        }
        self.wide_values.push(WideSlotValue(value));
        self.wide_live = self.wide_live.saturating_add(1);
        Some(idx)
    }

    fn alloc_wide_no_grow(&mut self, value: [u64; 4], max_wide: usize) -> Option<u32> {
        if self.wide_free_head != WIDE_FREE_NONE {
            let idx = self.wide_free_head;
            let slot = self.wide_values.get_mut(idx as usize)?;
            self.wide_free_head = slot.0[0] as u32;
            slot.0 = value;
            self.wide_live = self.wide_live.saturating_add(1);
            return Some(idx);
        }
        if self.wide_values.len() < max_wide && self.wide_values.len() < self.wide_values.capacity()
        {
            let idx = u32::try_from(self.wide_values.len()).ok()?;
            if idx == WIDE_FREE_NONE {
                return None;
            }
            self.wide_values.push(WideSlotValue(value));
            self.wide_live = self.wide_live.saturating_add(1);
            return Some(idx);
        }
        None
    }

    fn free_wide(&mut self, idx: u32) {
        if let Some(slot) = self.wide_values.get_mut(idx as usize) {
            slot.0[0] = u64::from(self.wide_free_head);
            self.wide_free_head = idx;
            self.wide_live = self.wide_live.saturating_sub(1);
        }
    }

    fn push_free_entry(&mut self, index: usize) {
        let Ok(idx) = u32::try_from(index) else {
            return;
        };
        if idx == ENTRY_FREE_NONE {
            return;
        }
        if let Some(entry) = self.entries.get_mut(index) {
            entry.payload = wide_idx_payload(self.entry_free_head);
            *entry.meta.get_mut() = 0;
            self.entry_free_head = idx;
        }
    }

    fn pop_free_entry(&mut self) -> Option<usize> {
        if self.entry_free_head == ENTRY_FREE_NONE {
            return None;
        }
        let idx = self.entry_free_head as usize;
        let entry = self.entries.get(idx)?;
        self.entry_free_head = entry.wide_idx();
        Some(idx)
    }

    /// Removes `index` from `table`, releases its wide slot if wide, clears `meta`, and
    /// decrements `live`, without pushing `index` onto `entry_free_head`.
    fn vacate_at(&mut self, probe: u64, index: usize) {
        if let Ok(found) = self
            .table
            .find_entry(probe, |&i| usize::try_from(i).is_ok_and(|i| i == index))
        {
            found.remove();
        }
        let wide_to_free = self.entries.get_mut(index).and_then(|entry| {
            let m = *entry.meta.get_mut();
            *entry.meta.get_mut() = 0;
            (m & OCCUPIED != 0 && slot_entry_kind(m) == SLOT_KIND_WIDE).then(|| entry.wide_idx())
        });
        if let Some(wide_idx) = wide_to_free {
            self.free_wide(wide_idx);
        }
        self.live = self.live.saturating_sub(1);
    }

    fn remove_at(&mut self, probe: u64, index: usize) {
        self.vacate_at(probe, index);
        self.push_free_entry(index);
    }

    /// Stores `(address, slot) -> val`, replacing any existing entry in place (preserving its
    /// SIEVE count), or inserting a new entry with count 0 (evicting via SIEVE if full).
    /// If a wide value cannot be stored (`max_wide == 0`), any stale existing entry is removed.
    #[allow(clippy::too_many_arguments)]
    fn upsert(
        &mut self,
        probe: u64,
        address: [u8; 20],
        slot: [u8; 32],
        val: CachedSlotValue,
        max_entries: usize,
        max_wide: usize,
        rehash: &impl Fn(&SlotEntry) -> u64,
    ) {
        if let Some(i) = self.position(probe, &address, &slot) {
            let (old_kind, old_count, old_wide_idx) = {
                let Some(entry) = self.entries.get_mut(i) else {
                    return;
                };
                let m = *entry.meta.get_mut();
                (slot_entry_kind(m), m & COUNT_MASK, entry.wide_idx())
            };
            match encode_slot_inline(val.value) {
                Some((kind, payload)) => {
                    if old_kind == SLOT_KIND_WIDE {
                        self.free_wide(old_wide_idx);
                    }
                    if let Some(entry) = self.entries.get_mut(i) {
                        entry.wipe_gen = val.wipe_gen;
                        entry.payload = payload;
                        *entry.meta.get_mut() = slot_meta(kind, old_count);
                    }
                }
                None => {
                    if old_kind == SLOT_KIND_WIDE {
                        if let Some(w) = self.wide_values.get_mut(old_wide_idx as usize) {
                            w.0 = val.value;
                        }
                        if let Some(entry) = self.entries.get_mut(i) {
                            entry.wipe_gen = val.wipe_gen;
                        }
                        return;
                    }
                    if max_wide == 0 {
                        // Cannot hold a wide value in this tiny shard: drop the old entry so
                        // reads miss to the store instead of observing a stale value.
                        self.remove_at(probe, i);
                        return;
                    }
                    let wide_idx = match self.alloc_wide(val.value, max_wide) {
                        Some(idx) => idx,
                        None => {
                            let Some(evicted_idx) = self.evict_wide(rehash) else {
                                self.remove_at(probe, i);
                                return;
                            };
                            // Record the vacated slab position on the O(1) free list so later
                            // insertions reuse every hole without scanning the slab.
                            self.push_free_entry(evicted_idx);
                            let Some(idx) = self.alloc_wide(val.value, max_wide) else {
                                self.remove_at(probe, i);
                                return;
                            };
                            idx
                        }
                    };
                    if let Some(entry) = self.entries.get_mut(i) {
                        entry.wipe_gen = val.wipe_gen;
                        entry.payload = wide_idx_payload(wide_idx);
                        *entry.meta.get_mut() = slot_meta(SLOT_KIND_WIDE, old_count);
                    }
                }
            }
            return;
        }
        self.insert_new(probe, address, slot, val, max_entries, max_wide, rehash);
    }

    /// Allocates an empty slot slab with pre-reserved backing vectors and hash table so
    /// speculative warm-start can install it into an empty/tiny shard in O(1) without
    /// allocating or rehashing under the shard write lock.
    fn with_preallocated_capacity(
        target_entries: usize,
        target_wide: usize,
        max_entries: usize,
    ) -> Self {
        let table = table_buckets_for(max_entries).map_or_else(HashTable::new, |max_buckets| {
            let wanted_buckets = target_entries
                .checked_mul(2)
                .and_then(table_buckets_for)
                .map_or(max_buckets, |b| b.min(max_buckets));
            HashTable::with_capacity(max_live_for_buckets(wanted_buckets))
        });
        Self {
            entries: Vec::with_capacity(target_entries),
            entry_free_head: ENTRY_FREE_NONE,
            wide_values: Vec::with_capacity(target_wide),
            wide_free_head: WIDE_FREE_NONE,
            wide_live: 0,
            table,
            hand: 0,
            live: 0,
        }
    }

    /// Moves all live entries from `self` into a preallocated `fresh` slab with ZERO allocation
    /// under the shard write lock, preserving exact SIEVE counts, and returns the old backing
    /// buffers so the caller drops/frees them strictly outside the lock.
    ///
    /// Populates `fresh` while borrowing `self` immutably before swapping, so a panic in
    /// `rehash` leaves `self` completely intact and consistent.
    fn migrate_into_preallocated(
        &mut self,
        mut fresh: Self,
        needs_wide: bool,
        rehash: &impl Fn(&SlotEntry) -> u64,
    ) -> Option<MigratedSlotBuffers> {
        let wide_needed = self.wide_live.saturating_add(usize::from(needs_wide));
        if self.live >= fresh.entries.capacity()
            || self.live >= fresh.table.capacity()
            || wide_needed > fresh.wide_values.capacity()
        {
            return None;
        }
        for entry in &self.entries {
            let m = entry.meta.load(Ordering::Relaxed);
            if m & OCCUPIED == 0 {
                continue;
            }
            let pos = fresh.entries.len();
            let Ok(position) = u32::try_from(pos) else {
                break;
            };
            let probe = rehash(entry);
            let payload = if slot_entry_kind(m) == SLOT_KIND_WIDE {
                let Some(&wide_val) = self.wide_values.get(entry.wide_idx() as usize) else {
                    continue;
                };
                let Ok(new_idx) = u32::try_from(fresh.wide_values.len()) else {
                    break;
                };
                if new_idx == WIDE_FREE_NONE {
                    break;
                }
                fresh.wide_values.push(wide_val);
                fresh.wide_live = fresh.wide_live.saturating_add(1);
                wide_idx_payload(new_idx)
            } else {
                entry.payload
            };
            fresh.entries.push(SlotEntry {
                slot: entry.slot,
                address: entry.address,
                wipe_gen: entry.wipe_gen,
                payload,
                meta: AtomicU8::new(m),
            });
            let entries_ref = &fresh.entries;
            fresh.table.insert_unique(probe, position, |&i| {
                usize::try_from(i)
                    .ok()
                    .and_then(|i| entries_ref.get(i))
                    .map_or(0, rehash)
            });
            fresh.live = fresh.live.saturating_add(1);
        }
        let old_entries = std::mem::replace(&mut self.entries, fresh.entries);
        let old_wide = std::mem::replace(&mut self.wide_values, fresh.wide_values);
        let old_table = std::mem::replace(&mut self.table, fresh.table);
        self.entry_free_head = ENTRY_FREE_NONE;
        self.wide_free_head = WIDE_FREE_NONE;
        self.wide_live = fresh.wide_live;
        self.hand = 0;
        self.live = fresh.live;
        Some((old_entries, old_wide, old_table))
    }

    fn has_free_preallocated_wide_slot(&self, max_wide: usize) -> bool {
        self.wide_free_head != WIDE_FREE_NONE
            || (self.wide_values.len() < max_wide
                && self.wide_values.len() < self.wide_values.capacity())
    }

    fn has_free_preallocated_slot(
        &self,
        max_entries: usize,
        max_wide: usize,
        needs_wide: bool,
    ) -> bool {
        let has_entry_slot = self.entry_free_head != ENTRY_FREE_NONE
            || (self.entries.len() < max_entries && self.entries.len() < self.entries.capacity());
        has_entry_slot
            && self.table.len() < self.table.capacity()
            && (!needs_wide || self.has_free_preallocated_wide_slot(max_wide))
    }

    /// Non-evicting, non-allocating slot upsert for speculative warm-start: overwrites an
    /// existing entry in place (e.g. stale wipe generation), or inserts into pre-reserved
    /// capacity without evicting, reallocating, or rehashing under the shard write lock.
    #[allow(clippy::too_many_arguments)]
    fn upsert_no_evict(
        &mut self,
        probe: u64,
        address: [u8; 20],
        slot: [u8; 32],
        val: CachedSlotValue,
        max_entries: usize,
        max_wide: usize,
        rehash: &impl Fn(&SlotEntry) -> u64,
    ) -> Result<(), ()> {
        let encoded = encode_slot_inline(val.value);
        if let Some(i) = self.position(probe, &address, &slot) {
            let (old_kind, old_count, old_wide_idx) = {
                let Some(entry) = self.entries.get_mut(i) else {
                    return Err(());
                };
                let m = *entry.meta.get_mut();
                (slot_entry_kind(m), m & COUNT_MASK, entry.wide_idx())
            };
            match encoded {
                Some((kind, payload)) => {
                    if old_kind == SLOT_KIND_WIDE {
                        self.free_wide(old_wide_idx);
                    }
                    if let Some(entry) = self.entries.get_mut(i) {
                        entry.wipe_gen = val.wipe_gen;
                        entry.payload = payload;
                        *entry.meta.get_mut() = slot_meta(kind, old_count);
                    }
                    return Ok(());
                }
                None => {
                    if old_kind == SLOT_KIND_WIDE {
                        if let Some(w) = self.wide_values.get_mut(old_wide_idx as usize) {
                            w.0 = val.value;
                        }
                        if let Some(entry) = self.entries.get_mut(i) {
                            entry.wipe_gen = val.wipe_gen;
                        }
                        return Ok(());
                    }
                    let Some(wide_idx) = self.alloc_wide_no_grow(val.value, max_wide) else {
                        return Err(());
                    };
                    if let Some(entry) = self.entries.get_mut(i) {
                        entry.wipe_gen = val.wipe_gen;
                        entry.payload = wide_idx_payload(wide_idx);
                        *entry.meta.get_mut() = slot_meta(SLOT_KIND_WIDE, old_count);
                    }
                    return Ok(());
                }
            }
        }
        if !self.has_free_preallocated_slot(max_entries, max_wide, encoded.is_none()) {
            return Err(());
        }
        let entry = match encoded {
            Some((kind, payload)) => {
                SlotEntry::new_inline(address, slot, val.wipe_gen, kind, payload)
            }
            None => {
                let Some(wide_idx) = self.alloc_wide_no_grow(val.value, max_wide) else {
                    return Err(());
                };
                SlotEntry::new_wide(address, slot, val.wipe_gen, wide_idx)
            }
        };
        let position = if let Some(index) = self.pop_free_entry() {
            let Ok(position) = u32::try_from(index) else {
                if encoded.is_none() {
                    self.free_wide(entry.wide_idx());
                }
                self.push_free_entry(index);
                return Err(());
            };
            let Some(dst) = self.entries.get_mut(index) else {
                if encoded.is_none() {
                    self.free_wide(entry.wide_idx());
                }
                return Err(());
            };
            *dst = entry;
            position
        } else {
            let Ok(position) = u32::try_from(self.entries.len()) else {
                if encoded.is_none() {
                    self.free_wide(entry.wide_idx());
                }
                return Err(());
            };
            self.entries.push(entry);
            position
        };
        let entries = &self.entries;
        self.table.insert_unique(probe, position, |&i| {
            usize::try_from(i)
                .ok()
                .and_then(|i| entries.get(i))
                .map_or(0, rehash)
        });
        self.live = self.live.saturating_add(1);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_new(
        &mut self,
        probe: u64,
        address: [u8; 20],
        slot: [u8; 32],
        val: CachedSlotValue,
        max_entries: usize,
        max_wide: usize,
        rehash: &impl Fn(&SlotEntry) -> u64,
    ) {
        if max_entries == 0 {
            return;
        }
        let encoded = encode_slot_inline(val.value);
        if encoded.is_none() && max_wide == 0 {
            return;
        }
        // If the wide-value pool is at capacity with no free slot, evict a wide victim once to
        // reclaim both its slab position and its wide slot in a single sweep.
        if encoded.is_none()
            && self.wide_free_head == WIDE_FREE_NONE
            && self.wide_values.len() >= max_wide
        {
            let Some(index) = self.evict_wide(rehash) else {
                return;
            };
            let Ok(position) = u32::try_from(index) else {
                self.push_free_entry(index);
                return;
            };
            self.ensure_table_headroom(rehash);
            let Some(wide_idx) = self.alloc_wide(val.value, max_wide) else {
                self.push_free_entry(index);
                return;
            };
            let Some(dst) = self.entries.get_mut(index) else {
                self.free_wide(wide_idx);
                return;
            };
            *dst = SlotEntry::new_wide(address, slot, val.wipe_gen, wide_idx);
            let entries = &self.entries;
            self.table.insert_unique(probe, position, |&i| {
                usize::try_from(i)
                    .ok()
                    .and_then(|i| entries.get(i))
                    .map_or(0, rehash)
            });
            self.live = self.live.saturating_add(1);
            return;
        }

        if self.entries.len() < max_entries
            && (self.entries.len() == self.entries.capacity()
                || self.entries.len() >= max_live_for_buckets(self.table.num_buckets()))
        {
            self.grow(max_entries, rehash);
        }
        let position =
            if self.entries.len() < max_entries && self.entries.len() < self.entries.capacity() {
                let Ok(position) = u32::try_from(self.entries.len()) else {
                    return;
                };
                self.ensure_table_headroom(rehash);
                let entry = match encoded {
                    Some((kind, payload)) => {
                        SlotEntry::new_inline(address, slot, val.wipe_gen, kind, payload)
                    }
                    None => {
                        let Some(wide_idx) = self.alloc_wide(val.value, max_wide) else {
                            return;
                        };
                        SlotEntry::new_wide(address, slot, val.wipe_gen, wide_idx)
                    }
                };
                self.entries.push(entry);
                position
            } else {
                let Some(index) = self.evict(rehash) else {
                    return;
                };
                let Ok(position) = u32::try_from(index) else {
                    self.push_free_entry(index);
                    return;
                };
                self.ensure_table_headroom(rehash);
                let entry = match encoded {
                    Some((kind, payload)) => {
                        SlotEntry::new_inline(address, slot, val.wipe_gen, kind, payload)
                    }
                    None => {
                        let Some(wide_idx) = self.alloc_wide(val.value, max_wide) else {
                            self.push_free_entry(index);
                            return;
                        };
                        SlotEntry::new_wide(address, slot, val.wipe_gen, wide_idx)
                    }
                };
                let Some(dst) = self.entries.get_mut(index) else {
                    if encoded.is_none() {
                        self.free_wide(entry.wide_idx());
                    }
                    return;
                };
                *dst = entry;
                position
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

    #[inline]
    fn ensure_table_headroom(&mut self, rehash: &impl Fn(&SlotEntry) -> u64) {
        if !self.table.is_empty() && self.table.capacity() == self.table.len() {
            self.rebuild_table_in_place(rehash);
        }
    }

    #[cold]
    #[inline(never)]
    fn rebuild_table_in_place(&mut self, rehash: &impl Fn(&SlotEntry) -> u64) {
        struct ResetOnUnwind<'a> {
            slab: &'a mut SlotSlab,
            armed: bool,
        }
        impl Drop for ResetOnUnwind<'_> {
            fn drop(&mut self) {
                if self.armed {
                    *self.slab = SlotSlab::new();
                }
            }
        }
        let mut guard = ResetOnUnwind {
            slab: self,
            armed: true,
        };
        guard.slab.table.clear();
        Self::populate_table(&mut guard.slab.table, &guard.slab.entries, rehash);
        guard.armed = false;
    }

    fn populate_table(
        table: &mut HashTable<u32>,
        entries: &[SlotEntry],
        rehash: &impl Fn(&SlotEntry) -> u64,
    ) {
        for (index, entry) in entries.iter().enumerate() {
            if entry.meta.load(Ordering::Relaxed) & OCCUPIED == 0 {
                continue;
            }
            let Ok(position) = u32::try_from(index) else {
                continue;
            };
            let probe = rehash(entry);
            table.insert_unique(probe, position, |&i| {
                usize::try_from(i)
                    .ok()
                    .and_then(|i| entries.get(i))
                    .map_or(0, rehash)
            });
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, max_entries: usize, rehash: &impl Fn(&SlotEntry) -> u64) {
        let target = self
            .entries
            .capacity()
            .saturating_mul(2)
            .max(MIN_SLAB_ENTRIES)
            .min(max_entries);
        let Some(max_buckets) = table_buckets_for(max_entries) else {
            return;
        };
        let wanted_buckets = target
            .checked_mul(2)
            .and_then(table_buckets_for)
            .map_or(max_buckets, |buckets| buckets.min(max_buckets));
        if target > self.entries.capacity() {
            let additional = target.saturating_sub(self.entries.len());
            self.entries.reserve_exact(additional);
        }
        if self.table.num_buckets() < wanted_buckets {
            let mut next = HashTable::with_capacity(max_live_for_buckets(wanted_buckets));
            Self::populate_table(&mut next, &self.entries, rehash);
            self.table = next;
        }
    }

    /// Frees a slab position in O(1) from the vacant free list if any hole exists, or via
    /// SIEVE eviction otherwise (releasing any attached wide-value slot).
    fn evict(&mut self, rehash: &impl Fn(&SlotEntry) -> u64) -> Option<usize> {
        if let Some(index) = self.pop_free_entry() {
            return Some(index);
        }
        let len = self.entries.len();
        if len == 0 {
            return None;
        }
        let limit = len.saturating_mul(4).saturating_add(1);
        for _ in 0..limit {
            let index = self.hand % len;
            self.hand = (index.saturating_add(1)) % len;
            let meta_val = *self.entries.get_mut(index)?.meta.get_mut();
            if meta_val & OCCUPIED == 0 {
                return Some(index);
            }
            if meta_val & COUNT_MASK > 0 {
                *self.entries[index].meta.get_mut() = meta_val - 1;
                continue;
            }
            let probe = self.entries.get(index).map_or(0, rehash);
            self.vacate_at(probe, index);
            return Some(index);
        }
        None
    }

    /// Evicts a wide-value entry via SIEVE to reclaim a `wide_values` slot when the wide pool
    /// is full, leaving inline entries' SIEVE counts untouched. Returns the vacated slab
    /// position; callers that do not immediately overwrite it must call [`Self::push_free_entry`].
    fn evict_wide(&mut self, rehash: &impl Fn(&SlotEntry) -> u64) -> Option<usize> {
        let len = self.entries.len();
        if len == 0 || self.wide_live == 0 {
            return None;
        }
        let limit = len.saturating_mul(4).saturating_add(1);
        for _ in 0..limit {
            let index = self.hand % len;
            self.hand = (index.saturating_add(1)) % len;
            let meta_val = *self.entries.get_mut(index)?.meta.get_mut();
            if meta_val & OCCUPIED == 0 || slot_entry_kind(meta_val) != SLOT_KIND_WIDE {
                continue;
            }
            if meta_val & COUNT_MASK > 0 {
                *self.entries[index].meta.get_mut() = meta_val - 1;
                continue;
            }
            let probe = self.entries.get(index).map_or(0, rehash);
            self.vacate_at(probe, index);
            return Some(index);
        }
        None
    }

    /// Drops the entry under `(address, slot)`, if any, releasing its wide slot if wide.
    fn remove(&mut self, probe: u64, address: &[u8; 20], slot: &[u8; 32]) {
        let Some(index) = self.position(probe, address, slot) else {
            return;
        };
        self.remove_at(probe, index);
    }

    /// Calls `f` on every occupied entry with its decoded value.
    fn for_each(&self, mut f: impl FnMut([u8; 20], [u8; 32], u32, [u64; 4])) {
        for entry in &self.entries {
            let m = entry.meta.load(Ordering::Relaxed);
            if m & OCCUPIED == 0 {
                continue;
            }
            if let Some(value) =
                decode_slot_value(slot_entry_kind(m), entry.payload, &self.wide_values)
            {
                f(entry.address, entry.slot, entry.wipe_gen, value);
            }
        }
    }
}

/// A shard on its own cache line, so readers of neighbouring shards do not contend on the line
/// holding a lock word.
#[repr(align(64))]
struct Shard<S>(RwLock<S>);

impl<S> Shard<S> {
    fn new(inner: S) -> Self {
        Self(RwLock::new(inner))
    }

    /// The write guard, recovered from a poisoned lock: every slab change leaves the slab
    /// consistent before anything that could panic.
    fn write(&self) -> RwLockWriteGuard<'_, S> {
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
    slots: Vec<(Address, H256, Option<CachedSlotValue>)>,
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
                Option<CachedSlotValue>,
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
    slots: SeededHashMap<(Address, H256), Option<CachedSlotValue>>,
    /// Wipe generations at the parent state of accounts the blocks wiped.
    gens: SeededHashMap<Address, u32>,
}

/// A block's state changes paired with their immutable [`changes_bytes`] charge, computed once
/// before acquiring [`FlatStateCache::control`] so neither enqueueing nor draining/evicting
/// walks the change set under the mutex.
#[derive(Debug)]
struct SizedChanges {
    changes: Arc<InternalBlockStateChanges>,
    bytes: usize,
}

impl std::ops::Deref for SizedChanges {
    type Target = InternalBlockStateChanges;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.changes
    }
}

/// Immutable snapshot of active wipe generations captured under [`FlatStateCache::control`]
/// for a stable cache epoch. Shared across views via `Arc` so slot reads and fills never acquire
/// the global [`FlatStateCache::wipes`] `RwLock`.
struct WipeSnapshot {
    /// 512-bit (1 cache line) 2-probe Bloom filter over `Address` bytes. Active while
    /// `gens.len() <= Self::BLOOM_MAX_ENTRIES` so non-wiped accounts skip map probing.
    bloom: [u64; 8],
    bloom_enabled: bool,
    gens: SeededHashMap<Address, u32>,
}

impl WipeSnapshot {
    const BLOOM_MAX_ENTRIES: usize = 128;

    fn from_map(gens: SeededHashMap<Address, u32>) -> Self {
        let bloom_enabled = gens.len() <= Self::BLOOM_MAX_ENTRIES;
        let mut bloom = [0u64; 8];
        if bloom_enabled {
            for addr in gens.keys() {
                let (i1, b1, i2, b2) = Self::bloom_bits(addr);
                bloom[i1] |= b1;
                bloom[i2] |= b2;
            }
        }
        Self {
            bloom,
            bloom_enabled,
            gens,
        }
    }

    #[inline(always)]
    fn bloom_bits(addr: &Address) -> (usize, u64, usize, u64) {
        let lo = u64::from_ne_bytes([
            addr.0[12], addr.0[13], addr.0[14], addr.0[15], addr.0[16], addr.0[17], addr.0[18],
            addr.0[19],
        ]);
        let hi = u64::from_ne_bytes([
            addr.0[0], addr.0[1], addr.0[2], addr.0[3], addr.0[4], addr.0[5], addr.0[6], addr.0[7],
        ]) ^ u64::from(u32::from_ne_bytes([
            addr.0[8], addr.0[9], addr.0[10], addr.0[11],
        ]));
        let h1 = lo.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ hi;
        let h2 = hi.wrapping_mul(0xbf58_476d_1ce4_e5b9) ^ lo.rotate_right(29);
        let p1 = ((h1 >> 55) as usize) & 0x1ff;
        let p2 = ((h2 >> 55) as usize) & 0x1ff;
        (p1 >> 6, 1u64 << (p1 & 63), p2 >> 6, 1u64 << (p2 & 63))
    }

    #[inline(always)]
    fn gen_of(&self, address: &Address) -> u32 {
        if self.bloom_enabled {
            let (i1, b1, i2, b2) = Self::bloom_bits(address);
            if (self.bloom[i1] & b1) == 0 || (self.bloom[i2] & b2) == 0 {
                return 0;
            }
        }
        self.gens.get(address).copied().unwrap_or(0)
    }
}

/// Cache-line-isolated `AtomicU64` so hot seqlock reads do not false-share a cache line with
/// writer-mutated queue/control fields.
#[repr(align(64))]
struct AlignedAtomicU64(AtomicU64);

impl AlignedAtomicU64 {
    const fn new(value: u64) -> Self {
        Self(AtomicU64::new(value))
    }

    #[inline(always)]
    fn load(&self, ordering: Ordering) -> u64 {
        self.0.load(ordering)
    }

    #[inline(always)]
    fn fetch_add(&self, value: u64, ordering: Ordering) -> u64 {
        self.0.fetch_add(value, ordering)
    }
}

#[derive(Default)]
struct Control {
    tip: Option<Tip>,
    ring: VecDeque<UndoBlock>,
    ring_bytes: usize,
    /// Recent blocks' changes, applied or not, newest last.
    known: VecDeque<SizedChanges>,
    /// [`changes_bytes`] summed over `known`.
    known_bytes: usize,
    queue: VecDeque<SizedChanges>,
    /// [`changes_bytes`] summed over `queue`.
    queue_bytes: usize,
    /// Cached immutable snapshot of [`FlatStateCache::wipes`] for the current epoch; cleared
    /// before any mutation of `wipes` and refreshed when wipes are non-empty.
    wipes_snapshot: Option<Arc<WipeSnapshot>>,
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
    Vec<SlotSlab>,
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
    slots: Box<[Shard<SlotSlab>]>,
    accounts: Box<[Shard<Slab<AccountEntry>>]>,
    hasher: SeededState,
    budget: FlatStateCacheBudget,
    slot_max_entries: usize,
    slot_max_wide: usize,
    account_max_entries: usize,
    /// Whether attaching needs the store's flat key-value table to be complete.
    needs_complete_flat_key_values: bool,
    epoch: AlignedAtomicU64,
    /// Bumped each time the cache is emptied; see [`BlockStateChanges::generation`].
    generation: AtomicU64,
    /// Bumped on every full clear AND every slot-only reset (`reset_slots_locked`) so
    /// speculative warm-start detects discarded slot entries even when accounts remain intact.
    slot_generation: AtomicU64,
    /// Bumped whenever the cache adopts or changes its tip so warm-start wakes from
    /// `TipMismatch` even without a full cache clear.
    tip_seq: AtomicU64,
    /// Optional warm-start worker thread handle to unpark wait-free when `tip_seq` changes.
    tip_wake: std::sync::OnceLock<std::thread::Thread>,
    /// Whether a worker is scheduled to apply the queue. Kept out of `control`, so a worker
    /// that panics can clear it on its way out without taking the lock.
    worker_running: AtomicBool,
    /// Mirrors of `control.queue.len()` and `control.queue_bytes`, updated under `control`, so
    /// `enqueue_internal` can skip off-lock byte sizing when the queue is already full.
    queue_len: AtomicUsize,
    queue_bytes: AtomicUsize,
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
    /// A cache whose retained slab, metadata, and index capacity stays within `budget`
    /// (transient growth allocations may briefly overlap old and replacement buffers); each
    /// shard's entry, metadata, and index buffers allocate on demand. A zero budget disables
    /// it. With `needs_complete_flat_key_values`, blocks run without it while the store's flat
    /// key-value table is still being generated.
    pub fn new(budget: FlatStateCacheBudget, needs_complete_flat_key_values: bool) -> Self {
        let slot_shard = budget.slot_bytes / SHARD_COUNT;
        let account_shard = budget.account_bytes / SHARD_COUNT;
        let (slot_max_entries, slot_max_wide) = slot_shard_limits(slot_shard);
        Self {
            slots: (0..SHARD_COUNT)
                .map(|_| Shard::new(SlotSlab::new()))
                .collect(),
            accounts: (0..SHARD_COUNT).map(|_| Shard::new(Slab::new())).collect(),
            hasher: SeededState::default(),
            budget,
            slot_max_entries,
            slot_max_wide,
            account_max_entries: max_entries_for(account_shard, size_of::<AccountEntry>()),
            needs_complete_flat_key_values,
            epoch: AlignedAtomicU64::new(0),
            generation: AtomicU64::new(0),
            slot_generation: AtomicU64::new(0),
            tip_seq: AtomicU64::new(0),
            tip_wake: std::sync::OnceLock::new(),
            worker_running: AtomicBool::new(false),
            queue_len: AtomicUsize::new(0),
            queue_bytes: AtomicUsize::new(0),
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

    fn slot_shard(&self, hash: u64) -> Option<&Shard<SlotSlab>> {
        self.slots.get(shard_index(hash))
    }

    fn account_shard(&self, hash: u64) -> Option<&Shard<Slab<AccountEntry>>> {
        self.accounts.get(shard_index(hash))
    }

    #[inline(always)]
    fn epoch_is(&self, epoch: u64) -> bool {
        self.epoch.load(Ordering::Acquire) == epoch
    }

    /// Captures the immutable [`WipeSnapshot`] for the current stable epoch under `control`.
    /// Returns `None` only when `non_blocking` is true and `self.wipes` cannot be read without
    /// blocking.
    fn capture_wipes_snapshot(
        &self,
        control: &mut Control,
        non_blocking: bool,
    ) -> Option<Option<Arc<WipeSnapshot>>> {
        if !self.has_wipes.load(Ordering::Acquire) {
            control.wipes_snapshot = None;
            return Some(None);
        }
        if let Some(snap) = &control.wipes_snapshot {
            return Some(Some(Arc::clone(snap)));
        }
        let wipes = if non_blocking {
            match self.wipes.try_read() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return None,
            }
        } else {
            self.wipes.read().unwrap_or_else(PoisonError::into_inner)
        };
        if wipes.is_empty() {
            drop(wipes);
            self.has_wipes.store(false, Ordering::Release);
            control.wipes_snapshot = None;
            return Some(None);
        }
        let snap = Arc::new(WipeSnapshot::from_map(wipes.clone()));
        control.wipes_snapshot = Some(Arc::clone(&snap));
        Some(Some(snap))
    }

    /// Refreshes `control.wipes_snapshot` off the foreground attach path after a wipe mutation.
    fn refresh_wipes_snapshot(&self, control: &mut Control) {
        if !self.has_wipes.load(Ordering::Acquire) {
            control.wipes_snapshot = None;
            return;
        }
        let wipes = self.wipes.read().unwrap_or_else(PoisonError::into_inner);
        if wipes.is_empty() {
            drop(wipes);
            self.has_wipes.store(false, Ordering::Release);
            control.wipes_snapshot = None;
        } else {
            control.wipes_snapshot = Some(Arc::new(WipeSnapshot::from_map(wipes.clone())));
        }
    }

    /// Non-blocking account peek (`None` = contended/stale, `Some(None)` = absent,
    /// `Some(Some(acct))` = cached). Leaves SIEVE counters untouched.
    fn try_peek_account(&self, epoch: u64, address: Address) -> Option<Option<FlatAccount>> {
        if !self.epoch_is(epoch) {
            return None;
        }
        let hash = self.account_hash(&address.0);
        let shard = self.account_shard(hash)?;
        let slab = shard.0.try_read().ok()?;
        let found = slab.peek_with(probe_hash(hash), &address.0, |entry| FlatAccount {
            state: entry.state,
            hashed_address: H256(entry.hashed_address),
        });
        drop(slab);
        self.epoch_is(epoch).then_some(found)
    }

    /// Non-blocking slot peek (`None` = contended/stale, `Some(None)` = absent,
    /// `Some(Some(val))` = cached). Leaves SIEVE counters untouched.
    fn try_peek_slot(
        &self,
        epoch: u64,
        address: Address,
        key: H256,
        wipes: Option<&WipeSnapshot>,
    ) -> Option<Option<U256>> {
        if !self.epoch_is(epoch) {
            return None;
        }
        let hash = self.slot_hash(&address.0, &key.0);
        let shard = self.slot_shard(hash)?;
        let slab = shard.0.try_read().ok()?;
        let found = slab.peek_value(probe_hash(hash), &address.0, &key.0);
        drop(slab);
        if !self.epoch_is(epoch) {
            return None;
        }
        let Some(cached) = found else {
            return Some(None);
        };
        let wipe_gen = match wipes {
            None => 0,
            Some(snap) => snap.gen_of(&address),
        };
        Some((cached.wipe_gen == wipe_gen).then_some(U256(cached.value)))
    }

    #[inline]
    fn read_account(&self, epoch: u64, address: Address) -> Option<FlatAccount> {
        if !self.epoch_is(epoch) {
            return None;
        }
        pause_after_epoch_check();
        let hash = self.account_hash(&address.0);
        let found = self.account_shard(hash)?.0.read().ok()?.get_with(
            probe_hash(hash),
            &address.0,
            |entry| FlatAccount {
                state: entry.state,
                hashed_address: H256(entry.hashed_address),
            },
        )?;
        self.epoch_is(epoch).then_some(found)
    }

    #[inline]
    fn read_slot(
        &self,
        epoch: u64,
        address: Address,
        key: H256,
        wipes: Option<&WipeSnapshot>,
        gen_override: Option<u32>,
    ) -> Option<U256> {
        if !self.epoch_is(epoch) {
            return None;
        }
        pause_after_epoch_check();
        let hash = self.slot_hash(&address.0, &key.0);
        let cached = self.slot_shard(hash)?.0.read().ok()?.get_value(
            probe_hash(hash),
            &address.0,
            &key.0,
        )?;
        if !self.epoch_is(epoch) {
            return None;
        }
        let wipe_gen = match gen_override {
            Some(wipe_gen) => wipe_gen,
            None => match wipes {
                None => 0,
                Some(snap) => snap.gen_of(&address),
            },
        };
        (cached.wipe_gen == wipe_gen).then_some(U256(cached.value))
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
        let _ = slab.insert_if_absent(
            probe_hash(hash),
            entry,
            self.account_max_entries,
            &|entry: &AccountEntry| probe_hash(self.account_hash(&entry.address)),
        );
        Some(hashed_address)
    }

    fn try_fill_account_outcome(
        &self,
        epoch: u64,
        address: Address,
        state: AccountState,
        should_cancel: &dyn Fn() -> bool,
    ) -> WarmFillOutcome {
        if should_cancel() {
            return WarmFillOutcome::Cancelled;
        }
        if self.account_max_entries == 0 || !self.epoch_is(epoch) {
            return WarmFillOutcome::Stale;
        }
        pause_after_epoch_check();
        let hashed_address = keccak(address);
        let entry = AccountEntry::with_hash(address, hashed_address, state);
        let hash = self.account_hash(&address.0);
        let Some(shard) = self.account_shard(hash) else {
            return WarmFillOutcome::Stale;
        };
        if should_cancel() {
            return WarmFillOutcome::Cancelled;
        }
        // If this shard has no free preallocated capacity yet (cold restart OR tiny capacity
        // initialized by head-state regeneration) and is still below `SPECULATIVE_PREALLOC_CAP`,
        // preallocate a larger slab strictly OUTSIDE the shard write lock so insertion never
        // allocates or frees while holding a foreground shard lock.
        const SPECULATIVE_PREALLOC_CAP: usize = 2_048;
        let prealloc_limit = self.account_max_entries.clamp(1, SPECULATIVE_PREALLOC_CAP);
        let mut prealloc_slab = match shard.0.try_read() {
            Ok(slab)
                if !slab.has_free_preallocated_slot(self.account_max_entries)
                    && slab.live < prealloc_limit =>
            {
                drop(slab);
                Some(Slab::with_preallocated_capacity(prealloc_limit))
            }
            Ok(_) => None,
            Err(_) => return WarmFillOutcome::Contended,
        };
        if should_cancel() {
            return WarmFillOutcome::Cancelled;
        }
        let mut deferred_drop = None;
        let outcome = {
            let Ok(mut slab) = shard.0.try_write() else {
                return WarmFillOutcome::Contended;
            };
            if should_cancel() {
                return WarmFillOutcome::Cancelled;
            }
            if !self.epoch_is(epoch) {
                return WarmFillOutcome::Stale;
            }
            let rehash = |entry: &AccountEntry| probe_hash(self.account_hash(&entry.address));
            if !slab.has_free_preallocated_slot(self.account_max_entries)
                && slab.live < prealloc_limit
                && let Some(fresh) = prealloc_slab.take()
            {
                deferred_drop = slab.migrate_into_preallocated(fresh, &rehash);
            }
            match slab.insert_if_absent_no_evict(
                probe_hash(hash),
                entry,
                self.account_max_entries,
                &rehash,
            ) {
                Ok(true) => WarmFillOutcome::Inserted,
                Ok(false) => WarmFillOutcome::AlreadyPresent,
                Err(()) => WarmFillOutcome::ShardFull,
            }
        };
        drop(deferred_drop);
        drop(prealloc_slab);
        outcome
    }

    fn fill_slot(
        &self,
        epoch: u64,
        address: Address,
        key: H256,
        value: U256,
        wipes: Option<&WipeSnapshot>,
    ) {
        if self.slot_max_entries == 0 || !self.epoch_is(epoch) {
            return;
        }
        pause_after_epoch_check();
        let wipe_gen = match wipes {
            None => 0,
            Some(snap) => snap.gen_of(&address),
        };
        let val = CachedSlotValue {
            wipe_gen,
            value: value.0,
        };
        let hash = self.slot_hash(&address.0, &key.0);
        let Some(shard) = self.slot_shard(hash) else {
            return;
        };
        let Ok(mut slab) = shard.0.try_write() else {
            return;
        };
        if !self.epoch_is(epoch) {
            return;
        }
        let probe = probe_hash(hash);
        let rehash = |entry: &SlotEntry| probe_hash(self.slot_hash(&entry.address, &entry.slot));
        match slab.peek_wipe_gen(probe, &address.0, &key.0) {
            Some(held_gen) if held_gen == wipe_gen => {}
            Some(_) => slab.upsert(
                probe,
                address.0,
                key.0,
                val,
                self.slot_max_entries,
                self.slot_max_wide,
                &rehash,
            ),
            None => slab.insert_new(
                probe,
                address.0,
                key.0,
                val,
                self.slot_max_entries,
                self.slot_max_wide,
                &rehash,
            ),
        }
    }

    fn try_fill_slot_outcome(
        &self,
        epoch: u64,
        address: Address,
        key: H256,
        value: U256,
        wipes: Option<&WipeSnapshot>,
        should_cancel: &dyn Fn() -> bool,
    ) -> WarmFillOutcome {
        if should_cancel() {
            return WarmFillOutcome::Cancelled;
        }
        if self.slot_max_entries == 0 || !self.epoch_is(epoch) {
            return WarmFillOutcome::Stale;
        }
        pause_after_epoch_check();
        let wipe_gen = match wipes {
            None => 0,
            Some(snap) => snap.gen_of(&address),
        };
        let val = CachedSlotValue {
            wipe_gen,
            value: value.0,
        };
        let needs_wide = encode_slot_inline(val.value).is_none();
        let hash = self.slot_hash(&address.0, &key.0);
        let Some(shard) = self.slot_shard(hash) else {
            return WarmFillOutcome::Stale;
        };
        if should_cancel() {
            return WarmFillOutcome::Cancelled;
        }
        // If this shard has no free preallocated capacity yet (cold restart OR tiny capacity
        // initialized by head-state regeneration) and is still below `SPECULATIVE_PREALLOC_CAP`,
        // preallocate a larger slab strictly OUTSIDE the shard write lock so insertion never
        // allocates or frees while holding a foreground shard lock.
        const SPECULATIVE_PREALLOC_CAP: usize = 2_048;
        let prealloc_limit = self.slot_max_entries.clamp(1, SPECULATIVE_PREALLOC_CAP);
        let wide_prealloc_limit = self.slot_max_wide.min(SPECULATIVE_PREALLOC_CAP);
        let mut prealloc_slab = match shard.0.try_read() {
            Ok(slab)
                if !slab.has_free_preallocated_slot(
                    self.slot_max_entries,
                    self.slot_max_wide,
                    needs_wide,
                ) && slab.live < prealloc_limit
                    && (!needs_wide || slab.wide_live < wide_prealloc_limit) =>
            {
                drop(slab);
                Some(SlotSlab::with_preallocated_capacity(
                    prealloc_limit,
                    wide_prealloc_limit,
                    self.slot_max_entries,
                ))
            }
            Ok(_) => None,
            Err(_) => return WarmFillOutcome::Contended,
        };
        if should_cancel() {
            return WarmFillOutcome::Cancelled;
        }
        let mut deferred_drop = None;
        let outcome = {
            let Ok(mut slab) = shard.0.try_write() else {
                return WarmFillOutcome::Contended;
            };
            if should_cancel() {
                return WarmFillOutcome::Cancelled;
            }
            if !self.epoch_is(epoch) {
                return WarmFillOutcome::Stale;
            }
            let probe = probe_hash(hash);
            let rehash =
                |entry: &SlotEntry| probe_hash(self.slot_hash(&entry.address, &entry.slot));
            if let Some(held_gen) = slab.peek_wipe_gen(probe, &address.0, &key.0)
                && held_gen == wipe_gen
            {
                return WarmFillOutcome::AlreadyPresent;
            }
            if !slab.has_free_preallocated_slot(
                self.slot_max_entries,
                self.slot_max_wide,
                needs_wide,
            ) && slab.live < prealloc_limit
                && (!needs_wide || slab.wide_live < wide_prealloc_limit)
                && let Some(fresh) = prealloc_slab.take()
            {
                deferred_drop = slab.migrate_into_preallocated(fresh, needs_wide, &rehash);
            }
            match slab.upsert_no_evict(
                probe,
                address.0,
                key.0,
                val,
                self.slot_max_entries,
                self.slot_max_wide,
                &rehash,
            ) {
                Ok(()) => WarmFillOutcome::Inserted,
                Err(()) => WarmFillOutcome::ShardFull,
            }
        };
        drop(deferred_drop);
        drop(prealloc_slab);
        outcome
    }

    fn view(
        self: &Arc<Self>,
        control: &mut Control,
        fills: bool,
        overlay: Option<ForkOverlay>,
        state_root: Option<H256>,
    ) -> Arc<FlatStateView> {
        let wipes = self.capture_wipes_snapshot(control, false).flatten();
        Arc::new(FlatStateView {
            cache: Arc::clone(self),
            epoch: self.epoch.load(Ordering::Acquire),
            fills: AtomicBool::new(fills),
            wipes,
            overlay,
            state_root,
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
        self.attach_with_generation_inner(parent_hash, None, fork, fills, parent_is_canonical)
    }

    /// Like [`Self::attach_with_generation`], certifying `parent_state_root` on the returned
    /// [`FlatStateView`] (matching `parent_hash`'s header) so downstream merkleization can
    /// verify provenance against the pinned backing DB.
    pub fn attach_with_generation_and_root(
        self: &Arc<Self>,
        parent_hash: H256,
        parent_state_root: H256,
        fork: Fork,
        fills: bool,
        parent_is_canonical: impl FnOnce() -> bool,
    ) -> (Option<Arc<FlatStateView>>, u64) {
        self.attach_with_generation_inner(
            parent_hash,
            Some(parent_state_root),
            fork,
            fills,
            parent_is_canonical,
        )
    }

    fn attach_with_generation_inner(
        self: &Arc<Self>,
        parent_hash: H256,
        parent_state_root: Option<H256>,
        fork: Fork,
        fills: bool,
        parent_is_canonical: impl FnOnce() -> bool,
    ) -> (Option<Arc<FlatStateView>>, u64) {
        if !self.is_enabled() {
            return (None, self.generation());
        }
        let mut control = self.control();
        let view = self.attach_locked(
            &mut control,
            parent_hash,
            parent_state_root,
            fork,
            fills,
            parent_is_canonical,
        );
        (view, self.generation())
    }

    fn attach_locked(
        self: &Arc<Self>,
        control: &mut Control,
        parent_hash: H256,
        parent_state_root: Option<H256>,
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
            Some(tip) if tip == parent => {
                return Some(self.view(control, fills, None, parent_state_root));
            }
            Some(tip) if tip.hash == parent_hash => {
                self.clear_locked(control);
                self.adopt(control, parent);
                return Some(self.view(control, fills, None, parent_state_root));
            }
            None => {
                self.adopt(control, parent);
                return Some(self.view(control, fills, None, parent_state_root));
            }
            Some(_) => {}
        }
        if let Some(overlay) = self.overlay_for(control, parent_hash) {
            return Some(self.view(control, false, Some(overlay), parent_state_root));
        }
        if let Some((depth, branch)) = self.branch_to(control, parent_hash) {
            for _ in 0..depth {
                self.unwind_one(control);
            }
            for changes in branch.iter().rev() {
                self.apply_block(control, changes);
            }
            if control.tip == Some(parent) {
                return Some(self.view(control, fills, None, parent_state_root));
            }
        }
        if parent_is_canonical() {
            self.clear_locked(control);
            self.adopt(control, parent);
            return Some(self.view(control, fills, None, parent_state_root));
        }
        None
    }

    /// A reading and filling view if the cache is at `parent_hash` under `fork`, after applying
    /// the queued blocks; never moves the cache otherwise.
    pub fn view_at(self: &Arc<Self>, parent_hash: H256, fork: Fork) -> Option<Arc<FlatStateView>> {
        self.view_at_inner(parent_hash, None, fork)
    }

    /// Like [`Self::view_at`], certifying `parent_state_root` on the returned [`FlatStateView`].
    pub fn view_at_with_root(
        self: &Arc<Self>,
        parent_hash: H256,
        parent_state_root: H256,
        fork: Fork,
    ) -> Option<Arc<FlatStateView>> {
        self.view_at_inner(parent_hash, Some(parent_state_root), fork)
    }

    fn view_at_inner(
        self: &Arc<Self>,
        parent_hash: H256,
        parent_state_root: Option<H256>,
        fork: Fork,
    ) -> Option<Arc<FlatStateView>> {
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
        .then(|| self.view(&mut control, true, None, parent_state_root))
    }

    /// Non-blocking view attachment for speculative background warm-start.
    ///
    /// Uses `try_lock` on the control mutex and declines immediately if the lock is held OR
    /// if any block state changes are still queued (never draining `control.queue` on a
    /// background thread so foreground `engine_newPayload` writers never wait behind it).
    pub fn try_view_at(self: &Arc<Self>, parent_hash: H256, fork: Fork) -> TryViewOutcome {
        if !self.is_enabled() {
            return TryViewOutcome::Disabled;
        }
        let Ok(mut control) = self.control.try_lock() else {
            return TryViewOutcome::ContendedOrQueued;
        };
        if !control.queue.is_empty() {
            return TryViewOutcome::ContendedOrQueued;
        }
        let expected = Tip {
            hash: parent_hash,
            fork,
        };
        if control.tip != Some(expected) {
            return TryViewOutcome::TipMismatch;
        }
        let Some(wipes) = self.capture_wipes_snapshot(&mut control, true) else {
            return TryViewOutcome::ContendedOrQueued;
        };
        let view = Arc::new(FlatStateView {
            cache: Arc::clone(self),
            epoch: self.epoch.load(Ordering::Acquire),
            fills: AtomicBool::new(true),
            wipes,
            overlay: None,
            state_root: None,
        });
        TryViewOutcome::Attached {
            view,
            generation: self.generation(),
            slot_generation: self.slot_generation(),
        }
    }

    /// How many times cached slots have been dropped (full clears plus slot-only resets).
    pub fn slot_generation(&self) -> u64 {
        self.slot_generation.load(Ordering::Acquire)
    }

    /// Monotonic counter bumped whenever the cache adopts or advances a tip.
    pub fn tip_seq(&self) -> u64 {
        self.tip_seq.load(Ordering::Acquire)
    }

    /// Registers a single background worker thread to unpark wait-free on tip changes.
    pub(crate) fn set_tip_wake(&self, thread: std::thread::Thread) {
        let _ = self.tip_wake.set(thread);
    }

    #[inline]
    fn bump_tip_seq(&self) {
        self.tip_seq.fetch_add(1, Ordering::AcqRel);
        if let Some(thread) = self.tip_wake.get() {
            thread.unpark();
        }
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
        // Fast unlocked checks before walking the change set. Generation only advances
        // monotonically, and `outer_bytes > MAX_QUEUED_BYTES` can never fit in any queue.
        if changes.generation != self.generation.load(Ordering::Acquire) {
            debug!("Dropping a block's changes taken before the flat state cache was emptied");
            return;
        }
        let outer_bytes = changes_outer_lower_bound(&changes);
        if outer_bytes > MAX_QUEUED_BYTES {
            debug!("Flat state cache queue full, dropping a block's changes");
            return;
        }
        // If the unlocked queue counters suggest the queue is already full, confirm against live
        // state under `self.control()` (which also waits for any active drain and recovers
        // poison) using only O(1) checks before doing an O(changes) sizing walk.
        let remaining_hint =
            MAX_QUEUED_BYTES.saturating_sub(self.queue_bytes.load(Ordering::Acquire));
        if self.queue_len.load(Ordering::Acquire) >= MAX_QUEUED || outer_bytes > remaining_hint {
            let pre_rejected = {
                let control = self.control();
                if changes.generation != self.generation.load(Ordering::Acquire) {
                    Some("Dropping a block's changes taken before the flat state cache was emptied")
                } else if control.queue.len() >= MAX_QUEUED
                    || control.queue_bytes.saturating_add(outer_bytes) > MAX_QUEUED_BYTES
                {
                    Some("Flat state cache queue full, dropping a block's changes")
                } else {
                    None
                }
            };
            if let Some(msg) = pre_rejected {
                drop(changes);
                debug!("{msg}");
                return;
            }
        }
        // Compute the immutable byte charge before acquiring `self.control()` so the mutex is
        // never held across O(changes) sizing walks. Only reject blocks that exceed the full cap
        // on their own here; `push_queued_sized` checks the live remaining budget under the lock
        // so a worker draining during sizing never causes a false drop.
        let bytes = changes_bytes(&changes);
        if bytes > MAX_QUEUED_BYTES {
            debug!("Flat state cache queue full, dropping a block's changes");
            return;
        }
        let mut pending = Some(changes);
        let rejected_msg = {
            let mut control = self.control();
            self.push_queued_sized(&mut control, &mut pending, bytes)
        };
        if let Some(msg) = rejected_msg {
            drop(pending);
            debug!("{msg}");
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

    /// Queues pre-measured `pending` unless it was taken before the cache was last emptied, or
    /// the queue is full by count or by bytes. Takes from `pending` and boxes into `Arc` only
    /// once admission succeeds, returning `Some(reason)` on rejection while leaving `pending`
    /// intact so callers drop and log off-lock.
    fn push_queued_sized(
        &self,
        control: &mut Control,
        pending: &mut Option<InternalBlockStateChanges>,
        bytes: usize,
    ) -> Option<&'static str> {
        let generation = pending.as_ref()?.generation;
        if generation != self.generation.load(Ordering::Acquire) {
            return Some(
                "Dropping a block's changes taken before the flat state cache was emptied",
            );
        }
        if control.queue.len() >= MAX_QUEUED
            || control.queue_bytes.saturating_add(bytes) > MAX_QUEUED_BYTES
        {
            return Some("Flat state cache queue full, dropping a block's changes");
        }
        let changes = pending.take()?;
        control.queue_bytes = control.queue_bytes.saturating_add(bytes);
        control.queue.push_back(SizedChanges {
            changes: Arc::new(changes),
            bytes,
        });
        self.queue_len.store(control.queue.len(), Ordering::Release);
        self.queue_bytes
            .store(control.queue_bytes, Ordering::Release);
        None
    }

    /// Queues `changes` unless they were taken before the cache was last emptied, or the queue
    /// is full by count or by bytes. Returns whether they were queued.
    #[cfg(test)]
    fn push_queued(
        &self,
        control: &mut Control,
        changes: impl Into<InternalBlockStateChanges>,
    ) -> bool {
        let changes = changes.into();
        let bytes = changes_bytes(&changes);
        let mut pending = Some(changes);
        self.push_queued_sized(control, &mut pending, bytes)
            .is_none()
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
        while let Some(entry) = control.queue.pop_front() {
            control.queue_bytes = control.queue_bytes.saturating_sub(entry.bytes);
            self.queue_len.store(control.queue.len(), Ordering::Release);
            self.queue_bytes
                .store(control.queue_bytes, Ordering::Release);
            match control.tip {
                Some(tip) if tip.hash == entry.changes.parent_hash => {
                    self.apply_block(control, &entry.changes);
                }
                None => {
                    let parent = Tip {
                        hash: entry.changes.parent_hash,
                        fork: entry.changes.fork,
                    };
                    self.adopt(control, parent);
                    self.apply_block(control, &entry.changes);
                }
                Some(_) => {}
            }
            Self::remember_sized(control, entry);
        }
    }

    /// Keeps a block's changes for a later move to its branch, dropping the oldest past
    /// [`KNOWN_BLOCKS`] blocks or [`KNOWN_MAX_BYTES`].
    fn remember_sized(control: &mut Control, entry: SizedChanges) {
        control.known_bytes = control.known_bytes.saturating_add(entry.bytes);
        control.known.push_back(entry);
        while control.known.len() > KNOWN_BLOCKS || control.known_bytes > KNOWN_MAX_BYTES {
            let Some(oldest) = control.known.pop_front() else {
                break;
            };
            control.known_bytes = control.known_bytes.saturating_sub(oldest.bytes);
        }
    }

    #[cfg(test)]
    fn remember(control: &mut Control, changes: Arc<InternalBlockStateChanges>) {
        let bytes = changes_bytes(&changes);
        Self::remember_sized(control, SizedChanges { changes, bytes });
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
        self.bump_tip_seq();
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
        control.wipes_snapshot = None;
        let freed = self.empty_entries();
        control.tip = None;
        control.ring.clear();
        control.ring_bytes = 0;
        control.known.clear();
        control.known_bytes = 0;
        let freed_queue = std::mem::take(&mut control.queue);
        control.queue_bytes = 0;
        self.queue_len.store(0, Ordering::Release);
        self.queue_bytes.store(0, Ordering::Release);
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.slot_generation.fetch_add(1, Ordering::AcqRel);
        self.bump_tip_seq();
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

    fn empty_slot_shards(&self) -> Vec<SlotSlab> {
        let mut freed = Vec::with_capacity(SHARD_COUNT);
        for shard in self.slots.iter() {
            freed.push(std::mem::replace(&mut *shard.write(), SlotSlab::new()));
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

    #[cfg(test)]
    pub(crate) fn force_reset_slots_for_test(&self) {
        let mut ctrl = self.control();
        self.reset_slots_locked(&mut ctrl);
    }

    /// Drops every cached slot, the wipe generations and the undo ring, keeping the tip and
    /// the cached accounts. Every account is back at generation 0 afterwards, so no unwind or
    /// overlay may reach a state from before: one could restore generation 0 for an account and
    /// expose, at that older state, slots cached for it after the reset.
    fn reset_slots_locked(&self, control: &mut Control) {
        let odd = self.odd_epoch();
        control.wipes_snapshot = None;
        let freed_slots = self.empty_slot_shards();
        let freed_wipes = self.take_wipes();
        control.ring.clear();
        control.ring_bytes = 0;
        self.slot_generation.fetch_add(1, Ordering::AcqRel);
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
            .peek_with(probe_hash(hash), &address.0, |entry| entry.state)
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
            control.wipes_snapshot = None;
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
        self.bump_tip_seq();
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
        } else if !normalized.wipes.is_empty() {
            if self.wipes.read().map_or(0, |wipes| wipes.len()) > WIPE_GENS_MAX_ENTRIES {
                self.reset_slots_locked(control);
            } else {
                self.refresh_wipes_snapshot(control);
            }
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
                undo.accounts.push((address, slab.peek(probe, &address.0)));
                match entry {
                    Some(entry) => slab.upsert(probe, entry, self.account_max_entries, &rehash),
                    None => slab.remove(probe, &address.0),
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
                    .push((address, key, slab.peek_value(probe, &address.0, &key.0)));
                let val = CachedSlotValue {
                    wipe_gen: gens.get(&address).copied().unwrap_or(0),
                    value: value.0,
                };
                slab.upsert(
                    probe,
                    address.0,
                    key.0,
                    val,
                    self.slot_max_entries,
                    self.slot_max_wide,
                    &rehash,
                );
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
        let restored_wipes = !undo.gens.is_empty();
        if restored_wipes {
            control.wipes_snapshot = None;
            let mut wipes = self.wipes.write().unwrap_or_else(PoisonError::into_inner);
            for (address, prior) in undo.gens.iter().rev() {
                match prior {
                    Some(wipe_gen) => wipes.insert(*address, *wipe_gen),
                    None => wipes.remove(address),
                };
            }
            self.has_wipes.store(!wipes.is_empty(), Ordering::Release);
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
                None => slab.remove(probe_hash(hash), &address.0),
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
                Some(val) => {
                    slab.upsert(
                        probe_hash(hash),
                        address.0,
                        key.0,
                        *val,
                        self.slot_max_entries,
                        self.slot_max_wide,
                        &slot_rehash,
                    );
                }
                None => slab.remove(probe_hash(hash), &address.0, &key.0),
            }
        }
        control.tip = Some(undo.parent);
        self.bump_tip_seq();
        odd.finish();
        if restored_wipes {
            self.refresh_wipes_snapshot(control);
        }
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
            let entry = control
                .known
                .iter()
                .rev()
                .find(|changes| changes.block_hash == cursor)?;
            cursor = entry.parent_hash;
            branch.push(Arc::clone(&entry.changes));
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
                slab.for_each(|addr, slot, wipe_gen, value| {
                    let address = Address::from(addr);
                    if wipes.get(&address).copied().unwrap_or(0) == wipe_gen {
                        g(address, H256(slot), U256(value));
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

    /// Initializes the cache tip to `(head_hash, fork)` only if the cache is enabled and
    /// currently has no tip (e.g. a restart where zero uncommitted blocks needed replay).
    /// Never moves an existing tip.
    pub fn init_tip_if_empty(&self, head_hash: H256, fork: Fork) -> bool {
        if !self.is_enabled() {
            return false;
        }
        let mut control = self.control();
        self.drain_queue(&mut control);
        if control.tip.is_some() {
            return false;
        }
        self.adopt(
            &mut control,
            Tip {
                hash: head_hash,
                fork,
            },
        );
        true
    }

    /// Maximum number of `(accounts, slots)` the cache can hold across all shards.
    pub fn capacity_entries(&self) -> (usize, usize) {
        (
            self.account_max_entries.saturating_mul(SHARD_COUNT),
            self.slot_max_entries.saturating_mul(SHARD_COUNT),
        )
    }

    /// Samples a bounded set of hot keys (strictly keys only, zero state values) for
    /// restart warm-start persistence.
    ///
    /// Never acquires `self.control`, and uses non-blocking `try_read()` on every shard so
    /// checkpointing can never contend with `engine_newPayload` or block application.
    pub fn sample_hot_keys(&self, max_accounts: usize, max_slots: usize) -> SampledHotKeys {
        self.sample_hot_keys_bounded(max_accounts, max_slots, 0, &|| false)
            .keys
    }

    /// Bounded, rotating, foreground-abortable hot-key sampler.
    ///
    /// - Rotates both shard visit order and intra-slab start index by `shard_offset` across
    ///   checkpoints so tie-breaking never biases early shards.
    /// - Bounds entries inspected and time spent under each shard's `try_read()` guard,
    ///   reusing pre-allocated scratch buffers so no heap growth happens while holding a lock.
    /// - Drops each shard lock immediately before merging candidates.
    /// - Reserves account budget for hot-slot owners so standalone hot accounts cannot crowd
    ///   out hot storage slots.
    /// - Reports coverage and foreground aborts so callers preserve an existing healthy
    ///   checkpoint when a sample is materially incomplete.
    pub fn sample_hot_keys_bounded(
        &self,
        max_accounts: usize,
        max_slots: usize,
        shard_offset: usize,
        should_abort: &dyn Fn() -> bool,
    ) -> SampledHotKeysOutcome {
        self.sample_hot_keys_bounded_with_wipe_hint(
            max_accounts,
            max_slots,
            shard_offset,
            1_024,
            should_abort,
        )
    }

    /// Like [`Self::sample_hot_keys_bounded`], with a caller-supplied preallocation hint for
    /// the off-lock wipe-map copy buffer so ZERO heap allocation ever happens under
    /// `self.wipes.try_read()`.
    pub fn sample_hot_keys_bounded_with_wipe_hint(
        &self,
        max_accounts: usize,
        max_slots: usize,
        shard_offset: usize,
        wipe_capacity_hint: usize,
        should_abort: &dyn Fn() -> bool,
    ) -> SampledHotKeysOutcome {
        const MAX_INSPECT_PER_SHARD: usize = 2048;
        const MAX_SHARD_LOCK_TIME: std::time::Duration = std::time::Duration::from_micros(250);

        if !self.is_enabled() || (max_accounts == 0 && max_slots == 0) {
            return SampledHotKeysOutcome {
                total_shards: SHARD_COUNT,
                wipe_map_sampled: true,
                ..SampledHotKeysOutcome::default()
            };
        }

        let mut outcome = SampledHotKeysOutcome {
            total_shards: SHARD_COUNT,
            wipe_map_sampled: true,
            ..SampledHotKeysOutcome::default()
        };

        let mut acct_tiers: [Vec<Address>; 4] = Default::default();
        if max_accounts > 0 {
            let per_shard = max_accounts.div_ceil(SHARD_COUNT).max(1);
            // Allow denser shards to contribute up to 4x their nominal share so sparse shards
            // do not leave global checkpoint capacity unused.
            let per_shard_collect = per_shard.saturating_mul(4).min(max_accounts);
            let mut local: [Vec<Address>; 4] =
                std::array::from_fn(|_| Vec::with_capacity(per_shard_collect));
            for step in 0..SHARD_COUNT {
                if should_abort() {
                    outcome.aborted = true;
                    return outcome;
                }
                let shard_idx = (shard_offset.wrapping_add(step)) % SHARD_COUNT;
                for tier in &mut local {
                    tier.clear();
                }
                let (sampled, truncated) = {
                    let Ok(slab) = self.accounts[shard_idx].0.try_read() else {
                        continue;
                    };
                    let len = slab.entries.len();
                    let mut was_truncated = false;
                    if len > 0 {
                        let start = shard_offset.wrapping_mul(257) % len;
                        let limit = len.min(MAX_INSPECT_PER_SHARD);
                        let lock_start = std::time::Instant::now();
                        for i in 0..limit {
                            if (i & 127) == 127 {
                                if should_abort() {
                                    outcome.aborted = true;
                                    break;
                                }
                                if lock_start.elapsed() >= MAX_SHARD_LOCK_TIME {
                                    was_truncated = true;
                                    break;
                                }
                            }
                            let pos = (start + i) % len;
                            let m = slab.meta[pos].load(Ordering::Relaxed);
                            if m & OCCUPIED == 0 {
                                continue;
                            }
                            let entry = &slab.entries[pos];
                            let tier = usize::from(m & COUNT_MASK);
                            if entry.flags & ACCOUNT_ABSENT != 0 && tier < 2 {
                                continue;
                            }
                            if local[tier].len() < per_shard_collect {
                                local[tier].push(Address::from(entry.address));
                                if tier == 3 && local[3].len() >= per_shard_collect {
                                    break;
                                }
                            }
                        }
                    }
                    (true, was_truncated)
                };
                if outcome.aborted {
                    return outcome;
                }
                if sampled {
                    if truncated {
                        outcome.account_shards_truncated += 1;
                    } else {
                        outcome.account_shards_sampled += 1;
                    }
                    let mut rem = per_shard_collect;
                    for tier in (0..4).rev() {
                        if rem == 0 {
                            break;
                        }
                        let take = local[tier].len().min(rem);
                        acct_tiers[tier].extend(local[tier].drain(..take));
                        rem -= take;
                    }
                }
            }
        }

        let mut slot_tiers: [Vec<(Address, H256)>; 4] = Default::default();
        if max_slots > 0 && max_accounts > 0 {
            let wipes_snapshot = if self.has_wipes.load(Ordering::Acquire) {
                // Preallocate the flat staging buffer strictly OUTSIDE the wipe read lock and
                // NEVER grow it under the lock; build the HashMap only after releasing the guard.
                let prealloc_cap = wipe_capacity_hint.clamp(256, 16_384);
                let mut staged: Vec<(Address, u32)> = Vec::with_capacity(prealloc_cap);
                let copy_ok = match self.wipes.try_read() {
                    Ok(guard) => {
                        let lock_start = std::time::Instant::now();
                        outcome.wipe_map_len = guard.len();
                        let mut ok = true;
                        if guard.len() > staged.capacity() {
                            // Decline immediately with zero allocation under lock; caller sees
                            // `outcome.wipe_map_len` and can retry with a larger off-lock hint.
                            ok = false;
                        } else {
                            for (idx, (&addr, &wgen)) in guard.iter().enumerate() {
                                if (idx & 127) == 127 {
                                    if should_abort() {
                                        outcome.aborted = true;
                                        ok = false;
                                        break;
                                    }
                                    if lock_start.elapsed() >= MAX_SHARD_LOCK_TIME {
                                        ok = false;
                                        break;
                                    }
                                }
                                if staged.len() >= staged.capacity() {
                                    ok = false;
                                    break;
                                }
                                staged.push((addr, wgen));
                            }
                        }
                        drop(guard);
                        ok
                    }
                    Err(_) => false,
                };
                if outcome.aborted {
                    return outcome;
                }
                if copy_ok {
                    let mut copied: SeededHashMap<Address, u32> =
                        SeededHashMap::with_capacity_and_hasher(staged.len(), Default::default());
                    copied.extend(staged);
                    Some(copied)
                } else {
                    outcome.wipe_map_sampled = false;
                    None
                }
            } else {
                Some(SeededHashMap::default())
            };
            if let Some(wipes) = wipes_snapshot {
                let per_shard = max_slots.div_ceil(SHARD_COUNT).max(1);
                let per_shard_collect = per_shard.saturating_mul(4).min(max_slots);
                let mut local: [Vec<(Address, H256)>; 4] =
                    std::array::from_fn(|_| Vec::with_capacity(per_shard_collect));
                for step in 0..SHARD_COUNT {
                    if should_abort() {
                        outcome.aborted = true;
                        return outcome;
                    }
                    let shard_idx = (shard_offset.wrapping_add(step)) % SHARD_COUNT;
                    for tier in &mut local {
                        tier.clear();
                    }
                    let (sampled, truncated) = {
                        let Ok(slab) = self.slots[shard_idx].0.try_read() else {
                            continue;
                        };
                        let len = slab.entries.len();
                        let mut was_truncated = false;
                        if len > 0 {
                            let start = shard_offset.wrapping_mul(257) % len;
                            let limit = len.min(MAX_INSPECT_PER_SHARD);
                            let lock_start = std::time::Instant::now();
                            for i in 0..limit {
                                if (i & 127) == 127 {
                                    if should_abort() {
                                        outcome.aborted = true;
                                        break;
                                    }
                                    if lock_start.elapsed() >= MAX_SHARD_LOCK_TIME {
                                        was_truncated = true;
                                        break;
                                    }
                                }
                                let pos = (start + i) % len;
                                let entry = &slab.entries[pos];
                                let m = entry.meta.load(Ordering::Relaxed);
                                if m & OCCUPIED == 0 {
                                    continue;
                                }
                                let addr = Address::from(entry.address);
                                if wipes.get(&addr).copied().unwrap_or(0) != entry.wipe_gen {
                                    continue;
                                }
                                let tier = usize::from(m & COUNT_MASK);
                                if local[tier].len() < per_shard_collect {
                                    local[tier].push((addr, H256(entry.slot)));
                                    if tier == 3 && local[3].len() >= per_shard_collect {
                                        break;
                                    }
                                }
                            }
                        }
                        (true, was_truncated)
                    };
                    if outcome.aborted {
                        return outcome;
                    }
                    if sampled {
                        if truncated {
                            outcome.slot_shards_truncated += 1;
                        } else {
                            outcome.slot_shards_sampled += 1;
                        }
                        let mut rem = per_shard_collect;
                        for tier in (0..4).rev() {
                            if rem == 0 {
                                break;
                            }
                            let take = local[tier].len().min(rem);
                            slot_tiers[tier].extend(local[tier].drain(..take));
                            rem -= take;
                        }
                    }
                }
            }
        }

        if should_abort() {
            outcome.aborted = true;
            return outcome;
        }

        // Jointly rank accounts and slot owners so hot-slot owners get reserved space in the
        // hot account prefix and standalone hot accounts cannot crowd out hot storage slots.
        let mut accounts: Vec<Address> = Vec::with_capacity(max_accounts.min(4096));
        let mut addr_to_idx: SeededHashMap<Address, u32> = SeededHashMap::default();
        let push_account = |addr: Address,
                            limit: usize,
                            accounts: &mut Vec<Address>,
                            map: &mut SeededHashMap<Address, u32>| {
            if let Some(&idx) = map.get(&addr) {
                return Some(idx);
            }
            if accounts.len() >= limit {
                return None;
            }
            let idx = u32::try_from(accounts.len()).ok()?;
            accounts.push(addr);
            map.insert(addr, idx);
            Some(idx)
        };

        // Reserve up to half of `max_accounts` for distinct owners of hot slots (tier >= 2).
        let mut distinct_hot_slot_owners: Vec<Address> = Vec::new();
        {
            let mut seen_owners: SeededHashMap<Address, ()> = SeededHashMap::default();
            let mut checked = 0usize;
            for tier in [3usize, 2usize] {
                for &(addr, _) in &slot_tiers[tier] {
                    checked += 1;
                    if checked.is_multiple_of(256) && should_abort() {
                        outcome.aborted = true;
                        return outcome;
                    }
                    if seen_owners.insert(addr, ()).is_none() {
                        distinct_hot_slot_owners.push(addr);
                        if distinct_hot_slot_owners.len() >= max_accounts {
                            break;
                        }
                    }
                }
            }
        }
        let hot_owner_reserve = distinct_hot_slot_owners.len().min(max_accounts / 2);
        let standalone_hot_limit = max_accounts.saturating_sub(hot_owner_reserve);

        // Pass 1: Standalone hot accounts up to `standalone_hot_limit`, keeping overflow for Pass 3.
        let mut overflow_hot_accounts: Vec<Address> = Vec::new();
        let mut step = 0usize;
        for tier in [3usize, 2usize] {
            for addr in acct_tiers[tier].drain(..) {
                step += 1;
                if step.is_multiple_of(256) && should_abort() {
                    outcome.aborted = true;
                    return outcome;
                }
                if push_account(addr, standalone_hot_limit, &mut accounts, &mut addr_to_idx)
                    .is_none()
                {
                    overflow_hot_accounts.push(addr);
                }
            }
        }
        // Pass 2: Owners of hot slots (tier >= 2) into the hot prefix.
        for addr in distinct_hot_slot_owners {
            step += 1;
            if step.is_multiple_of(256) && should_abort() {
                outcome.aborted = true;
                return outcome;
            }
            if push_account(addr, max_accounts, &mut accounts, &mut addr_to_idx).is_none() {
                break;
            }
        }
        // Pass 3: Any remaining standalone hot accounts that still fit.
        for addr in overflow_hot_accounts {
            step += 1;
            if step.is_multiple_of(256) && should_abort() {
                outcome.aborted = true;
                return outcome;
            }
            if push_account(addr, max_accounts, &mut accounts, &mut addr_to_idx).is_none() {
                break;
            }
        }
        let hot_account_count = accounts.len();

        // Reserve space among remaining capacity for tier 1/0 slot owners before filling warm accounts.
        let remaining_cap = max_accounts.saturating_sub(accounts.len());
        let warm_owner_reserve = remaining_cap / 2;
        let warm_acct_limit = max_accounts.saturating_sub(warm_owner_reserve);
        let mut overflow_warm_accounts: Vec<Address> = Vec::new();
        for tier in [1usize, 0usize] {
            for addr in acct_tiers[tier].drain(..) {
                step += 1;
                if step.is_multiple_of(256) && should_abort() {
                    outcome.aborted = true;
                    return outcome;
                }
                if push_account(addr, warm_acct_limit, &mut accounts, &mut addr_to_idx).is_none() {
                    overflow_warm_accounts.push(addr);
                }
            }
        }

        // Assemble slots hottest-first, guaranteeing every slot's owner is in `accounts`.
        let mut slots: Vec<(u32, H256)> = Vec::with_capacity(max_slots.min(8192));
        let mut hot_slot_count = 0usize;
        for tier in (0..4).rev() {
            for (addr, slot) in slot_tiers[tier].drain(..) {
                step += 1;
                if step.is_multiple_of(256) && should_abort() {
                    outcome.aborted = true;
                    return outcome;
                }
                if slots.len() >= max_slots {
                    break;
                }
                if let Some(idx) = push_account(addr, max_accounts, &mut accounts, &mut addr_to_idx)
                {
                    slots.push((idx, slot));
                    if tier >= 2 {
                        hot_slot_count += 1;
                    }
                }
            }
        }

        // Fill any leftover account budget with remaining warm standalone accounts.
        for addr in overflow_warm_accounts {
            step += 1;
            if step.is_multiple_of(256) && should_abort() {
                outcome.aborted = true;
                return outcome;
            }
            if push_account(addr, max_accounts, &mut accounts, &mut addr_to_idx).is_none() {
                break;
            }
        }

        outcome.keys = SampledHotKeys {
            accounts,
            hot_account_count,
            slots,
            hot_slot_count,
        };
        outcome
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
            .map(|entry| Arc::clone(&entry.changes))
    }
}

/// A [`FlatStateCache`] pinned at one state; see [`FlatStateCache::attach`].
pub struct FlatStateView {
    cache: Arc<FlatStateCache>,
    epoch: u64,
    fills: AtomicBool,
    /// Immutable snapshot of wipe generations pinned with `epoch` under `control`.
    /// `None` when no accounts have an active wipe generation at `epoch`.
    wipes: Option<Arc<WipeSnapshot>>,
    overlay: Option<ForkOverlay>,
    state_root: Option<H256>,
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

    /// Non-blocking account peek for speculative warm-start (`None` = contended/stale,
    /// `Some(None)` = absent, `Some(Some(acct))` = resident). Never blocks foreground writers
    /// and leaves SIEVE counts untouched.
    pub fn try_peek_account(&self, address: Address) -> Option<Option<FlatAccount>> {
        if self.overlay.is_some() {
            return None;
        }
        self.cache.try_peek_account(self.epoch, address)
    }

    /// Non-blocking storage slot peek for speculative warm-start (`None` = contended/stale,
    /// `Some(None)` = absent, `Some(Some(val))` = resident). Never blocks foreground writers
    /// and leaves SIEVE counts untouched.
    pub fn try_peek_storage(&self, address: Address, key: H256) -> Option<Option<U256>> {
        if self.overlay.is_some() {
            return None;
        }
        self.cache
            .try_peek_slot(self.epoch, address, key, self.wipes.as_deref())
    }

    /// Speculative warm-start account fill that rechecks `should_cancel` before and under the
    /// shard lock, never evicts resident entries, and reports the exact admission outcome.
    pub fn try_fill_account(
        &self,
        address: Address,
        state: AccountState,
        should_cancel: &dyn Fn() -> bool,
    ) -> WarmFillOutcome {
        if self.overlay.is_some() || !self.fills.load(Ordering::Relaxed) {
            return WarmFillOutcome::Stale;
        }
        self.cache
            .try_fill_account_outcome(self.epoch, address, state, should_cancel)
    }

    /// Speculative warm-start storage slot fill that rechecks `should_cancel` before and under
    /// the shard lock, never evicts resident entries, and reports the exact admission outcome.
    pub fn try_fill_storage(
        &self,
        address: Address,
        key: H256,
        value: U256,
        should_cancel: &dyn Fn() -> bool,
    ) -> WarmFillOutcome {
        if self.overlay.is_some() || !self.fills.load(Ordering::Relaxed) {
            return WarmFillOutcome::Stale;
        }
        self.cache.try_fill_slot_outcome(
            self.epoch,
            address,
            key,
            value,
            self.wipes.as_deref(),
            should_cancel,
        )
    }

    #[cold]
    #[inline(never)]
    fn account_with_overlay(&self, overlay: &ForkOverlay, address: Address) -> Option<FlatAccount> {
        if let Some(prior) = overlay.accounts.get(&address) {
            // The overlay holds the parent state only while the cache stays where it was built.
            if !self.cache.epoch_is(self.epoch) {
                return None;
            }
            let entry = (*prior)?;
            return Some(FlatAccount {
                state: entry.state,
                hashed_address: H256(entry.hashed_address),
            });
        }
        self.cache.read_account(self.epoch, address)
    }

    #[cold]
    #[inline(never)]
    fn storage_with_overlay(
        &self,
        overlay: &ForkOverlay,
        address: Address,
        key: H256,
    ) -> Option<U256> {
        let gen_override = overlay.gens.get(&address).copied();
        let Some(prior) = overlay.slots.get(&(address, key)) else {
            return self.cache.read_slot(
                self.epoch,
                address,
                key,
                self.wipes.as_deref(),
                gen_override,
            );
        };
        if !self.cache.epoch_is(self.epoch) {
            return None;
        }
        let wipe_gen = match gen_override {
            Some(wipe_gen) => wipe_gen,
            None => match self.wipes.as_deref() {
                None => 0,
                Some(snap) => snap.gen_of(&address),
            },
        };
        let value = prior
            .filter(|entry| entry.wipe_gen == wipe_gen)
            .map(|entry| U256(entry.value));
        if !self.cache.epoch_is(self.epoch) {
            return None;
        }
        value
    }
}

impl FlatStateLayer for FlatStateView {
    #[inline]
    fn account(&self, address: Address) -> Option<FlatAccount> {
        if let Some(overlay) = &self.overlay {
            return self.account_with_overlay(overlay, address);
        }
        self.cache.read_account(self.epoch, address)
    }

    #[inline]
    fn storage(&self, address: Address, key: H256) -> Option<U256> {
        if let Some(overlay) = &self.overlay {
            return self.storage_with_overlay(overlay, address, key);
        }
        self.cache
            .read_slot(self.epoch, address, key, self.wipes.as_deref(), None)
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
            self.cache
                .fill_slot(self.epoch, address, key, value, self.wipes.as_deref());
        }
    }

    fn state_root(&self) -> Option<H256> {
        self.state_root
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

    /// Every shard layout fits its byte share for both [`SlotEntry`] and [`AccountEntry`],
    /// with the table sized for a 75% live-load ceiling and rebuilt in place so tombstones
    /// never grow it past its share.
    #[test]
    fn shard_layouts_fit_their_budget() {
        fn check_layout<E: Keyed>(
            shard_bytes: usize,
            make_entry: impl Fn(u32) -> E,
            rehash: impl Fn(&E) -> u64,
        ) {
            let max = max_entries_for(shard_bytes, size_of::<E>());
            let mut slab: Slab<E> = Slab::new();
            if max == 0 {
                let entry = make_entry(0);
                slab.insert_new(rehash(&entry), entry, max, &rehash);
                assert_eq!(slab.live, 0);
                assert!(slab.entries.is_empty());
                assert!(slab.table.is_empty());
                assert_eq!(slab.bytes(), 0);
                assert!(slab.bytes() <= shard_bytes);
                return;
            }
            let expected_buckets = table_buckets_for(max).unwrap();
            // Fill past capacity with distinct keys, many times over.
            let rounds = if shard_bytes > 1 << 20 { 3 } else { 50 };
            let mut table_bytes = None;
            for i in 0..max.saturating_mul(rounds) {
                let i = u32::try_from(i).unwrap();
                let entry = make_entry(i);
                slab.insert_new(rehash(&entry), entry, max, &rehash);
                assert!(
                    slab.bytes() <= shard_bytes,
                    "{} > {shard_bytes} for entries of {} bytes",
                    slab.bytes(),
                    size_of::<E>()
                );
                assert_eq!(slab.live, slab.table.len());
                if slab.entries.len() == max {
                    let allocated = slab.table.allocation_size();
                    assert_eq!(*table_bytes.get_or_insert(allocated), allocated);
                    assert_eq!(slab.table.num_buckets(), expected_buckets);
                }
            }
            assert_eq!(slab.live, max);
            assert_eq!(slab.entries.capacity(), max);
            assert!(
                slab.bytes() <= shard_bytes,
                "{} > {shard_bytes} for entries of {} bytes",
                slab.bytes(),
                size_of::<E>()
            );
        }

        fn check_slot_layout(shard_bytes: usize, make_val: impl Fn(u32) -> [u64; 4]) {
            let (max, max_wide) = slot_shard_limits(shard_bytes);
            let mut slab = SlotSlab::new();
            let rehash = |entry: &SlotEntry| {
                let id = u64::from_be_bytes(entry.slot[24..32].try_into().unwrap());
                id.wrapping_mul(0x9e37_79b9_7f4a_7c15)
            };
            if max == 0 {
                let val = CachedSlotValue {
                    wipe_gen: 0,
                    value: make_val(0),
                };
                slab.insert_new(0, address(0).0, hash(0).0, val, max, max_wide, &rehash);
                assert_eq!(slab.live, 0);
                assert!(slab.entries.is_empty());
                assert!(slab.wide_values.is_empty());
                assert!(slab.table.is_empty());
                assert_eq!(slab.bytes(), 0);
                assert!(slab.bytes() <= shard_bytes);
                return;
            }
            let expected_buckets = table_buckets_for(max).unwrap();
            let rounds = if shard_bytes > 1 << 20 { 3 } else { 50 };
            let mut table_bytes = None;
            let mut saw_wide = false;
            for i in 0..max.saturating_mul(rounds) {
                let i = u32::try_from(i).unwrap();
                let raw_val = make_val(i);
                if encode_slot_inline(raw_val).is_none() {
                    saw_wide = true;
                }
                let val = CachedSlotValue {
                    wipe_gen: 0,
                    value: raw_val,
                };
                let probe = u64::from(i).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                slab.insert_new(
                    probe,
                    address(u64::from(i)).0,
                    hash(u64::from(i)).0,
                    val,
                    max,
                    max_wide,
                    &rehash,
                );
                assert!(
                    slab.bytes() <= shard_bytes,
                    "{} > {shard_bytes} for 64B SlotEntry (wide_cap={}, max_wide={max_wide})",
                    slab.bytes(),
                    slab.wide_values.capacity()
                );
                assert_eq!(slab.live, slab.table.len());
                assert!(slab.wide_live <= max_wide);
                assert!(slab.wide_values.capacity() <= max_wide);
                if slab.entries.len() == max {
                    let allocated = slab.table.allocation_size();
                    assert_eq!(*table_bytes.get_or_insert(allocated), allocated);
                    assert_eq!(slab.table.num_buckets(), expected_buckets);
                }
            }
            if !saw_wide {
                assert_eq!(slab.live, max);
                assert_eq!(slab.entries.capacity(), max);
                assert_eq!(slab.wide_live, 0);
                assert!(slab.wide_values.is_empty());
            } else if max_wide > 0 {
                assert!(slab.live >= max_wide.min(max));
                assert!(slab.live <= max);
            }
            assert!(
                slab.bytes() <= shard_bytes,
                "{} > {shard_bytes} for 64B SlotEntry",
                slab.bytes()
            );
        }

        for shard_bytes in [
            0,
            100,
            111,
            175,
            200,
            207,
            512,
            2 << 10,
            8 << 10,
            64 << 10,
            2 << 20,
            4 << 20,
            6 << 20,
            12 << 20,
        ] {
            // 100% inline values
            check_slot_layout(shard_bytes, |i| U256::from(i).0);
            // Mixed 50% inline / 50% full 256-bit wide values
            check_slot_layout(shard_bytes, |i| {
                if i % 2 == 0 {
                    U256::from(i).0
                } else {
                    [
                        u64::from(i) | 1,
                        0x1111_2222_3333_4444,
                        0x5555_6666_7777_8888,
                        0x9999_aaaa_bbbb_cccc,
                    ]
                }
            });
            // 100% full 256-bit wide values (exercises wide-only SIEVE eviction + free list)
            if shard_bytes <= 64 << 10 {
                check_slot_layout(shard_bytes, |i| {
                    [
                        u64::from(i) | 1,
                        0xdead_beef_cafe_babe,
                        0x0123_4567_89ab_cdef,
                        0x8000_0000_0000_0001,
                    ]
                });
            }
            check_layout(
                shard_bytes,
                |i| {
                    let addr = address(u64::from(i));
                    AccountEntry::with_hash(addr, hash(u64::from(i)), AccountState::default())
                },
                |entry: &AccountEntry| {
                    let id = u64::from_be_bytes(entry.address[12..20].try_into().unwrap());
                    id.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                },
            );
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
            ARC_HEADER_BYTES + size_of::<InternalBlockStateChanges>() + size_of::<SizedChanges>()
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

    /// Small (8..28 GiB: 1.5 GiB slots / 0.5 GiB accounts) and full (28+ GiB: 3 GiB / 1 GiB)
    /// budgets reclaim the 2x-table slack while keeping every shard strictly inside its share.
    #[test]
    fn default_budgets_reclaim_table_slack() {
        const GIB: usize = 1024 * 1024 * 1024;
        let constrained = cache(3 * GIB / 2, GIB / 2);
        assert_eq!(constrained.slot_max_entries * SHARD_COUNT, 17_176_576);
        assert_eq!(constrained.slot_max_wide * SHARD_COUNT, 10_735_360);
        assert_eq!(constrained.account_max_entries * SHARD_COUNT, 3_145_728);

        let large = cache(3 * GIB, GIB);
        assert_eq!(large.slot_max_entries * SHARD_COUNT, 34_353_152);
        assert_eq!(large.slot_max_wide * SHARD_COUNT, 21_470_976);
        assert_eq!(large.account_max_entries * SHARD_COUNT, 6_291_456);

        // Every power-of-two bucket count >= 16 maps `HashTable::with_capacity(max_live)`
        // to that exact bucket count with at least `buckets / 8` tombstone headroom.
        for shift in 4..=18 {
            let buckets = 1usize << shift;
            let max_live = max_live_for_buckets(buckets);
            let table: HashTable<u32> = HashTable::with_capacity(max_live);
            assert_eq!(table.num_buckets(), buckets);
            assert!(table.capacity() >= max_live + buckets / 8);
            assert!(table.allocation_size() <= table_bytes_bound(buckets));
        }
    }

    /// Deterministically exercises explicit in-place index rebuilds:
    /// 1. Exhausts `growth_left` with live entries and verifies `ensure_table_headroom`
    ///    keeps `hand`, `live`, every metadata/SIEVE byte, bucket count, and allocation
    ///    unchanged while re-indexing every occupied position exactly once.
    /// 2. Leaves an empty table with `capacity() == 0` (all tombstones) and verifies the
    ///    next insertion rehashes in place without growing the allocation.
    /// 3. Grows a slab with removal holes across `64 -> 128 -> 256` bucket transitions,
    ///    verifying survivors stay indexed and removed holes stay absent at every transition.
    /// 4. Injects a panic partway through repopulation and verifies the slab resets cleanly
    ///    to empty rather than leaving a half-rebuilt index behind.
    #[test]
    fn in_place_rebuild_preserves_sieve_and_handles_full_drain() {
        let make_key_val = |id: u64| {
            (
                address(id).0,
                hash(id).0,
                CachedSlotValue {
                    wipe_gen: 0,
                    value: U256::from(id).0,
                },
            )
        };
        // Identity probe puts key `id` at bucket `id % num_buckets`, letting us fill
        // hashbrown control groups deterministically and create DELETED tombstones on demand.
        let linear_probe =
            |entry: &SlotEntry| u64::from_be_bytes(entry.slot[24..32].try_into().unwrap());

        // 1. 32 buckets, max = 24 (full_capacity = 28, 4 tombstone slots).
        // Inserting probes 0..24 fills the first 16-byte group completely (buckets 0..16)
        // and half of the second; evicting 4 entries from the full first group and inserting
        // probes 24..28 leaves 4 DELETED tombstones so `capacity() == len()` deterministically.
        let shard_bytes =
            24 * size_of::<SlotEntry>() + 15 * size_of::<[u64; 4]>() + table_bytes_bound(32);
        let (max, max_wide) = slot_shard_limits(shard_bytes);
        assert_eq!(max, 24);

        let mut slab = SlotSlab::new();
        for id in 0..24u64 {
            let (addr, slot, val) = make_key_val(id);
            slab.insert_new(id, addr, slot, val, max, max_wide, &linear_probe);
        }
        let steady_alloc = slab.table.allocation_size();
        assert_eq!(slab.table.num_buckets(), 32);

        // Give distinct SIEVE counts (0, 1, 2, 3) to positions 4..24 so the first 4 positions
        // (all in the full first group) are evicted into DELETED tombstones by probes 24..28.
        for id in 4..24u64 {
            let (addr, slot, val) = make_key_val(id);
            let hits = (id - 4) % 4;
            for _ in 0..hits {
                assert_eq!(slab.get_value(id, &addr, &slot), Some(val));
            }
        }
        for id in 24..28u64 {
            let (addr, slot, val) = make_key_val(id);
            slab.insert_new(id, addr, slot, val, max, max_wide, &linear_probe);
            assert_eq!(slab.table.allocation_size(), steady_alloc);
        }
        assert!(
            !slab.table.is_empty() && slab.table.capacity() == slab.table.len(),
            "expected exhausted growth headroom with live entries: len={}, cap={}",
            slab.table.len(),
            slab.table.capacity()
        );

        let hand_before = slab.hand;
        let live_before = slab.live;
        let meta_before: Vec<u8> = slab
            .entries
            .iter()
            .map(|e| e.meta.load(Ordering::Relaxed))
            .collect();

        slab.ensure_table_headroom(&linear_probe);

        assert_eq!(slab.table.allocation_size(), steady_alloc);
        assert_eq!(slab.table.num_buckets(), 32);
        assert_eq!(slab.hand, hand_before);
        assert_eq!(slab.live, live_before);
        let meta_after: Vec<u8> = slab
            .entries
            .iter()
            .map(|e| e.meta.load(Ordering::Relaxed))
            .collect();
        assert_eq!(meta_after, meta_before);
        assert_eq!(slab.table.len(), slab.live);
        assert!(slab.table.capacity() > slab.table.len());

        let mut indexed = 0usize;
        slab.for_each(|addr, slot, wipe_gen, value| {
            let probe = u64::from_be_bytes(slot[24..32].try_into().unwrap());
            assert_eq!(
                slab.peek_value(probe, &addr, &slot),
                Some(CachedSlotValue { wipe_gen, value })
            );
            indexed += 1;
        });
        assert_eq!(indexed, max);

        // 2. Empty table with zero headroom (`is_empty() && capacity() == 0`).
        // Re-exhaust growth headroom with probes 0..24 followed by 24..28, then remove all
        // 24 live entries without triggering a rebuild; the next insert must keep 32 buckets.
        let mut empty_slab = SlotSlab::new();
        for id in 0..24u64 {
            let (addr, slot, val) = make_key_val(id);
            empty_slab.insert_new(id, addr, slot, val, max, max_wide, &linear_probe);
        }
        let empty_alloc = empty_slab.table.allocation_size();
        for id in 24..28u64 {
            let (addr, slot, val) = make_key_val(id);
            empty_slab.insert_new(id, addr, slot, val, max, max_wide, &linear_probe);
        }
        assert_eq!(empty_slab.table.capacity(), empty_slab.table.len());
        let keys: Vec<_> = {
            let mut v = Vec::new();
            empty_slab.for_each(|addr, slot, _, _| {
                let probe = u64::from_be_bytes(slot[24..32].try_into().unwrap());
                v.push((probe, addr, slot));
            });
            v
        };
        for (probe, addr, slot) in keys {
            empty_slab.remove(probe, &addr, &slot);
        }
        assert_eq!(empty_slab.live, 0);
        assert!(empty_slab.table.is_empty());
        assert_eq!(empty_slab.table.capacity(), 0);

        let (addr28, slot28, val28) = make_key_val(28);
        empty_slab.insert_new(28, addr28, slot28, val28, max, max_wide, &linear_probe);
        assert_eq!(empty_slab.table.num_buckets(), 32);
        assert_eq!(empty_slab.table.allocation_size(), empty_alloc);
        assert_eq!(empty_slab.live, 1);
        assert_eq!(empty_slab.table.len(), 1);
        assert_eq!(empty_slab.peek_value(28, &addr28, &slot28), Some(val28));

        // 3. Partial-fill removals before growth across 64 -> 128 -> 256 bucket transitions
        // (and final slab growth clamped at 256 buckets): verify survivors `12..16` stay
        // indexed and holes `0..12` stay absent at each transition.
        let rehash = |entry: &SlotEntry| {
            let id = u64::from_be_bytes(entry.slot[24..32].try_into().unwrap());
            id.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        };
        let probe_of = |id: u64| id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let grow_max = 180usize; // max_buckets = 256 (max_live = 192)
        let grow_max_wide = 112usize;
        let mut growing = SlotSlab::new();
        for id in 0..16u64 {
            let (addr, slot, val) = make_key_val(id);
            growing.insert_new(
                probe_of(id),
                addr,
                slot,
                val,
                grow_max,
                grow_max_wide,
                &rehash,
            );
        }
        assert_eq!(growing.table.num_buckets(), 64);
        for id in 0..12u64 {
            let (addr, slot, _) = make_key_val(id);
            growing.remove(probe_of(id), &addr, &slot);
        }
        assert_eq!(growing.live, 4);
        assert_eq!(growing.table.len(), 4);

        let mut transitions = Vec::new();
        // Insert 164 new entries (bringing `entries.len()` from 16 to 180 without evicting
        // survivors `12..16`), crossing 64 -> 128 -> 256 buckets and clamping at 256.
        for id in 100..264u64 {
            let prev_buckets = growing.table.num_buckets();
            let (addr, slot, val) = make_key_val(id);
            growing.insert_new(
                probe_of(id),
                addr,
                slot,
                val,
                grow_max,
                grow_max_wide,
                &rehash,
            );
            let now_buckets = growing.table.num_buckets();
            if now_buckets != prev_buckets {
                transitions.push((prev_buckets, now_buckets));
                let mut occupied = 0usize;
                growing.for_each(|addr, slot, wipe_gen, value| {
                    let id = u64::from_be_bytes(slot[24..32].try_into().unwrap());
                    assert_eq!(
                        growing.peek_value(probe_of(id), &addr, &slot),
                        Some(CachedSlotValue { wipe_gen, value })
                    );
                    occupied += 1;
                });
                assert_eq!(occupied, growing.live);
                assert_eq!(growing.table.len(), growing.live);
                for survivor in 12..16u64 {
                    let (addr, slot, val) = make_key_val(survivor);
                    assert_eq!(
                        growing.peek_value(probe_of(survivor), &addr, &slot),
                        Some(val)
                    );
                }
                for removed in 0..12u64 {
                    let (addr, slot, _) = make_key_val(removed);
                    assert_eq!(growing.peek_value(probe_of(removed), &addr, &slot), None);
                }
            }
        }
        assert_eq!(transitions, vec![(64, 128), (128, 256)]);
        assert_eq!(
            growing.table.num_buckets(),
            table_buckets_for(grow_max).unwrap()
        );
        assert!(
            growing.table.allocation_size()
                <= table_bytes_bound(table_buckets_for(grow_max).unwrap())
        );

        // 4. A panic partway through `ensure_table_headroom`'s repopulation resets the slab
        // to empty so the shard never retains a half-rebuilt index.
        let mut panic_slab = SlotSlab::new();
        for id in 0..24u64 {
            let (addr, slot, val) = make_key_val(id);
            panic_slab.insert_new(id, addr, slot, val, max, max_wide, &linear_probe);
        }
        for id in 24..28u64 {
            let (addr, slot, val) = make_key_val(id);
            panic_slab.insert_new(id, addr, slot, val, max, max_wide, &linear_probe);
        }
        assert_eq!(panic_slab.table.capacity(), panic_slab.table.len());
        let calls = std::cell::Cell::new(0usize);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            panic_slab.ensure_table_headroom(&|entry: &SlotEntry| {
                let n = calls.get() + 1;
                calls.set(n);
                assert!(n < 5, "injected panic during repopulation");
                linear_probe(entry)
            });
        }));
        assert!(outcome.is_err());
        assert_eq!(panic_slab.live, 0);
        assert_eq!(panic_slab.wide_live, 0);
        assert_eq!(panic_slab.wide_free_head, WIDE_FREE_NONE);
        assert!(panic_slab.entries.is_empty());
        assert!(panic_slab.wide_values.is_empty());
        assert!(panic_slab.table.is_empty());
        // The reset slab remains usable for subsequent insertions.
        let (addr999, slot999, val999) = make_key_val(999);
        panic_slab.insert_new(999, addr999, slot999, val999, max, max_wide, &linear_probe);
        assert_eq!(panic_slab.live, 1);
        assert_eq!(panic_slab.peek_value(999, &addr999, &slot999), Some(val999));
    }

    #[test]
    fn sized_changes_accounting_and_generation_race() {
        let cache = FlatStateCache::new(
            FlatStateCacheBudget {
                account_bytes: 1 << 20,
                slot_bytes: 1 << 20,
            },
            false,
        );
        let gen0 = cache.generation();
        let make_block = |n: u64, generation: u64| InternalBlockStateChanges {
            parent_hash: hash(n - 1),
            block_hash: hash(n),
            fork: FORK,
            generation,
            changes: InternalStateChanges::Updates(vec![AccountUpdate {
                address: address(n),
                info: Some(AccountInfo {
                    nonce: n,
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            storage_roots: Vec::new(),
            prior_storage_roots: Vec::new(),
        };

        let b1 = make_block(1, gen0);
        let b1_bytes = changes_bytes(&b1);
        assert!(changes_outer_lower_bound(&b1) <= b1_bytes);

        {
            let mut control = cache.control();
            let mut pending = Some(b1);
            assert!(
                cache
                    .push_queued_sized(&mut control, &mut pending, b1_bytes)
                    .is_none()
            );
            assert!(pending.is_none());
            assert_eq!(control.queue.len(), 1);
            assert_eq!(control.queue_bytes, b1_bytes);
            assert_eq!(cache.queue_len.load(Ordering::Acquire), 1);
            assert_eq!(cache.queue_bytes.load(Ordering::Acquire), b1_bytes);

            cache.drain_queue(&mut control);
            assert_eq!(control.queue.len(), 0);
            assert_eq!(control.queue_bytes, 0);
            assert_eq!(cache.queue_len.load(Ordering::Acquire), 0);
            assert_eq!(cache.queue_bytes.load(Ordering::Acquire), 0);
            assert_eq!(control.known.len(), 1);
            assert_eq!(control.known_bytes, b1_bytes);

            for n in 2..=(KNOWN_BLOCKS as u64 + 2) {
                let b = make_block(n, gen0);
                let b_bytes = changes_bytes(&b);
                let mut pending = Some(b);
                assert!(
                    cache
                        .push_queued_sized(&mut control, &mut pending, b_bytes)
                        .is_none()
                );
            }
            cache.drain_queue(&mut control);
            assert_eq!(control.known.len(), KNOWN_BLOCKS);
        }

        // Measure before a concurrent `clear()`, then attempt to enqueue under the lock:
        // the locked generation check must reject and leave `pending` intact without allocating
        // an `Arc`.
        let gen1 = cache.generation();
        let stale = make_block(2, gen1);
        let stale_bytes = changes_bytes(&stale);
        cache.clear();
        assert_ne!(cache.generation(), gen1);
        let mut pending = Some(stale);
        let mut control = cache.control();
        assert!(
            cache
                .push_queued_sized(&mut control, &mut pending, stale_bytes)
                .is_some(),
            "stale entry measured before clear() must be rejected under control lock"
        );
        assert_eq!(pending.as_ref().map(|c| c.block_hash), Some(hash(2)));
        assert_eq!(control.queue.len(), 0);
        assert_eq!(control.queue_bytes, 0);
        drop(control);
        drop(pending);
    }

    #[test]
    fn try_view_at_declines_when_control_held_or_queue_nonempty() {
        let cache = cache(16 * 1024 * 1024, 16 * 1024 * 1024);
        assert!(cache.init_tip_if_empty(hash(1), FORK));

        // Succeeds when control is free and queue is empty.
        let TryViewOutcome::Attached {
            view,
            generation: gen0,
            slot_generation: slot_gen0,
        } = cache.try_view_at(hash(1), FORK)
        else {
            panic!("expected Attached");
        };
        assert_eq!(gen0, cache.generation());
        assert_eq!(slot_gen0, cache.slot_generation());

        // Truthful WarmFillOutcome accounting.
        let a1 = address(10);
        let state = AccountState {
            nonce: 1,
            balance: U256::from(5),
            storage_root: *EMPTY_TRIE_HASH,
            code_hash: *EMPTY_KECCAK_HASH,
        };
        assert_eq!(
            view.try_fill_account(a1, state, &|| true),
            WarmFillOutcome::Cancelled
        );
        assert_eq!(
            view.try_fill_account(a1, state, &|| false),
            WarmFillOutcome::Inserted
        );
        assert_eq!(
            view.try_fill_account(a1, state, &|| false),
            WarmFillOutcome::AlreadyPresent
        );
        assert!(view.try_peek_account(a1).unwrap().is_some());
        let s1 = hash(77);
        assert_eq!(
            view.try_fill_storage(a1, s1, U256::from(42), &|| false),
            WarmFillOutcome::Inserted
        );
        assert_eq!(
            view.try_fill_storage(a1, s1, U256::from(42), &|| false),
            WarmFillOutcome::AlreadyPresent
        );
        assert_eq!(view.try_peek_storage(a1, s1), Some(Some(U256::from(42))));

        // Slot-only reset advances slot_generation without advancing full generation.
        {
            let mut ctrl = cache.control();
            cache.reset_slots_locked(&mut ctrl);
        }
        assert_eq!(cache.generation(), gen0);
        assert_eq!(cache.slot_generation(), slot_gen0 + 1);

        // Declines immediately while control lock is held (never blocks foreground writers).
        {
            let _held = cache.control();
            assert!(matches!(
                cache.try_view_at(hash(1), FORK),
                TryViewOutcome::ContendedOrQueued
            ));
        }

        // Declines immediately while queue is non-empty (never drains queue from background).
        {
            let mut ctrl = cache.control();
            let changes = block(2, 1, vec![], *EMPTY_TRIE_HASH);
            assert!(cache.push_queued(&mut ctrl, changes));
        }
        assert!(matches!(
            cache.try_view_at(hash(1), FORK),
            TryViewOutcome::ContendedOrQueued
        ));
        // After settling, tip is hash(2) and try_view_at succeeds there.
        cache.settle();
        assert!(matches!(
            cache.try_view_at(hash(1), FORK),
            TryViewOutcome::TipMismatch
        ));
        assert!(matches!(
            cache.try_view_at(hash(2), FORK),
            TryViewOutcome::Attached { .. }
        ));
    }

    #[test]
    fn sample_hot_keys_bounded_reserves_slot_owners_and_aborts_cleanly() {
        let cache = cache(16 * 1024 * 1024, 16 * 1024 * 1024);
        assert!(cache.init_tip_if_empty(hash(1), FORK));
        let view = view(&cache, 1);

        let base_state = AccountState {
            nonce: 1,
            balance: U256::from(1),
            storage_root: *EMPTY_TRIE_HASH,
            code_hash: *EMPTY_KECCAK_HASH,
        };
        // Insert 30 hot standalone accounts (SIEVE >= 2).
        for i in 1..=30u64 {
            let a = address(i);
            view.fill_account(a, base_state);
            let _ = view.account(a);
            let _ = view.account(a);
        }
        // Insert 10 hot storage slots owned by distinct accounts 101..=110 (not in standalone accounts).
        for i in 101..=110u64 {
            let owner = address(i);
            let slot = hash(i);
            view.fill_storage(owner, slot, U256::from(i));
            let _ = view.storage(owner, slot);
            let _ = view.storage(owner, slot);
        }

        // With max_accounts = 12, owner reservation must admit hot-slot owners even though
        // 30 standalone hot accounts exist.
        let out = cache.sample_hot_keys_bounded(12, 20, 5, &|| false);
        assert!(out.is_complete(true, true));
        assert_eq!(out.keys.accounts.len(), 12);
        assert!(
            out.keys.slots.len() >= 6,
            "hot-slot owners must get reserved space, got {} slots",
            out.keys.slots.len()
        );
        for &(idx, _) in &out.keys.slots {
            assert!((idx as usize) < out.keys.accounts.len());
        }

        // Foreground abort must mark outcome aborted and incomplete.
        let aborted = cache.sample_hot_keys_bounded(12, 20, 0, &|| true);
        assert!(aborted.aborted);
        assert!(!aborted.is_complete(true, true));
    }

    #[test]
    fn wipe_snapshot_zero_to_one_transition_clear_unwind_and_overlay() {
        let cache = cache(16 * 1024 * 1024, 16 * 1024 * 1024);
        let view0 = cache.attach(hash(0), FORK, true, || true).unwrap();
        assert!(
            view0.wipes.is_none(),
            "initial view must use zero-wipe path"
        );
        assert!(!cache.has_wipes.load(Ordering::Acquire));

        let non_empty_state = AccountState {
            nonce: 1,
            balance: U256::from(10),
            storage_root: hash(99),
            code_hash: *EMPTY_KECCAK_HASH,
        };
        view0.fill_account(address(1), non_empty_state);
        view0.fill_account(address(2), non_empty_state);
        view0.fill_storage(address(1), hash(10), U256::from(111));
        view0.fill_storage(address(1), hash(11), U256::from(222));
        view0.fill_storage(address(2), hash(20), U256::from(333));
        assert_eq!(slot(&view0, 1, 10), Some(111));
        assert_eq!(slot(&view0, 2, 20), Some(333));

        // Block 1 wipes account 1 and writes a brand-new value to slot 10 (leaving slot 11 wiped).
        let mut wipe_upd = AccountUpdate::new(address(1));
        wipe_upd.info = info(2, 10);
        wipe_upd.removed_storage = true;
        wipe_upd.added_storage.insert(hash(10), U256::from(999));
        apply(&cache, block(1, 0, vec![wipe_upd], hash(100)));

        // Old view is invalidated by epoch bump.
        assert_eq!(slot(&view0, 1, 10), None);
        assert_eq!(slot(&view0, 2, 20), None);

        // New view captures immutable WipeSnapshot: stale pre-wipe slot 11 is hidden,
        // post-wipe slot 10 and untouched account 2 slot 20 remain readable.
        let view1 = view(&cache, 1);
        assert!(view1.wipes.is_some());
        assert!(cache.has_wipes.load(Ordering::Acquire));
        assert_eq!(slot(&view1, 1, 10), Some(999));
        assert_eq!(slot(&view1, 1, 11), None);
        assert_eq!(slot(&view1, 2, 20), Some(333));

        // Speculative try_view_at shares the snapshot and respects wipe_gen for peek and fill.
        let TryViewOutcome::Attached {
            view: spec_view, ..
        } = cache.try_view_at(hash(1), FORK)
        else {
            panic!("expected speculative view at tip 1");
        };
        assert_eq!(spec_view.try_peek_storage(address(1), hash(11)), Some(None));
        assert_eq!(
            spec_view.try_peek_storage(address(1), hash(10)),
            Some(Some(U256::from(999)))
        );
        assert_eq!(
            spec_view.try_fill_storage(address(1), hash(11), U256::from(444), &|| false),
            WarmFillOutcome::Inserted
        );
        assert_eq!(slot(&view1, 1, 11), Some(444));

        // ForkOverlay at parent (block 0) overrides wipe_gen to Some(0), exposing pre-wipe slots
        // without leaking post-wipe writes.
        let overlay_view = cache.attach(hash(0), FORK, false, || false).unwrap();
        assert!(overlay_view.is_overlay());
        assert_eq!(slot(&overlay_view, 1, 10), Some(111));
        assert_eq!(slot(&overlay_view, 2, 20), Some(333));

        // Unwinding block 1 empties wipes and restores the zero-wipe fast path.
        {
            let mut ctrl = cache.control();
            assert!(cache.unwind_one(&mut ctrl));
        }
        assert!(!cache.has_wipes.load(Ordering::Acquire));
        let view_unwound = view(&cache, 0);
        assert!(view_unwound.wipes.is_none());
        assert_eq!(slot(&view_unwound, 1, 10), Some(111));
        assert_eq!(slot(&view_unwound, 2, 20), Some(333));

        // Re-apply a wipe, then verify reset_slots and clear both reset wipes_snapshot to None.
        let mut wipe_upd2 = AccountUpdate::new(address(1));
        wipe_upd2.info = info(3, 10);
        wipe_upd2.removed_storage = true;
        apply(&cache, block(2, 0, vec![wipe_upd2], *EMPTY_TRIE_HASH));
        assert!(view(&cache, 2).wipes.is_some());

        cache.force_reset_slots_for_test();
        assert!(!cache.has_wipes.load(Ordering::Acquire));
        assert!(view(&cache, 2).wipes.is_none());

        let mut wipe_upd3 = AccountUpdate::new(address(2));
        wipe_upd3.info = info(4, 10);
        wipe_upd3.removed_storage = true;
        apply(&cache, block(3, 2, vec![wipe_upd3], *EMPTY_TRIE_HASH));
        assert!(view(&cache, 3).wipes.is_some());

        cache.clear();
        assert!(!cache.has_wipes.load(Ordering::Acquire));
        let after_clear = cache.attach(hash(3), FORK, true, || true).unwrap();
        assert!(after_clear.wipes.is_none());
    }

    #[test]
    fn wipe_snapshot_bloom_bypass_and_concurrent_wipe_visibility() {
        let cache = cache(16 * 1024 * 1024, 16 * 1024 * 1024);
        let init_view = cache.attach(hash(0), FORK, true, || true).unwrap();

        // Fill > BLOOM_MAX_ENTRIES accounts + slots so the snapshot exercises bloom bypass.
        let wiped_count = (WipeSnapshot::BLOOM_MAX_ENTRIES + 32) as u64;
        let non_empty_state = AccountState {
            nonce: 1,
            balance: U256::from(1),
            storage_root: hash(77),
            code_hash: *EMPTY_KECCAK_HASH,
        };
        for a in 1..=(wiped_count + 16) {
            init_view.fill_account(address(a), non_empty_state);
            init_view.fill_storage(address(a), hash(1), U256::from(a));
        }

        // Concurrent readers spin on `init_view` while block 1 wipes `1..=wiped_count`.
        let stop = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for tid in 0..4u64 {
            let v = Arc::clone(&init_view);
            let s = Arc::clone(&stop);
            readers.push(std::thread::spawn(move || {
                let target = tid + 1;
                while !s.load(Ordering::Acquire) {
                    if let Some(val) = v.storage(address(target), hash(1)) {
                        assert_eq!(
                            val,
                            U256::from(target),
                            "pre-wipe view must never observe post-wipe slot value"
                        );
                    }
                }
            }));
        }

        let updates: Vec<AccountUpdate> = (1..=wiped_count)
            .map(|a| {
                let mut u = AccountUpdate::new(address(a));
                u.info = info(2, 1);
                u.removed_storage = true;
                u.added_storage.insert(hash(1), U256::from(a + 10_000));
                u
            })
            .collect();
        apply(&cache, block(1, 0, updates, hash(88)));
        stop.store(true, Ordering::Release);
        for r in readers {
            r.join().unwrap();
        }

        let post = view(&cache, 1);
        let snap = post.wipes.as_ref().expect("snapshot must be present");
        assert!(
            !snap.bloom_enabled,
            "bloom must bypass once wipe count exceeds BLOOM_MAX_ENTRIES"
        );
        for a in 1..=wiped_count {
            assert_eq!(slot(&post, a, 1), Some(a + 10_000));
        }
        for a in (wiped_count + 1)..=(wiped_count + 16) {
            assert_eq!(slot(&post, a, 1), Some(a));
        }
    }

    /// Verifies exact 64-byte single-cache-line geometry, runtime pointer alignment, lossless
    /// round-trip across every inline and wide encoding boundary (including `0`, `U256::MAX`,
    /// shifted 7-byte windows at every offset `1..=25`, and full 256-bit wide values).
    #[test]
    fn slot_entry_64b_alignment_and_encoding_boundaries() {
        assert_eq!(size_of::<SlotEntry>(), 64);
        assert_eq!(align_of::<SlotEntry>(), 64);

        let mut slab = SlotSlab::new();
        let rehash = |e: &SlotEntry| u64::from_be_bytes(e.slot[24..32].try_into().unwrap());

        let mut test_values: Vec<(U256, bool /* expect_inline */)> = vec![
            (U256::zero(), true),
            (U256::one(), true),
            (U256::from((1u64 << 56) - 1), true),
            (U256::from(1u64 << 56), true), // shifted 1 byte at offset 7
            (U256::from((1u64 << 56) | 1), false), // spans bytes 0..=7 (8 bytes -> wide)
            (U256::from(1_000_000_000_000_000_000u64), true), // 1 ETH = 0x0de0b6b3a7640000 (2 trailing 0 bytes -> inline)
            (U256::from(1_000_000_000_000_000_001u64), false), // 1 ETH + 1 wei -> 8 bytes -> wide
            (U256::MAX, true),
            (U256::MAX - U256::one(), true),
            (U256::MAX - U256::from((1u64 << 56) - 1), true),
            (U256::MAX - U256::from(1u64 << 56), false), // byte 7 is 0xFE != 0xFF -> wide
            (
                U256([
                    0x0123_4567_89ab_cdef,
                    0xfedc_ba98_7654_3210,
                    0x1122_3344_5566_7788,
                    0x99aa_bbcc_ddee_ff00,
                ]),
                false,
            ),
            // 20-byte Ethereum address stored in a slot (spans 20 bytes -> wide).
            (
                U256([0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff01, 0x1234_5678, 0]),
                false,
            ),
        ];

        // Every shifted 7-byte window offset 1..=25 must encode inline and decode losslessly.
        for shift in 1..=usize::from(SLOT_KIND_INLINE_MAX_SHIFT) {
            let mut bytes = [0u8; 32];
            for j in 0..7 {
                bytes[shift + j] = (0xA0u8).wrapping_add(shift as u8).wrapping_add(j as u8);
            }
            let val = U256([
                u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
                u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
                u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
                u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
            ]);
            test_values.push((val, true));
        }
        // Single high bit `1 << 255` must encode inline at shift 25.
        test_values.push((U256([0, 0, 0, 1u64 << 63]), true));

        for (idx, &(val, expect_inline)) in test_values.iter().enumerate() {
            let encoded = encode_slot_inline(val.0);
            assert_eq!(
                encoded.is_some(),
                expect_inline,
                "unexpected inline classification for test value #{idx}: {val:#x}"
            );
            if let Some((kind, payload)) = encoded {
                assert_eq!(decode_slot_value(kind, payload, &[]), Some(val.0));
            }
            let id = idx as u64;
            let addr = address(id + 1).0;
            let slot_key = hash(id + 1).0;
            let cached = CachedSlotValue {
                wipe_gen: (idx % 5) as u32,
                value: val.0,
            };
            slab.insert_new(id, addr, slot_key, cached, 128, 128, &rehash);
            assert_eq!(slab.get_value(id, &addr, &slot_key), Some(cached));
        }

        // Verify every `SlotEntry` element in `slab.entries` starts on an exact 64-byte boundary
        // and every `WideSlotValue` element in `slab.wide_values` starts on an exact 32-byte
        // boundary (so neither ever straddles a 64-byte cache line).
        assert_eq!(size_of::<WideSlotValue>(), 32);
        assert_eq!(align_of::<WideSlotValue>(), 32);
        for entry in &slab.entries {
            let ptr = std::ptr::from_ref(entry) as usize;
            assert_eq!(
                ptr % 64,
                0,
                "SlotEntry at {ptr:#x} is not 64-byte cache-line aligned"
            );
        }
        assert!(!slab.wide_values.is_empty());
        for wide in &slab.wide_values {
            let ptr = std::ptr::from_ref(wide) as usize;
            assert_eq!(
                ptr % 32,
                0,
                "WideSlotValue at {ptr:#x} is not 32-byte aligned"
            );
        }
    }

    /// Proves zero false positives on 1-bit near-collision keys (in both `address` and `slot`)
    /// AND under forced 100%-identical probe hashes, plus exact zero vs absent distinction.
    #[test]
    fn near_collision_keys_forced_hash_collisions_and_zero_vs_absent() {
        let base_addr = [0x5Au8; 20];
        let base_slot = [0xA5u8; 32];

        // 1. Direct SlotSlab test with EVERY key forced onto the exact same probe hash (0xCAFE).
        let mut slab = SlotSlab::new();
        let colliding_rehash = |_: &SlotEntry| 0xCAFE_u64;
        let zero_val = CachedSlotValue {
            wipe_gen: 0,
            value: U256::zero().0,
        };
        let max_val = CachedSlotValue {
            wipe_gen: 0,
            value: U256::MAX.0,
        };
        let wide_val = CachedSlotValue {
            wipe_gen: 0,
            value: [
                0xdead_beef_0000_0001,
                0x1111_2222_3333_4444,
                0x5555_6666_7777_8888,
                0x9999_aaaa_bbbb_cccc,
            ],
        };

        // Insert base key with explicit zero value.
        slab.insert_new(
            0xCAFE,
            base_addr,
            base_slot,
            zero_val,
            512,
            256,
            &colliding_rehash,
        );
        // Flip every single bit of `address` (160 distinct near-collision keys) and insert U256::MAX.
        for bit in 0..160usize {
            let mut a = base_addr;
            a[bit / 8] ^= 1u8 << (bit % 8);
            // Before inserting, absent key MUST return None (not base_addr's zero!).
            assert_eq!(slab.peek_value(0xCAFE, &a, &base_slot), None);
            let expected = if bit % 2 == 0 { max_val } else { wide_val };
            slab.insert_new(0xCAFE, a, base_slot, expected, 512, 256, &colliding_rehash);
        }
        // Flip every single bit of `slot` (256 distinct near-collision keys) and verify none match.
        for bit in 0..256usize {
            let mut s = base_slot;
            s[bit / 8] ^= 1u8 << (bit % 8);
            assert_eq!(
                slab.peek_value(0xCAFE, &base_addr, &s),
                None,
                "1-bit slot flip at bit {bit} collided with base key"
            );
        }
        // Base key MUST still return explicit Some(0), distinct from absent keys (None).
        assert_eq!(
            slab.peek_value(0xCAFE, &base_addr, &base_slot),
            Some(zero_val)
        );
        for bit in 0..160usize {
            let mut a = base_addr;
            a[bit / 8] ^= 1u8 << (bit % 8);
            let expected = if bit % 2 == 0 { max_val } else { wide_val };
            assert_eq!(slab.peek_value(0xCAFE, &a, &base_slot), Some(expected));
        }

        // 2. Full FlatStateCache test: zero vs absent + 1-bit flips in address and slot.
        let cache = cache(4 << 20, 1 << 20);
        let v = cache.attach(hash(0), FORK, true, || true).unwrap();
        let addr0 = Address::from(base_addr);
        let slot0 = H256(base_slot);
        assert_eq!(v.storage(addr0, slot0), None, "uncached slot must be None");
        v.fill_storage(addr0, slot0, U256::zero());
        assert_eq!(
            v.storage(addr0, slot0),
            Some(U256::zero()),
            "cached zero slot must return Some(0), not None"
        );
        let mut addr_flip = base_addr;
        addr_flip[0] ^= 1;
        let mut slot_flip = base_slot;
        slot_flip[31] ^= 1;
        assert_eq!(v.storage(Address::from(addr_flip), slot0), None);
        assert_eq!(v.storage(addr0, H256(slot_flip)), None);
        v.fill_storage(Address::from(addr_flip), slot0, U256::MAX);
        v.fill_storage(addr0, H256(slot_flip), U256(wide_val.value));
        assert_eq!(v.storage(addr0, slot0), Some(U256::zero()));
        assert_eq!(v.storage(Address::from(addr_flip), slot0), Some(U256::MAX));
        assert_eq!(
            v.storage(addr0, H256(slot_flip)),
            Some(U256(wide_val.value))
        );
    }

    /// Exercises all inline <-> wide transitions, wide free-list reuse with zero leaks,
    /// wide-only SIEVE eviction when `wide_live == max_wide`, tiny `max_wide == 0` stale
    /// removal soundness, and `try_fill_slot_outcome` migration with wide values.
    #[test]
    fn wide_pool_transitions_free_list_eviction_and_warm_start_migration() {
        let rehash = |e: &SlotEntry| u64::from_be_bytes(e.slot[24..32].try_into().unwrap());
        let wide_of = |n: u64| CachedSlotValue {
            wipe_gen: 0,
            value: [n | 1, 0x1234_5678_9abc_def0, 0x0fed_cba9_8765_4321, n + 7],
        };
        let inline_of = |n: u64| CachedSlotValue {
            wipe_gen: 0,
            value: U256::from(n).0,
        };

        // 1. All 4 upsert transitions (inline->wide, wide->wide in-place, wide->inline,
        //    inline->inline) plus zero leak verification on `wide_live` and `wide_values`.
        let mut slab = SlotSlab::new();
        let max = 16usize;
        let max_wide = 4usize;

        for id in 0..4u64 {
            slab.insert_new(
                id,
                address(id).0,
                hash(id).0,
                wide_of(id),
                max,
                max_wide,
                &rehash,
            );
        }
        assert_eq!(slab.live, 4);
        assert_eq!(slab.wide_live, 4);
        assert_eq!(slab.wide_values.len(), 4);

        // wide -> wide in-place overwrite works even when `wide_live == max_wide` without evicting!
        slab.upsert(
            1,
            address(1).0,
            hash(1).0,
            wide_of(101),
            max,
            max_wide,
            &rehash,
        );
        assert_eq!(slab.live, 4);
        assert_eq!(slab.wide_live, 4);
        assert_eq!(
            slab.peek_value(1, &address(1).0, &hash(1).0),
            Some(wide_of(101))
        );

        // wide -> inline frees wide slot onto free list; subsequent wide insert reuses it.
        slab.upsert(
            2,
            address(2).0,
            hash(2).0,
            inline_of(222),
            max,
            max_wide,
            &rehash,
        );
        assert_eq!(slab.wide_live, 3);
        assert_ne!(slab.wide_free_head, WIDE_FREE_NONE);
        slab.insert_new(
            10,
            address(10).0,
            hash(10).0,
            wide_of(10),
            max,
            max_wide,
            &rehash,
        );
        assert_eq!(slab.wide_live, 4);
        assert_eq!(
            slab.wide_values.len(),
            4,
            "reused freed wide slot without growing"
        );

        // Promote hot wide keys (0, 1, 10) to SIEVE count 3; keep key 3 at count 0.
        // Now upgrading inline key 2 -> wide must evict cold wide key 3 (not hot wide keys,
        // and not key 2 itself!).
        for id in [0u64, 1, 10] {
            for _ in 0..3 {
                assert!(slab.get_value(id, &address(id).0, &hash(id).0).is_some());
            }
        }
        slab.upsert(
            2,
            address(2).0,
            hash(2).0,
            wide_of(202),
            max,
            max_wide,
            &rehash,
        );
        assert_eq!(slab.wide_live, 4);
        assert_eq!(
            slab.peek_value(2, &address(2).0, &hash(2).0),
            Some(wide_of(202))
        );
        assert_eq!(
            slab.peek_value(3, &address(3).0, &hash(3).0),
            None,
            "cold wide victim evicted"
        );
        for id in [0u64, 1, 10] {
            assert!(
                slab.peek_value(id, &address(id).0, &hash(id).0).is_some(),
                "hot wide key {id} must survive wide eviction"
            );
        }

        // 2. Tiny shard (`max_entries = 1, max_wide = 0`): updating inline -> wide MUST remove
        //    the old inline entry rather than leaving stale state behind.
        let mut tiny = SlotSlab::new();
        tiny.insert_new(1, address(1).0, hash(1).0, inline_of(42), 1, 0, &rehash);
        assert_eq!(
            tiny.peek_value(1, &address(1).0, &hash(1).0),
            Some(inline_of(42))
        );
        tiny.upsert(1, address(1).0, hash(1).0, wide_of(99), 1, 0, &rehash);
        assert_eq!(
            tiny.peek_value(1, &address(1).0, &hash(1).0),
            None,
            "stale inline value must be removed when wide cannot fit"
        );
        assert_eq!(tiny.live, 0);

        // 2b. Full 4-entry shard with 2 inline + 2 wide (max_wide = 2): promoting BOTH inline
        //     entries to wide leaves 2 consecutive holes on `entry_free_head`; the next 2 inline
        //     insertions MUST pop both holes in O(1) without advancing `hand` or evicting any
        //     live entry.
        let mut four = SlotSlab::new();
        four.insert_new(0, address(0).0, hash(0).0, inline_of(10), 4, 2, &rehash);
        four.insert_new(1, address(1).0, hash(1).0, inline_of(11), 4, 2, &rehash);
        four.insert_new(2, address(2).0, hash(2).0, wide_of(2), 4, 2, &rehash);
        four.insert_new(3, address(3).0, hash(3).0, wide_of(3), 4, 2, &rehash);
        assert_eq!(four.live, 4);
        assert_eq!(four.wide_live, 2);
        four.upsert(0, address(0).0, hash(0).0, wide_of(100), 4, 2, &rehash);
        four.upsert(1, address(1).0, hash(1).0, wide_of(101), 4, 2, &rehash);
        assert_eq!(
            four.live, 2,
            "two wide victims evicted into entry_free_head"
        );
        assert_eq!(four.wide_live, 2);
        assert_ne!(four.entry_free_head, ENTRY_FREE_NONE);
        let hand_before_reuse = four.hand;
        four.insert_new(4, address(4).0, hash(4).0, inline_of(40), 4, 2, &rehash);
        four.insert_new(5, address(5).0, hash(5).0, inline_of(50), 4, 2, &rehash);
        assert_eq!(
            four.live, 4,
            "both inserts must pop vacant holes without evicting any live entry"
        );
        assert_eq!(four.wide_live, 2);
        assert_eq!(four.entry_free_head, ENTRY_FREE_NONE);
        assert_eq!(
            four.hand, hand_before_reuse,
            "O(1) free-list pop must not scan or move the SIEVE hand"
        );
        assert_eq!(
            four.peek_value(0, &address(0).0, &hash(0).0),
            Some(wide_of(100))
        );
        assert_eq!(
            four.peek_value(1, &address(1).0, &hash(1).0),
            Some(wide_of(101))
        );
        assert_eq!(
            four.peek_value(4, &address(4).0, &hash(4).0),
            Some(inline_of(40))
        );
        assert_eq!(
            four.peek_value(5, &address(5).0, &hash(5).0),
            Some(inline_of(50))
        );

        // 2b-ii. `upsert_no_evict` (warm-start) also reuses vacant holes on `entry_free_head`
        //        when `entries.len() == max_entries` without allocating, rehashing, or evicting.
        four.remove(4, &address(4).0, &hash(4).0);
        assert_eq!(four.live, 3);
        assert_eq!(four.entries.len(), 4);
        assert_ne!(four.entry_free_head, ENTRY_FREE_NONE);
        let cap_before = four.entries.capacity();
        let table_alloc_before = four.table.allocation_size();
        assert!(four.has_free_preallocated_slot(4, 2, false));
        assert_eq!(
            four.upsert_no_evict(6, address(6).0, hash(6).0, inline_of(60), 4, 2, &rehash),
            Ok(())
        );
        assert_eq!(four.live, 4);
        assert_eq!(four.entries.len(), 4);
        assert_eq!(four.entries.capacity(), cap_before);
        assert_eq!(four.table.allocation_size(), table_alloc_before);
        assert_eq!(four.entry_free_head, ENTRY_FREE_NONE);
        assert_eq!(
            four.peek_value(6, &address(6).0, &hash(6).0),
            Some(inline_of(60))
        );

        // 2c. Panic safety of `migrate_into_preallocated`: if `rehash` panics mid-migration,
        //     the source slab must remain completely intact and consistent.
        let mut intact = SlotSlab::new();
        for id in 0..8u64 {
            let v = if id % 2 == 0 {
                inline_of(id)
            } else {
                wide_of(id)
            };
            intact.insert_new(id, address(id).0, hash(id).0, v, 16, 16, &rehash);
        }
        let fresh = SlotSlab::with_preallocated_capacity(32, 32, 64);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = intact.migrate_into_preallocated(fresh, true, &|entry: &SlotEntry| {
                let id = rehash(entry);
                assert!(id != 3, "injected panic during migration");
                id
            });
        }));
        assert!(panicked.is_err());
        assert_eq!(intact.live, 8);
        assert_eq!(intact.table.len(), 8);
        assert_eq!(intact.wide_live, 4);
        for id in 0..8u64 {
            let expected = if id % 2 == 0 {
                inline_of(id)
            } else {
                wide_of(id)
            };
            assert_eq!(
                intact.peek_value(id, &address(id).0, &hash(id).0),
                Some(expected)
            );
        }

        // 3. Speculative warm-start (`try_fill_slot_outcome`) with wide values, SIEVE preservation
        //    across preallocated migration, and stale-wipe-gen wide overwrite.
        let cache = cache(16 * 1024 * 1024, 4 * 1024 * 1024);
        let view0 = cache.attach(hash(0), FORK, true, || true).unwrap();
        let w1 = U256(wide_of(77).value);
        let w2 = U256(wide_of(88).value);
        // Seed one foreground inline entry so the shard starts with tiny capacity & empty wide pool.
        view0.fill_storage(address(1), hash(1), U256::from(5));
        assert_eq!(view0.storage(address(1), hash(1)), Some(U256::from(5)));
        assert_eq!(view0.storage(address(1), hash(1)), Some(U256::from(5)));

        let TryViewOutcome::Attached { view: spec, .. } = cache.try_view_at(hash(0), FORK) else {
            panic!("expected speculative view");
        };
        assert_eq!(
            spec.try_fill_storage(address(1), hash(2), w1, &|| false),
            WarmFillOutcome::Inserted
        );
        assert_eq!(
            spec.try_fill_storage(address(1), hash(2), w1, &|| false),
            WarmFillOutcome::AlreadyPresent
        );
        assert_eq!(spec.try_peek_storage(address(1), hash(2)), Some(Some(w1)));
        assert_eq!(view0.storage(address(1), hash(2)), Some(w1));
        assert_eq!(view0.storage(address(1), hash(1)), Some(U256::from(5)));

        // Wipe account 1 synchronously under `control` (without spawning an async worker that
        // could contend with `try_view_at`), so slot 1 has a stale wipe_gen, then overwrite
        // inline -> wide via warm-start.
        let mut wipe_upd = AccountUpdate::new(address(1));
        wipe_upd.info = info(2, 10);
        wipe_upd.removed_storage = true;
        {
            let mut ctrl = cache.control();
            let changes = stamped(&cache, block(1, 0, vec![wipe_upd], *EMPTY_TRIE_HASH));
            assert!(cache.push_queued(&mut ctrl, changes));
            cache.drain_queue(&mut ctrl);
        }
        let TryViewOutcome::Attached { view: spec1, .. } = cache.try_view_at(hash(1), FORK) else {
            panic!("expected speculative view at block 1");
        };
        assert_eq!(
            spec1.try_fill_storage(address(1), hash(1), w2, &|| false),
            WarmFillOutcome::Inserted
        );
        assert_eq!(spec1.try_peek_storage(address(1), hash(1)), Some(Some(w2)));
    }

    /// Concurrent stress test covering readers, stale fills, block applies, shallow reorgs, and
    /// unwinds across mixed zero, small inline, shifted ETH, `U256::MAX`, and wide 256-bit values.
    #[test]
    fn concurrent_mixed_value_kinds_reorg_and_unwind_stress() {
        const KEYS: u64 = 48;
        let expected_value = |block_num: u64, key: u64| -> U256 {
            match (block_num + key) % 5 {
                0 => U256::zero(),
                1 => U256::from(block_num * 1000 + key),
                2 => U256::from(block_num + 1) * U256::from(1_000_000_000_000_000_000u64),
                3 => U256::MAX - U256::from(block_num + key),
                _ => U256([
                    block_num ^ 0x1111_2222_3333_4445,
                    key.wrapping_mul(0x9e37_79b9_7f4a_7c15),
                    block_num.wrapping_mul(0xbf58_476d_1ce4_e5b9),
                    0x8000_0000_0000_0001 ^ key,
                ]),
            }
        };

        let cache = cache(2 << 20, 1 << 20);
        cache.attach(hash(0), FORK, true, || true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let verified = Arc::new(AtomicU64::new(0));
        let mut threads = Vec::new();
        for tid in 0..4u64 {
            let cache = Arc::clone(&cache);
            let stop = Arc::clone(&stop);
            let verified = Arc::clone(&verified);
            threads.push(std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let Some(tip) = cache.tip() else { continue };
                    let Some(v) = cache.view_at(tip, FORK) else {
                        continue;
                    };
                    let n = tip.to_low_u64_be();
                    if n == 0 {
                        continue;
                    }
                    for key in 0..KEYS {
                        let exp = expected_value(n, key);
                        if let Some(seen) = v.storage(address(1), hash(key)) {
                            assert_eq!(seen, exp, "state/value mismatch at block {n}, key {key}");
                            verified.fetch_add(1, Ordering::Relaxed);
                        }
                        if (key + tid) % 4 == 0 {
                            v.fill_storage(address(1), hash(key), exp);
                        }
                    }
                }
            }));
        }

        let mut parent = 0u64;
        for step in 1..=120u64 {
            let mut upd = AccountUpdate::new(address(1));
            upd.info = info(step, step);
            for key in 0..KEYS {
                upd.added_storage
                    .insert(hash(key), expected_value(step, key));
            }
            apply(&cache, block(step, parent, vec![upd], hash(step)));
            if step % 6 == 0 {
                let sibling = 500_000 + step;
                let mut sib_upd = AccountUpdate::new(address(1));
                sib_upd.info = info(sibling, sibling);
                for key in 0..KEYS {
                    sib_upd
                        .added_storage
                        .insert(hash(key), expected_value(sibling, key));
                }
                apply(&cache, block(sibling, parent, vec![sib_upd], hash(sibling)));
                assert!(cache.attach(hash(sibling), FORK, true, || false).is_some());
                parent = sibling;
            } else {
                parent = step;
            }
            if step == 120 && verified.load(Ordering::Relaxed) == 0 {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }

        stop.store(true, Ordering::Release);
        for t in threads {
            t.join().unwrap();
        }
        let final_view = view(&cache, parent);
        for key in 0..KEYS {
            assert_eq!(
                final_view.storage(address(1), hash(key)),
                Some(expected_value(parent, key))
            );
        }
    }
}
