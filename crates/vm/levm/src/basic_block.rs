//! Compiled basic-block IR, peephole/constant folding, and pre-validated static-jump
//! quickening for LEVM.
//!
//! Analyzes deployed bytecode (`code.hash != H256::zero()`) once per distinct code hash and fork
//! in a single `O(code.len())` linear pass and caches the resulting [`BasicBlockTable`] in a
//! fixed-size 4,096-set 8-way static global cache fronted by a lock-free, atomic-free
//! direct-mapped thread-local L1 cache ([`BasicBlockHandle`]).
//!
//! Each fused basic block is compiled once into a compact stream of pre-decoded 16-byte
//! [`MicroOp`]s with general-purpose algebraic/stack-machine peephole optimizations:
//! - Compile-time constant folding across `PUSH` + unary/binary ALU, bitwise, shift, and
//!   comparison ops (automatically collapsing idioms such as Solidity's `1 << 160 - 1` mask).
//! - Immediate-operand ALU/shift/comparison ops (`AddImm`, `SubImm`, `RevSubImm`, `MulImm`,
//!   `AndImm`/`AndConst`, `OrImm`/`OrConst`, `XorImm`/`XorConst`, `EqImm`/`EqConst`,
//!   `LtImm`/`GtImm`/`RevLtImm`/`RevGtImm`, `ShlImm`/`ShrImm`/`SarImm`, `ByteImm`) that
//!   eliminate intermediate 32-byte stack pushes and pops.
//! - Dead-op elimination (`PUSH+POP`, `DUP+POP`, `SWAPk+SWAPk`) and stack-permutation fusions
//!   (`PopN`, `Swap1Pop`, `Swap2Pop`, `Swap2Swap1`, `Dup2Swap1`, `DupAdd`, `DupSub`, `DupAnd`,
//!   `DupEq`, `Push2U64`).
//! - Safe in-block `CALLDATALOAD` (plus `CalldataLoadImm` and `CalldataSelector`) and
//!   in-bounds fast-path `MLOAD`/`MSTORE` (`Mload`, `MloadImm`, `Mstore`, `MstoreImm`) with
//!   exact mid-block cold bailout to memory expansion when `offset + 32 > memory.len()`.
//! - Pre-validated static jump/branch terminators (`StaticJump`, `StaticJumpi`,
//!   `CmpStaticJumpi`, `CmpImmStaticJumpi`) verified once against the bytecode's `JUMPDEST`
//!   bitmap at compile time.
//! - Compiled basic-block entry bytes are marked with [`FUSED_BLOCK_SENTINEL`] (`0xEE`), while raw
//!   occurrences of `0xEE` at instruction boundaries are escaped to [`QUICKENED_ESCAPE_SENTINEL`]
//!   (`0xEF`) so fallback dispatch always executes the original raw opcode.
//!
//! At runtime, entering a compiled block performs **one** gas check and **one** stack
//! underflow/overflow check for the entire block. If any entry check fails, control falls back
//! cleanly to canonical single-opcode dispatch so exceptional halt ordering (`StackUnderflow`
//! vs `StackOverflow` vs `OutOfGas` vs `InvalidJump`) matches consensus byte-for-byte.
//! Tracing (`TRACED`), EIP-8141 validation (`VALIDATING`), and `DebugMode` bypass quickening.

#[cfg(not(feature = "perf_opcode_timings"))]
use crate::memory::Memory;
#[cfg(not(feature = "perf_opcode_timings"))]
use crate::opcode_handlers::{
    arithmetic::wrapping_mul,
    bitwise_comparison::{shift_left, shift_right},
};
use ethrex_common::{
    H256, U256,
    types::{BYTECODE_PADDING, Code, Fork},
};
use std::{
    cell::RefCell,
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    ptr::NonNull,
    rc::Rc,
    sync::{
        Arc, OnceLock, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
};

/// Thread-local non-atomic handle to a shared [`BasicBlockTable`].
///
/// Cloning and dropping on the same thread touches only a non-atomic `Rc` count (avoiding
/// cross-core atomic cache-line bouncing across parallel speculative workers).
#[derive(Debug, Clone)]
pub struct BasicBlockHandle {
    #[expect(
        clippy::redundant_allocation,
        reason = "thread-local Rc avoids cross-core atomic Arc refcount contention per CALL"
    )]
    _owner: Rc<Arc<BasicBlockTable>>,
    ptr: NonNull<BasicBlockTable>,
}

impl BasicBlockHandle {
    #[inline(always)]
    fn from_arc(arc: Arc<BasicBlockTable>) -> Self {
        let ptr = NonNull::from(&*arc);
        Self {
            _owner: Rc::new(arc),
            ptr,
        }
    }

    #[inline(always)]
    pub(crate) fn as_table(&self) -> &BasicBlockTable {
        // SAFETY: `self._owner` keeps the underlying `Arc<BasicBlockTable>` alive.
        #[expect(unsafe_code, reason = "owned Rc<Arc<BasicBlockTable>> keeps ptr valid")]
        unsafe {
            self.ptr.as_ref()
        }
    }
}

/// Number of global cache sets (power of two).
const GLOBAL_SETS: usize = 4096;
/// Associativity of each global cache set (`4096 * 8 = 32,768` deployed contracts).
const GLOBAL_WAYS: usize = 8;
/// Number of direct-mapped slots in each thread's lock-free L1 cache (power of two).
const TL_SLOTS: usize = 256;
/// Hard byte budget across all live quickened tables process-wide (256 MiB), tracked until
/// the final `Drop` of each `BasicBlockTable` across global cache, TLS caches, and live frames.
const MAX_GLOBAL_CACHE_BYTES: usize = 256 * 1024 * 1024;
/// Per-thread byte cap for `TL_BB_CACHE` (8 MiB) with incremental rotating-victim eviction.
const MAX_TL_CACHE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum rotating cross-set eviction probes per miss when the global byte budget is full.
const CROSS_SET_EVICT_PROBES: usize = 16;
/// Maximum bytecode length eligible for shared quickening cache (64 KiB; covers both 24 KiB
/// Mainnet and 48 KiB Amsterdam contracts while keeping oversized synthetic RPC overrides out).
const MAX_QUICKENED_CODE_LEN: usize = 65_536;

static GLOBAL_BB_CACHE_BYTES: AtomicUsize = AtomicUsize::new(0);
static NEXT_EVICT_SET: AtomicUsize = AtomicUsize::new(0);
/// Epoch bumped when global eviction cannot free enough bytes so active threads drop pinned
/// thread-local handles on their next lookup.
static TL_CACHE_EPOCH: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn bb_hash_seed() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    *SEED.get_or_init(|| {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(0x517c_c1b7_2722_0a95);
        hasher.finish()
    })
}

/// Derives per-process randomized `(global_set_idx, tl_slot_idx)` from `code.hash` so
/// offline-mined bytecode hashes cannot collide into a single cache set. The fork is left out, so
/// one code's tables share a set; [`CacheKey`] tells them apart.
#[inline(always)]
fn cache_indices(hash: &H256) -> (usize, usize) {
    let w0 = u64::from_le_bytes([
        hash.0[0], hash.0[1], hash.0[2], hash.0[3], hash.0[4], hash.0[5], hash.0[6], hash.0[7],
    ]);
    let w1 = u64::from_le_bytes([
        hash.0[8], hash.0[9], hash.0[10], hash.0[11], hash.0[12], hash.0[13], hash.0[14],
        hash.0[15],
    ]);
    let seed = bb_hash_seed();
    let mixed = (w0 ^ seed).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ (w1.rotate_left(17) ^ seed.rotate_right(13)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let mixed = mixed ^ (mixed >> 30);
    let set_idx =
        usize::try_from((mixed >> 16) & u64::try_from(GLOBAL_SETS - 1).unwrap_or(0)).unwrap_or(0);
    let tl_idx =
        usize::try_from((mixed >> 40) & u64::try_from(TL_SLOTS - 1).unwrap_or(0)).unwrap_or(0);
    (set_idx, tl_idx)
}

#[inline]
fn try_reserve_global_bytes(bytes: usize) -> bool {
    if bytes == 0 {
        return true;
    }
    let mut cur = GLOBAL_BB_CACHE_BYTES.load(Ordering::Relaxed);
    while cur.saturating_add(bytes) <= MAX_GLOBAL_CACHE_BYTES {
        match GLOBAL_BB_CACHE_BYTES.compare_exchange_weak(
            cur,
            cur.saturating_add(bytes),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return true,
            Err(actual) => cur = actual,
        }
    }
    false
}

#[inline]
fn release_global_bytes(bytes: usize) {
    if bytes == 0 {
        return;
    }
    let mut cur = GLOBAL_BB_CACHE_BYTES.load(Ordering::Relaxed);
    while let Err(next) = GLOBAL_BB_CACHE_BYTES.compare_exchange_weak(
        cur,
        cur.saturating_sub(bytes),
        Ordering::Relaxed,
        Ordering::Relaxed,
    ) {
        cur = next;
    }
}

/// Evicts occupied entries from rotating global sets (without holding the caller's set lock)
/// until `needed` bytes can be reserved or the probe budget is exhausted.
fn evict_cross_set_for_budget(needed: usize, skip_set: usize) -> bool {
    if try_reserve_global_bytes(needed) {
        return true;
    }
    for _ in 0..CROSS_SET_EVICT_PROBES {
        let idx = NEXT_EVICT_SET.fetch_add(1, Ordering::Relaxed) & (GLOBAL_SETS - 1);
        if idx == skip_set {
            continue;
        }
        #[expect(clippy::indexing_slicing, reason = "idx masked to 0..GLOBAL_SETS")]
        let evicted = if let Ok(mut guard) = GLOBAL_BB_CACHE[idx].try_write() {
            guard.evict_one_occupied()
        } else {
            None
        };
        drop(evicted);
        if try_reserve_global_bytes(needed) {
            return true;
        }
    }
    false
}

type SharedEntry = Option<Arc<BasicBlockTable>>;
type LocalEntry = Option<BasicBlockHandle>;

#[inline]
fn entry_bytes(entry: &SharedEntry) -> usize {
    entry.as_ref().map_or(0, |t| t.byte_size())
}

/// What a compiled table is cached under. A table holds gas sums and opcode choices, so one
/// compiled at a fork must never run at another, even while both would come out the same.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheKey {
    hash: H256,
    fork: Fork,
}

impl CacheKey {
    /// The key of an empty slot. No lookup uses it: code with a zero hash is never cached.
    const EMPTY: Self = Self {
        hash: H256::zero(),
        fork: Fork::Frontier,
    };
}

struct GlobalSlot {
    key: CacheKey,
    entry: SharedEntry,
}

impl GlobalSlot {
    const EMPTY: Self = Self {
        key: CacheKey::EMPTY,
        entry: None,
    };
}

struct GlobalSet {
    slots: [GlobalSlot; GLOBAL_WAYS],
    next_victim: u8,
}

impl GlobalSet {
    const EMPTY: Self = Self {
        slots: [const { GlobalSlot::EMPTY }; GLOBAL_WAYS],
        next_victim: 0,
    };

    #[inline]
    fn get(&self, key: &CacheKey) -> Option<SharedEntry> {
        for slot in &self.slots {
            if slot.key == *key {
                return Some(slot.entry.clone());
            }
        }
        None
    }

    fn evict_one_occupied(&mut self) -> SharedEntry {
        let start = usize::from(self.next_victim) & (GLOBAL_WAYS - 1);
        for offset in 0..GLOBAL_WAYS {
            let way = (start.wrapping_add(offset)) & (GLOBAL_WAYS - 1);
            #[expect(clippy::indexing_slicing, reason = "way masked to 0..GLOBAL_WAYS")]
            let slot = &mut self.slots[way];
            if slot.entry.is_some() {
                slot.key = CacheKey::EMPTY;
                self.next_victim = u8::try_from(way).unwrap_or(0).wrapping_add(1);
                return slot.entry.take();
            }
        }
        None
    }

    #[inline]
    fn insert_or_get(
        &mut self,
        key: CacheKey,
        entry: SharedEntry,
        pre_reserved: bool,
    ) -> (SharedEntry, bool) {
        let new_bytes = entry_bytes(&entry);
        for slot in &self.slots {
            if slot.key == key {
                if pre_reserved {
                    release_global_bytes(new_bytes);
                }
                return (slot.entry.clone(), true);
            }
        }
        let mut reserved = pre_reserved || try_reserve_global_bytes(new_bytes);
        if reserved {
            if let Some(table) = &entry {
                table.tracked_bytes.store(new_bytes, Ordering::Relaxed);
            }
            for slot in &mut self.slots {
                if slot.key == CacheKey::EMPTY {
                    slot.key = key;
                    slot.entry = entry.clone();
                    return (entry, true);
                }
            }
            let way = usize::from(self.next_victim) & (GLOBAL_WAYS - 1);
            self.next_victim = self.next_victim.wrapping_add(1);
            #[expect(clippy::indexing_slicing, reason = "way masked to 0..GLOBAL_WAYS")]
            let victim = &mut self.slots[way];
            victim.key = key;
            victim.entry = entry.clone();
            return (entry, true);
        }

        let start = usize::from(self.next_victim) & (GLOBAL_WAYS - 1);
        for offset in 0..GLOBAL_WAYS {
            let way = (start.wrapping_add(offset)) & (GLOBAL_WAYS - 1);
            #[expect(clippy::indexing_slicing, reason = "way masked to 0..GLOBAL_WAYS")]
            let victim = &mut self.slots[way];
            if victim.entry.is_none() {
                continue;
            }
            let old = victim.entry.take();
            victim.key = CacheKey::EMPTY;
            drop(old);
            if try_reserve_global_bytes(new_bytes) {
                reserved = true;
                if let Some(table) = &entry {
                    table.tracked_bytes.store(new_bytes, Ordering::Relaxed);
                }
                victim.key = key;
                victim.entry = entry.clone();
                self.next_victim = u8::try_from(way).unwrap_or(0).wrapping_add(1);
                break;
            }
        }
        if reserved {
            (entry, true)
        } else {
            self.next_victim = self.next_victim.wrapping_add(1);
            (None, false)
        }
    }
}

static GLOBAL_BB_CACHE: [RwLock<GlobalSet>; GLOBAL_SETS] =
    [const { RwLock::new(GlobalSet::EMPTY) }; GLOBAL_SETS];

struct TlSlot {
    key: CacheKey,
    entry: LocalEntry,
    bytes: usize,
}

impl TlSlot {
    const EMPTY: Self = Self {
        key: CacheKey::EMPTY,
        entry: None,
        bytes: 0,
    };
}

struct TlCache {
    epoch: usize,
    last_key: CacheKey,
    last_entry: LocalEntry,
    total_bytes: usize,
    evict_cursor: usize,
    slots: [TlSlot; TL_SLOTS],
}

impl TlCache {
    const EMPTY: Self = Self {
        epoch: 0,
        last_key: CacheKey::EMPTY,
        last_entry: None,
        total_bytes: 0,
        evict_cursor: 0,
        slots: [const { TlSlot::EMPTY }; TL_SLOTS],
    };

    #[inline]
    fn clear_all(&mut self, new_epoch: usize) {
        for slot in &mut self.slots {
            slot.key = CacheKey::EMPTY;
            slot.entry = None;
            slot.bytes = 0;
        }
        self.total_bytes = 0;
        self.evict_cursor = 0;
        self.last_key = CacheKey::EMPTY;
        self.last_entry = None;
        self.epoch = new_epoch;
    }

    #[inline]
    fn sync_epoch(&mut self) {
        let global_epoch = TL_CACHE_EPOCH.load(Ordering::Relaxed);
        if self.epoch != global_epoch {
            self.clear_all(global_epoch);
        }
    }

    #[inline]
    fn insert(&mut self, tl_idx: usize, key: CacheKey, local: LocalEntry) {
        self.sync_epoch();
        let new_bytes = local.as_ref().map_or(0, |h| h.as_table().byte_size());
        if new_bytes > MAX_TL_CACHE_BYTES {
            return;
        }
        #[expect(clippy::indexing_slicing, reason = "tl_idx masked to 0..TL_SLOTS")]
        let old_bytes = self.slots[tl_idx].bytes;
        self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        let mut probed = 0usize;
        while self.total_bytes.saturating_add(new_bytes) > MAX_TL_CACHE_BYTES && probed < TL_SLOTS {
            let victim = self.evict_cursor & (TL_SLOTS - 1);
            self.evict_cursor = self.evict_cursor.wrapping_add(1);
            probed = probed.saturating_add(1);
            if victim == tl_idx {
                continue;
            }
            #[expect(clippy::indexing_slicing, reason = "victim masked to 0..TL_SLOTS")]
            let vslot = &mut self.slots[victim];
            if vslot.bytes > 0 {
                self.total_bytes = self.total_bytes.saturating_sub(vslot.bytes);
                if self.last_key == vslot.key {
                    self.last_key = CacheKey::EMPTY;
                    self.last_entry = None;
                }
                vslot.key = CacheKey::EMPTY;
                vslot.entry = None;
                vslot.bytes = 0;
            }
        }
        if self.total_bytes.saturating_add(new_bytes) > MAX_TL_CACHE_BYTES {
            let epoch = self.epoch;
            self.clear_all(epoch);
        }
        self.total_bytes = self.total_bytes.saturating_add(new_bytes);
        self.last_key = key;
        self.last_entry = local.clone();
        #[expect(clippy::indexing_slicing, reason = "tl_idx masked to 0..TL_SLOTS")]
        {
            self.slots[tl_idx].key = key;
            self.slots[tl_idx].entry = local;
            self.slots[tl_idx].bytes = new_bytes;
        }
    }
}

thread_local! {
    static TL_BB_CACHE: RefCell<TlCache> = const { RefCell::new(TlCache::EMPTY) };
}

/// Returns a thread-local non-atomic handle to the [`BasicBlockTable`] for `code`, analyzing it
/// once per distinct deployed `code.hash` and `fork`. Initcodes (`hash == H256::zero()`) and tiny
/// contracts (`len < 8`) return `None` immediately.
#[inline]
pub fn get_or_compile(code: &Code, fork: Fork) -> Option<BasicBlockHandle> {
    if cfg!(target_os = "zkvm") {
        return None;
    }
    let len = code.len();
    if !(8..=MAX_QUICKENED_CODE_LEN).contains(&len) || code.hash.is_zero() {
        return None;
    }
    let key = CacheKey {
        hash: code.hash,
        fork,
    };
    let (set_idx, tl_idx) = cache_indices(&key.hash);

    if let Some(hit) = TL_BB_CACHE.with(|tl| {
        let mut cache = tl.borrow_mut();
        cache.sync_epoch();
        if cache.last_key == key {
            return Some(cache.last_entry.clone());
        }
        #[expect(clippy::indexing_slicing, reason = "tl_idx masked to 0..TL_SLOTS")]
        let slot = &cache.slots[tl_idx];
        if slot.key == key {
            let found = slot.entry.clone();
            cache.last_key = key;
            cache.last_entry = found.clone();
            return Some(found);
        }
        None
    }) {
        return hit.filter(|h| h.as_table().code_len() == len);
    }

    #[expect(clippy::indexing_slicing, reason = "set_idx masked to 0..GLOBAL_SETS")]
    let set = &GLOBAL_BB_CACHE[set_idx];
    let (shared, admitted): (SharedEntry, bool) = {
        if let Ok(guard) = set.read()
            && let Some(existing) = guard.get(&key)
        {
            (existing, true)
        } else {
            let compiled = BasicBlockTable::analyze_padded_with_jumpdests(
                code.dispatch_buf(),
                len,
                code.jumpdests(),
            )
            .map(Arc::new);
            let needed = entry_bytes(&compiled);
            let mut pre_reserved = evict_cross_set_for_budget(needed, set_idx);
            if !pre_reserved {
                let new_epoch = TL_CACHE_EPOCH
                    .fetch_add(1, Ordering::Relaxed)
                    .wrapping_add(1);
                TL_BB_CACHE.with(|tl| tl.borrow_mut().clear_all(new_epoch));
                pre_reserved = try_reserve_global_bytes(needed);
            }
            if let Ok(mut guard) = set.write() {
                guard.insert_or_get(key, compiled, pre_reserved)
            } else {
                if pre_reserved {
                    release_global_bytes(needed);
                }
                (None, false)
            }
        }
    };

    if !admitted {
        return None;
    }

    let local = shared
        .filter(|t| t.code_len() == len)
        .map(BasicBlockHandle::from_arc);
    TL_BB_CACHE.with(|tl| {
        tl.borrow_mut().insert(tl_idx, key, local.clone());
    });

    local
}

/// Returns whether `code_hash` currently has a compiled [`BasicBlockTable`] resident in the
/// global cache, for any fork (exposed for cross-feature soundness harnesses verifying BB-IR
/// compilation ran).
pub fn is_cached_compiled(code_hash: H256) -> bool {
    if code_hash.is_zero() {
        return false;
    }
    let (set_idx, _) = cache_indices(&code_hash);
    #[expect(clippy::indexing_slicing, reason = "set_idx masked to 0..GLOBAL_SETS")]
    let set = &GLOBAL_BB_CACHE[set_idx];
    set.read().ok().is_some_and(|guard| {
        guard
            .slots
            .iter()
            .any(|slot| slot.key.hash == code_hash && slot.entry.is_some())
    })
}

/// Sentinel opcode written into a quickened copy of `dispatch_buf` at the start PC of each
/// compiled basic block. Real bytecode occurrences of [`FUSED_BLOCK_SENTINEL`] at an instruction
/// boundary are rewritten to [`QUICKENED_ESCAPE_SENTINEL`] so they always fall through to
/// canonical `opcode_table[raw_op]`.
pub const FUSED_BLOCK_SENTINEL: u8 = 0xEE;
/// Unassigned escape byte used in `quickened` wherever raw bytecode contained `0xEE`
/// at an instruction boundary; routes through canonical fallback reading `Code::dispatch_buf()`.
pub const QUICKENED_ESCAPE_SENTINEL: u8 = 0xEF;

#[inline(always)]
const fn is_quickened_sentinel(op: u8) -> bool {
    op == FUSED_BLOCK_SENTINEL
}

/// Block terminator tags stored in [`BasicBlockMeta::term_kind`].
pub(crate) const TERM_FALLTHROUGH: u8 = 0;
pub(crate) const TERM_STATIC_JUMP: u8 = 1;
pub(crate) const TERM_STATIC_JUMPI: u8 = 2;
pub(crate) const TERM_STATIC_JUMPI_INV: u8 = 3;
pub(crate) const TERM_EQ_JUMPI: u8 = 4;
pub(crate) const TERM_EQ_JUMPI_INV: u8 = 5;
pub(crate) const TERM_LT_JUMPI: u8 = 6;
pub(crate) const TERM_LT_JUMPI_INV: u8 = 7;
pub(crate) const TERM_GT_JUMPI: u8 = 8;
pub(crate) const TERM_GT_JUMPI_INV: u8 = 9;
pub(crate) const TERM_EQ_IMM_JUMPI: u8 = 10;
pub(crate) const TERM_EQ_IMM_JUMPI_INV: u8 = 11;
pub(crate) const TERM_LT_IMM_JUMPI: u8 = 12;
pub(crate) const TERM_LT_IMM_JUMPI_INV: u8 = 13;
pub(crate) const TERM_GT_IMM_JUMPI: u8 = 14;
pub(crate) const TERM_GT_IMM_JUMPI_INV: u8 = 15;
pub(crate) const TERM_REV_LT_IMM_JUMPI: u8 = 16;
pub(crate) const TERM_REV_LT_IMM_JUMPI_INV: u8 = 17;
pub(crate) const TERM_REV_GT_IMM_JUMPI: u8 = 18;
pub(crate) const TERM_REV_GT_IMM_JUMPI_INV: u8 = 19;

/// Pre-decoded micro-op kind for compiled basic blocks.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MicroOpKind {
    // Constants & Stack
    PushU64 = 0,
    PushConst = 1,
    Push2U64 = 2,
    PopN = 3,
    Dup = 4,
    Swap = 5,
    Swap1Pop = 6,
    Swap2Pop = 7,
    Swap2Swap1 = 8,
    Dup2Swap1 = 9,

    // Binary stack ALU / bitwise / cmp / shift
    Add = 10,
    Mul = 11,
    Sub = 12,
    Div = 13,
    Mod = 14,
    Lt = 15,
    Gt = 16,
    Slt = 17,
    Sgt = 18,
    Eq = 19,
    And = 20,
    Or = 21,
    Xor = 22,
    Byte = 23,
    Shl = 24,
    Shr = 25,
    Sar = 26,

    // Unary
    IsZero = 27,
    Not = 28,

    // Immediate-folded ALU / bitwise / cmp / shift (zero stack push/pop!)
    AddImm = 29,
    AddConst = 30,
    SubImm = 31,
    RevSubImm = 32,
    MulImm = 33,
    AndImm = 34,
    AndConst = 35,
    OrImm = 36,
    OrConst = 37,
    XorImm = 38,
    XorConst = 39,
    EqImm = 40,
    EqConst = 41,
    LtImm = 42,
    GtImm = 43,
    RevLtImm = 44,
    RevGtImm = 45,
    ShlImm = 46,
    ShrImm = 47,
    SarImm = 48,
    ByteImm = 49,
    PopPushZero = 50,

    // Fused DUP + binary (zero stack push/pop!)
    DupAdd = 51,
    DupSub = 52,
    DupAnd = 53,
    DupEq = 54,

    // Frame & block env pushes
    Address = 55,
    Origin = 56,
    Caller = 57,
    CallValue = 58,
    CalldataSize = 59,
    CodeSize = 60,
    GasPrice = 61,
    ReturnDataSize = 62,
    Number = 63,
    ChainId = 64,
    BaseFee = 65,
    Pc = 66,
    MSize = 67,

    // Calldata & fast-path memory
    CalldataLoad = 68,
    CalldataLoadImm = 69,
    CalldataSelector = 70,
    Mload = 71,
    MloadImm = 72,
    Mstore = 73,
    MstoreImm = 74,
}

/// Compact 16-byte pre-decoded micro-op.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MicroOp {
    pub(crate) kind: MicroOpKind,
    /// Depth, shift amount, pop count, or byte index.
    pub(crate) aux: u8,
    /// Constant pool index (`*Const`) or `op_pc - start_pc` (for memory/calldata bailouts).
    pub(crate) aux2: u16,
    /// Gas spent strictly BEFORE this op (`Mload`/`Mstore`/`CalldataLoad` bailouts).
    pub(crate) aux3: u32,
    /// Inline 64-bit immediate, packed `(u32, u32)` pair (`Push2U64`), or `op_pc` (`Pc`).
    pub(crate) imm: u64,
}

const _: () = {
    assert!(core::mem::size_of::<MicroOp>() == 16);
};

impl MicroOp {
    #[inline(always)]
    const fn simple(kind: MicroOpKind) -> Self {
        Self {
            kind,
            aux: 0,
            aux2: 0,
            aux3: 0,
            imm: 0,
        }
    }

    #[inline(always)]
    const fn with_aux(kind: MicroOpKind, aux: u8) -> Self {
        Self {
            kind,
            aux,
            aux2: 0,
            aux3: 0,
            imm: 0,
        }
    }

    #[inline(always)]
    const fn with_imm(kind: MicroOpKind, imm: u64) -> Self {
        Self {
            kind,
            aux: 0,
            aux2: 0,
            aux3: 0,
            imm,
        }
    }

    #[inline(always)]
    const fn with_const(kind: MicroOpKind, const_idx: u16) -> Self {
        Self {
            kind,
            aux: 0,
            aux2: const_idx,
            aux3: 0,
            imm: 0,
        }
    }

    #[inline(always)]
    const fn mem(kind: MicroOpKind, op_pc_off: u16, gas_before_op: u32, imm: u64) -> Self {
        Self {
            kind,
            aux: 0,
            aux2: op_pc_off,
            aux3: gas_before_op,
            imm,
        }
    }
}

/// Precomputed gas, stack envelope, compiled micro-op slice, and terminator for a single fused
/// basic block `[start_pc .. end_pc)`. Exactly 32 bytes (2 blocks per 64-byte cache line).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BasicBlockMeta {
    /// Exclusive end program counter (may exceed logical `bytecode_len` if ending with a
    /// truncated `PUSHn` whose immediate extends into the trailing zero padding).
    pub end_pc: u32,
    /// Start index into `BasicBlockTable::ops`.
    pub(crate) op_start: u32,
    /// Pre-validated target `JUMPDEST` PC for jump terminators (`0` for fallthrough).
    pub(crate) term_target_pc: u32,
    /// Number of compiled micro-ops in `ops[op_start .. op_start + op_len]`.
    pub(crate) op_len: u16,
    /// Total static gas required at entry (`body_gas + term_gas + (1 if jump terminator)`).
    pub gas: u16,
    /// Gas spent by the body micro-ops (everything strictly before the terminator).
    pub(crate) body_gas: u16,
    /// `term_start_pc - start_pc` (for exact pre-jump checkpointing on `CANCEL_ATOMIC`).
    pub(crate) term_pc_off: u16,
    /// Minimum stack depth required at `start_pc` so no opcode in the block can underflow.
    pub min_stack: u8,
    /// Maximum positive stack depth increase above entry depth reached anywhere in the block.
    pub max_growth: u8,
    /// Terminator kind (`TERM_*`).
    pub(crate) term_kind: u8,
    /// Gas cost of terminator ops strictly BEFORE landing `JUMPDEST`.
    pub(crate) term_gas: u8,
    /// Immediate operand for `TERM_*_IMM_JUMPI`.
    pub(crate) term_imm: u64,
}

const _: () = {
    assert!(core::mem::size_of::<BasicBlockMeta>() == 32);
};

/// Compact per-bytecode lookup table of compiled basic blocks, micro-ops, constant pool,
/// and quickened dispatch buffer.
#[derive(Debug)]
pub struct BasicBlockTable {
    /// Quickened copy of `Code::dispatch_buf()` (same length including `BYTECODE_PADDING` zeros)
    /// where `quickened[start_pc] = FUSED_BLOCK_SENTINEL` (`0xEE`) for compiled basic blocks and
    /// `QUICKENED_ESCAPE_SENTINEL` (`0xEF`) where raw bytecode collided with `0xEE`.
    quickened: Box<[u8]>,
    /// `index[pc]` is `0` if `pc` does not start a compiled block, or `1 + idx` into `blocks`.
    index: Box<[u16]>,
    blocks: Box<[BasicBlockMeta]>,
    ops: Box<[MicroOp]>,
    consts: Box<[U256]>,
    tracked_bytes: AtomicUsize,
}

impl Clone for BasicBlockTable {
    fn clone(&self) -> Self {
        Self {
            quickened: self.quickened.clone(),
            index: self.index.clone(),
            blocks: self.blocks.clone(),
            ops: self.ops.clone(),
            consts: self.consts.clone(),
            tracked_bytes: AtomicUsize::new(0),
        }
    }
}

impl Drop for BasicBlockTable {
    fn drop(&mut self) {
        let bytes = *self.tracked_bytes.get_mut();
        if bytes > 0 {
            release_global_bytes(bytes);
        }
    }
}

/// Maximum number of EVM opcodes fused into a single compiled basic block.
const MAX_BLOCK_OPS: usize = 64;
const MAX_BLOCK_GAS: u32 = 60_000;
const MAX_STACK_BOUND: i32 = 250;
/// Minimum raw EVM opcodes required to form a compiled basic block.
const MIN_BLOCK_OPS: usize = 3;
/// Enable safe fast-path `MLOAD`/`MSTORE` inside compiled basic blocks.
const ENABLE_BLOCK_MEM_OPS: bool = true;
/// Enable `CALLDATALOAD` inside compiled basic blocks.
const ENABLE_BLOCK_CALLDATALOAD: bool = true;
/// Enable pre-validated static jump/branch terminators inside compiled basic blocks.
const ENABLE_BLOCK_TERMINATORS: bool = true;

#[inline(always)]
fn is_valid_jumpdest_checked(code: &[u8], jumpdests: &[u8], dest: usize) -> bool {
    dest < code.len()
        && code.get(dest).copied() == Some(0x5B)
        && jumpdests
            .get(dest >> 3)
            .is_some_and(|&byte| (byte & (1u8 << (dest & 7))) != 0)
}

/// Returns `(gas_cost, required_stack_depth, net_stack_delta, pc_step)` for opcodes that are
/// pure (or fast-path in-bounds memory/calldata) with fork-invariant static gas on all forks
/// `>= Shanghai`.
#[inline(always)]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "matched opcode ranges guarantee no underflow or overflow"
)]
fn classify_block_op(op: u8) -> Option<(u16, i32, i32, usize)> {
    match op {
        // POP
        0x50 => Some((2, 1, -1, 1)),
        // PUSH0 (Shanghai+)
        0x5F => Some((2, 0, 1, 1)),
        // PUSH1..=PUSH32
        0x60..=0x7F => Some((3, 0, 1, 1 + usize::from(op - 0x5F))),
        // DUP1..=DUP16
        0x80..=0x8F => Some((3, i32::from(op - 0x7F), 1, 1)),
        // SWAP1..=SWAP16
        0x90..=0x9F => Some((3, i32::from(op - 0x8F) + 1, 0, 1)),
        // VeryLow (3 gas) binary ALU / comparison / bitwise / shift ops
        0x01 | 0x03 | 0x10..=0x14 | 0x16..=0x18 | 0x1A..=0x1D => Some((3, 2, -1, 1)),
        // VeryLow (3 gas) unary ops: ISZERO, NOT
        0x15 | 0x19 => Some((3, 1, 0, 1)),
        // Low (5 gas) binary: MUL, DIV, MOD
        0x02 | 0x04 | 0x06 => Some((5, 2, -1, 1)),
        // Base (2 gas) pure frame/env pushes (zero observer dependencies):
        // ADDRESS, ORIGIN, CALLER, CALLVALUE, CALLDATASIZE, CODESIZE, GASPRICE,
        // RETURNDATASIZE, NUMBER, CHAINID, BASEFEE, PC, MSIZE
        0x30 | 0x32 | 0x33 | 0x34 | 0x36 | 0x38 | 0x3A | 0x3D | 0x43 | 0x46 | 0x48 | 0x58
        | 0x59 => Some((2, 0, 1, 1)),
        // CALLDATALOAD (3 gas, static, req 1, delta 0)
        0x35 if ENABLE_BLOCK_CALLDATALOAD => Some((3, 1, 0, 1)),
        // MLOAD (3 gas in-bounds fast path, req 1, delta 0)
        0x51 if ENABLE_BLOCK_MEM_OPS => Some((3, 1, 0, 1)),
        // MSTORE (3 gas in-bounds fast path, req 2, delta -2)
        0x52 if ENABLE_BLOCK_MEM_OPS => Some((3, 2, -2, 1)),
        _ => None,
    }
}

/// Checks whether `padded[pc..]` starts a valid static `PUSH1/PUSH2 <dest>; JUMP/JUMPI`.
/// Returns `Some((is_jumpi, dest, step, push_gas, jump_gas))`.
#[inline(always)]
#[expect(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "padded has BYTECODE_PADDING >= 33 trailing bytes past len"
)]
fn match_static_jump(
    code: &[u8],
    padded: &[u8],
    jumpdests: &[u8],
    pc: usize,
) -> Option<(bool, usize, usize, u16)> {
    let op = padded[pc];
    let (dest, next_op, step) = match op {
        0x60 => (usize::from(padded[pc + 1]), padded[pc + 2], 3usize),
        0x61 => (
            (usize::from(padded[pc + 1]) << 8) | usize::from(padded[pc + 2]),
            padded[pc + 3],
            4usize,
        ),
        _ => return None,
    };
    if !is_valid_jumpdest_checked(code, jumpdests, dest) {
        return None;
    }
    match next_op {
        0x56 => Some((false, dest, step, 11)), // PUSH(3) + JUMP(8)
        0x57 => Some((true, dest, step, 13)),  // PUSH(3) + JUMPI(10)
        _ => None,
    }
}

/// Deduplication lookback window for [`intern_const`].
const CONST_DEDUP_WINDOW: usize = 8;

/// Inserts `val` into `consts`, deduplicating against the most recent [`CONST_DEDUP_WINDOW`]
/// constants in `O(1)` time. Returns `None` if the constant pool has reached `u16::MAX` entries.
#[inline]
fn intern_const(consts: &mut Vec<U256>, val: U256) -> Option<u16> {
    let start = consts.len().saturating_sub(CONST_DEDUP_WINDOW);
    for (rel, &existing) in consts.get(start..)?.iter().enumerate() {
        if existing == val {
            return u16::try_from(start.saturating_add(rel)).ok();
        }
    }
    let idx = u16::try_from(consts.len()).ok()?;
    consts.push(val);
    Some(idx)
}

#[inline(always)]
fn u256_fits_u64(v: &U256) -> Option<u64> {
    if (v.0[1] | v.0[2] | v.0[3]) == 0 {
        Some(v.0[0])
    } else {
        None
    }
}

#[inline(always)]
fn eval_const_from_op(op: &MicroOp, consts: &[U256]) -> Option<U256> {
    match op.kind {
        MicroOpKind::PushU64 => Some(U256([op.imm, 0, 0, 0])),
        MicroOpKind::PushConst => consts.get(usize::from(op.aux2)).copied(),
        _ => None,
    }
}

/// Builds a `PushU64` or `PushConst` micro-op, interning into `consts` before any caller mutates
/// `block_ops` / `op_origins`.
#[inline(always)]
fn prepare_const_micro_op(consts: &mut Vec<U256>, val: U256) -> Option<MicroOp> {
    if let Some(v) = u256_fits_u64(&val) {
        Some(MicroOp::with_imm(MicroOpKind::PushU64, v))
    } else {
        intern_const(consts, val).map(|idx| MicroOp::with_const(MicroOpKind::PushConst, idx))
    }
}

#[inline(always)]
fn push_const_micro_op(
    block_ops: &mut Vec<MicroOp>,
    op_origins: &mut Vec<(u16, u32)>,
    consts: &mut Vec<U256>,
    val: U256,
    origin: (u16, u32),
) -> bool {
    if let Some(mop) = prepare_const_micro_op(consts, val) {
        block_ops.push(mop);
        op_origins.push(origin);
        true
    } else {
        false
    }
}

/// Evaluates a pure binary EVM opcode on two compile-time constants `(top = a, second = b)`.
#[inline]
fn eval_const_binop(op: u8, a: U256, b: U256) -> Option<U256> {
    let res = match op {
        0x01 => a.overflowing_add(b).0,
        0x02 => {
            #[cfg(not(feature = "perf_opcode_timings"))]
            {
                wrapping_mul(&a, &b)
            }
            #[cfg(feature = "perf_opcode_timings")]
            {
                a.overflowing_mul(b).0
            }
        }
        0x03 => a.overflowing_sub(b).0,
        0x04 => ethrex_crypto::u256_div::div(a, b),
        0x06 => ethrex_crypto::u256_div::rem(a, b),
        0x10 => U256([u64::from(a < b), 0, 0, 0]),
        0x11 => U256([u64::from(a > b), 0, 0, 0]),
        0x12 => {
            let r = match (a.bit(255), b.bit(255)) {
                (false, true) => 0u64,
                (true, false) => 1u64,
                _ => u64::from(a < b),
            };
            U256([r, 0, 0, 0])
        }
        0x13 => {
            let r = match (a.bit(255), b.bit(255)) {
                (false, true) => 1u64,
                (true, false) => 0u64,
                _ => u64::from(a > b),
            };
            U256([r, 0, 0, 0])
        }
        0x14 => U256([u64::from(a == b), 0, 0, 0]),
        0x16 => a & b,
        0x17 => a | b,
        0x18 => a ^ b,
        0x1A => {
            let byte_val: u64 = if (a.0[1] | a.0[2] | a.0[3]) == 0 && a.0[0] < 32 {
                #[expect(clippy::as_conversions, reason = "a.0[0] < 32")]
                let idx = a.0[0] as usize;
                let le_byte = 31usize.saturating_sub(idx);
                #[expect(
                    clippy::indexing_slicing,
                    reason = "le_byte <= 31 so le_byte >> 3 <= 3"
                )]
                let limb = b.0[le_byte >> 3];
                (limb >> ((le_byte & 7) << 3)) & 0xff
            } else {
                0
            };
            U256([byte_val, 0, 0, 0])
        }
        0x1B => match u8::try_from(a) {
            Ok(s) => {
                #[cfg(not(feature = "perf_opcode_timings"))]
                {
                    shift_left(&b, s)
                }
                #[cfg(feature = "perf_opcode_timings")]
                #[expect(clippy::arithmetic_side_effects, reason = "s <= 255 fits shift width")]
                {
                    b << usize::from(s)
                }
            }
            Err(_) => U256::zero(),
        },
        0x1C => match u8::try_from(a) {
            Ok(s) => {
                #[cfg(not(feature = "perf_opcode_timings"))]
                {
                    shift_right(&b, s, 0)
                }
                #[cfg(feature = "perf_opcode_timings")]
                #[expect(clippy::arithmetic_side_effects, reason = "s <= 255 fits shift width")]
                {
                    b >> usize::from(s)
                }
            }
            Err(_) => U256::zero(),
        },
        0x1D => {
            let fill = 0u64.wrapping_sub(b.0[3] >> 63);
            match u8::try_from(a) {
                Ok(s) => {
                    #[cfg(not(feature = "perf_opcode_timings"))]
                    {
                        shift_right(&b, s, fill)
                    }
                    #[cfg(feature = "perf_opcode_timings")]
                    {
                        let _ = (s, fill);
                        return None;
                    }
                }
                Err(_) => U256([fill; 4]),
            }
        }
        _ => return None,
    };
    Some(res)
}

/// Emits one EVM opcode into `block_ops` / `op_origins` with `O(1)` tail peephole & constant
/// folding. Returns `false` only if `consts` overflowed `u16::MAX` (caller ends the block).
#[expect(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::too_many_arguments,
    reason = "cur_pc bounded by padded len and tail indices checked against block_ops.len()"
)]
fn emit_block_op(
    padded: &[u8],
    start_pc: usize,
    cur_pc: usize,
    op: u8,
    gas_before: u32,
    block_ops: &mut Vec<MicroOp>,
    op_origins: &mut Vec<(u16, u32)>,
    consts: &mut Vec<U256>,
) -> bool {
    let pc_off = u16::try_from(cur_pc - start_pc).unwrap_or(u16::MAX);
    let origin = (pc_off, gas_before);

    match op {
        // PUSH0
        0x5F => {
            block_ops.push(MicroOp::with_imm(MicroOpKind::PushU64, 0));
            op_origins.push(origin);
            true
        }
        // PUSH1..=PUSH32
        0x60..=0x7F => {
            let n = usize::from(op - 0x5F);
            let imm_bytes = &padded[cur_pc + 1..cur_pc + 1 + n];
            if n <= 8 {
                let mut tmp = [0u8; 8];
                tmp[8 - n..].copy_from_slice(imm_bytes);
                block_ops.push(MicroOp::with_imm(
                    MicroOpKind::PushU64,
                    u64::from_be_bytes(tmp),
                ));
                op_origins.push(origin);
                true
            } else {
                let val = U256::from_big_endian(imm_bytes);
                push_const_micro_op(block_ops, op_origins, consts, val, origin)
            }
        }
        // POP
        0x50 => {
            if let Some(last) = block_ops.last_mut() {
                match last.kind {
                    // Dead pure push or dup followed by POP -> eliminate!
                    MicroOpKind::PushU64
                    | MicroOpKind::PushConst
                    | MicroOpKind::Dup
                    | MicroOpKind::Address
                    | MicroOpKind::Origin
                    | MicroOpKind::Caller
                    | MicroOpKind::CallValue
                    | MicroOpKind::CalldataSize
                    | MicroOpKind::CodeSize
                    | MicroOpKind::GasPrice
                    | MicroOpKind::ReturnDataSize
                    | MicroOpKind::Number
                    | MicroOpKind::ChainId
                    | MicroOpKind::BaseFee
                    | MicroOpKind::Pc
                    | MicroOpKind::MSize => {
                        block_ops.pop();
                        op_origins.pop();
                        return true;
                    }
                    MicroOpKind::PopN if last.aux < u8::MAX => {
                        last.aux += 1;
                        return true;
                    }
                    MicroOpKind::Swap if last.aux == 1 => {
                        last.kind = MicroOpKind::Swap1Pop;
                        last.aux = 0;
                        return true;
                    }
                    MicroOpKind::Swap if last.aux == 2 => {
                        last.kind = MicroOpKind::Swap2Pop;
                        last.aux = 0;
                        return true;
                    }
                    _ => {}
                }
            }
            block_ops.push(MicroOp::with_aux(MicroOpKind::PopN, 1));
            op_origins.push(origin);
            true
        }
        // DUP1..=DUP16
        0x80..=0x8F => {
            let depth = op - 0x80;
            if depth == 0
                && let Some(last) = block_ops.last().copied()
                && matches!(last.kind, MicroOpKind::PushU64 | MicroOpKind::PushConst)
            {
                block_ops.push(last);
                op_origins.push(origin);
                return true;
            }
            block_ops.push(MicroOp::with_aux(MicroOpKind::Dup, depth));
            op_origins.push(origin);
            true
        }
        // SWAP1..=SWAP16
        0x90..=0x9F => {
            let depth = op - 0x8F; // 1..=16
            if let Some(last) = block_ops.last_mut() {
                // SWAPk + SWAPk = no-op!
                if last.kind == MicroOpKind::Swap && last.aux == depth {
                    block_ops.pop();
                    op_origins.pop();
                    return true;
                }
                if depth == 1 {
                    // DUP2 + SWAP1
                    if last.kind == MicroOpKind::Dup && last.aux == 1 {
                        last.kind = MicroOpKind::Dup2Swap1;
                        last.aux = 0;
                        return true;
                    }
                    // SWAP2 + SWAP1
                    if last.kind == MicroOpKind::Swap && last.aux == 2 {
                        last.kind = MicroOpKind::Swap2Swap1;
                        last.aux = 0;
                        return true;
                    }
                    // Two consecutive constants + SWAP1 -> just swap them at compile time!
                    let n = block_ops.len();
                    if n >= 2
                        && matches!(
                            block_ops[n - 1].kind,
                            MicroOpKind::PushU64 | MicroOpKind::PushConst
                        )
                        && matches!(
                            block_ops[n - 2].kind,
                            MicroOpKind::PushU64 | MicroOpKind::PushConst
                        )
                    {
                        block_ops.swap(n - 1, n - 2);
                        let orig = op_origins[n - 2];
                        op_origins[n - 1] = orig;
                        return true;
                    }
                }
            }
            block_ops.push(MicroOp::with_aux(MicroOpKind::Swap, depth));
            op_origins.push(origin);
            true
        }
        // ISZERO / NOT (unary)
        0x15 | 0x19 => {
            if let Some(last) = block_ops.last().copied()
                && let Some(c) = eval_const_from_op(&last, consts)
            {
                let folded = if op == 0x15 {
                    U256([u64::from(c.is_zero()), 0, 0, 0])
                } else {
                    !c
                };
                let Some(mop) = prepare_const_micro_op(consts, folded) else {
                    return false;
                };
                block_ops.pop();
                let orig = op_origins.pop().unwrap_or(origin);
                block_ops.push(mop);
                op_origins.push(orig);
                return true;
            }
            // NOT + NOT = identity
            if op == 0x19 && block_ops.last().is_some_and(|m| m.kind == MicroOpKind::Not) {
                block_ops.pop();
                op_origins.pop();
                return true;
            }
            block_ops.push(MicroOp::simple(if op == 0x15 {
                MicroOpKind::IsZero
            } else {
                MicroOpKind::Not
            }));
            op_origins.push(origin);
            true
        }
        // Binary ALU / comparison / bitwise / shift ops
        0x01..=0x04 | 0x06 | 0x10..=0x14 | 0x16..=0x18 | 0x1A..=0x1D => {
            let n = block_ops.len();
            // 1) Constant-Constant folding: [Push(b), Push(a)] + binop -> Push(eval(a, b))
            if n >= 2
                && let Some(a) = eval_const_from_op(&block_ops[n - 1], consts)
                && let Some(b) = eval_const_from_op(&block_ops[n - 2], consts)
                && let Some(folded) = eval_const_binop(op, a, b)
            {
                let Some(mop) = prepare_const_micro_op(consts, folded) else {
                    return false;
                };
                block_ops.truncate(n - 2);
                let orig = op_origins[n - 2];
                op_origins.truncate(n - 2);
                block_ops.push(mop);
                op_origins.push(orig);
                return true;
            }

            // 2) Reversed immediate fusion: [PushU64(c), Swap(1)] + SUB/LT/GT/comm-op
            if n >= 2
                && block_ops[n - 1].kind == MicroOpKind::Swap
                && block_ops[n - 1].aux == 1
                && block_ops[n - 2].kind == MicroOpKind::PushU64
            {
                let c = block_ops[n - 2].imm;
                let fused_kind = match op {
                    0x01 => Some(MicroOpKind::AddImm),
                    0x02 => Some(MicroOpKind::MulImm),
                    0x03 => Some(MicroOpKind::RevSubImm),
                    0x10 => Some(MicroOpKind::RevLtImm),
                    0x11 => Some(MicroOpKind::RevGtImm),
                    0x14 => Some(MicroOpKind::EqImm),
                    0x16 => Some(MicroOpKind::AndImm),
                    0x17 => Some(MicroOpKind::OrImm),
                    0x18 => Some(MicroOpKind::XorImm),
                    _ => None,
                };
                if let Some(kind) = fused_kind {
                    block_ops.truncate(n - 2);
                    let orig = op_origins[n - 2];
                    op_origins.truncate(n - 2);
                    block_ops.push(MicroOp::with_imm(kind, c));
                    op_origins.push(orig);
                    return true;
                }
            }

            // 3) Single immediate / constant fusion: [PushU64(c) | PushConst(idx)] + binop
            if n >= 1 {
                let last = block_ops[n - 1];
                if last.kind == MicroOpKind::PushU64 {
                    let c = last.imm;
                    // Special case: CALLDATALOAD + PUSH1 0xE0 + SHR -> CalldataSelector!
                    if op == 0x1C
                        && c == 0xE0
                        && n >= 2
                        && block_ops[n - 2].kind == MicroOpKind::CalldataLoadImm
                    {
                        block_ops.pop();
                        op_origins.pop();
                        block_ops[n - 2].kind = MicroOpKind::CalldataSelector;
                        return true;
                    }
                    let fused = match op {
                        0x01 => Some(MicroOp::with_imm(MicroOpKind::AddImm, c)),
                        0x02 => Some(MicroOp::with_imm(MicroOpKind::MulImm, c)),
                        0x03 => Some(MicroOp::with_imm(MicroOpKind::SubImm, c)),
                        0x10 => Some(MicroOp::with_imm(MicroOpKind::LtImm, c)),
                        0x11 => Some(MicroOp::with_imm(MicroOpKind::GtImm, c)),
                        0x14 => Some(MicroOp::with_imm(MicroOpKind::EqImm, c)),
                        0x16 => {
                            if c == 0 {
                                Some(MicroOp::simple(MicroOpKind::PopPushZero))
                            } else {
                                Some(MicroOp::with_imm(MicroOpKind::AndImm, c))
                            }
                        }
                        0x17 => Some(MicroOp::with_imm(MicroOpKind::OrImm, c)),
                        0x18 => Some(MicroOp::with_imm(MicroOpKind::XorImm, c)),
                        0x1A => {
                            if c < 32 {
                                #[expect(clippy::as_conversions, reason = "c < 32")]
                                Some(MicroOp::with_aux(MicroOpKind::ByteImm, c as u8))
                            } else {
                                Some(MicroOp::simple(MicroOpKind::PopPushZero))
                            }
                        }
                        0x1B => {
                            if c < 256 {
                                #[expect(clippy::as_conversions, reason = "c < 256")]
                                Some(MicroOp::with_aux(MicroOpKind::ShlImm, c as u8))
                            } else {
                                Some(MicroOp::simple(MicroOpKind::PopPushZero))
                            }
                        }
                        0x1C => {
                            if c < 256 {
                                #[expect(clippy::as_conversions, reason = "c < 256")]
                                Some(MicroOp::with_aux(MicroOpKind::ShrImm, c as u8))
                            } else {
                                Some(MicroOp::simple(MicroOpKind::PopPushZero))
                            }
                        }
                        0x1D if c < 256 =>
                        {
                            #[expect(clippy::as_conversions, reason = "c < 256")]
                            Some(MicroOp::with_aux(MicroOpKind::SarImm, c as u8))
                        }
                        _ => None,
                    };
                    if let Some(m) = fused {
                        block_ops[n - 1] = m;
                        return true;
                    }
                } else if last.kind == MicroOpKind::PushConst {
                    let idx = last.aux2;
                    let fused = match op {
                        0x01 => Some(MicroOp::with_const(MicroOpKind::AddConst, idx)),
                        0x14 => Some(MicroOp::with_const(MicroOpKind::EqConst, idx)),
                        0x16 => Some(MicroOp::with_const(MicroOpKind::AndConst, idx)),
                        0x17 => Some(MicroOp::with_const(MicroOpKind::OrConst, idx)),
                        0x18 => Some(MicroOp::with_const(MicroOpKind::XorConst, idx)),
                        _ => None,
                    };
                    if let Some(m) = fused {
                        block_ops[n - 1] = m;
                        return true;
                    }
                } else if last.kind == MicroOpKind::Dup {
                    let depth = last.aux;
                    let fused = match op {
                        0x01 => Some(MicroOp::with_aux(MicroOpKind::DupAdd, depth)),
                        0x03 => {
                            if depth == 0 {
                                Some(MicroOp::simple(MicroOpKind::PopPushZero))
                            } else {
                                Some(MicroOp::with_aux(MicroOpKind::DupSub, depth))
                            }
                        }
                        0x14 => Some(MicroOp::with_aux(MicroOpKind::DupEq, depth)),
                        0x16 => Some(MicroOp::with_aux(MicroOpKind::DupAnd, depth)),
                        0x18 if depth == 0 => Some(MicroOp::simple(MicroOpKind::PopPushZero)),
                        _ => None,
                    };
                    if let Some(m) = fused {
                        block_ops[n - 1] = m;
                        return true;
                    }
                }
            }

            let kind = match op {
                0x01 => MicroOpKind::Add,
                0x02 => MicroOpKind::Mul,
                0x03 => MicroOpKind::Sub,
                0x04 => MicroOpKind::Div,
                0x06 => MicroOpKind::Mod,
                0x10 => MicroOpKind::Lt,
                0x11 => MicroOpKind::Gt,
                0x12 => MicroOpKind::Slt,
                0x13 => MicroOpKind::Sgt,
                0x14 => MicroOpKind::Eq,
                0x16 => MicroOpKind::And,
                0x17 => MicroOpKind::Or,
                0x18 => MicroOpKind::Xor,
                0x1A => MicroOpKind::Byte,
                0x1B => MicroOpKind::Shl,
                0x1C => MicroOpKind::Shr,
                0x1D => MicroOpKind::Sar,
                _ => unreachable!("matched binary opcode range"),
            };
            block_ops.push(MicroOp::simple(kind));
            op_origins.push(origin);
            true
        }
        // Env / frame metadata pushes
        0x30 => {
            block_ops.push(MicroOp::simple(MicroOpKind::Address));
            op_origins.push(origin);
            true
        }
        0x32 => {
            block_ops.push(MicroOp::simple(MicroOpKind::Origin));
            op_origins.push(origin);
            true
        }
        0x33 => {
            block_ops.push(MicroOp::simple(MicroOpKind::Caller));
            op_origins.push(origin);
            true
        }
        0x34 => {
            block_ops.push(MicroOp::simple(MicroOpKind::CallValue));
            op_origins.push(origin);
            true
        }
        0x36 => {
            block_ops.push(MicroOp::simple(MicroOpKind::CalldataSize));
            op_origins.push(origin);
            true
        }
        0x38 => {
            block_ops.push(MicroOp::simple(MicroOpKind::CodeSize));
            op_origins.push(origin);
            true
        }
        0x3A => {
            block_ops.push(MicroOp::simple(MicroOpKind::GasPrice));
            op_origins.push(origin);
            true
        }
        0x3D => {
            block_ops.push(MicroOp::simple(MicroOpKind::ReturnDataSize));
            op_origins.push(origin);
            true
        }
        0x43 => {
            block_ops.push(MicroOp::simple(MicroOpKind::Number));
            op_origins.push(origin);
            true
        }
        0x46 => {
            block_ops.push(MicroOp::simple(MicroOpKind::ChainId));
            op_origins.push(origin);
            true
        }
        0x48 => {
            block_ops.push(MicroOp::simple(MicroOpKind::BaseFee));
            op_origins.push(origin);
            true
        }
        0x58 => {
            block_ops.push(MicroOp::with_imm(
                MicroOpKind::Pc,
                u64::try_from(cur_pc).unwrap_or(0),
            ));
            op_origins.push(origin);
            true
        }
        0x59 => {
            block_ops.push(MicroOp::simple(MicroOpKind::MSize));
            op_origins.push(origin);
            true
        }
        // CALLDATALOAD
        0x35 => {
            if let Some(last) = block_ops.last()
                && last.kind == MicroOpKind::PushU64
                && last.imm <= u64::from(u32::MAX)
            {
                let off = last.imm;
                block_ops.pop();
                op_origins.pop();
                block_ops.push(MicroOp::mem(
                    MicroOpKind::CalldataLoadImm,
                    pc_off,
                    gas_before,
                    off,
                ));
                op_origins.push(origin);
                return true;
            }
            block_ops.push(MicroOp::mem(
                MicroOpKind::CalldataLoad,
                pc_off,
                gas_before,
                0,
            ));
            op_origins.push(origin);
            true
        }
        // MLOAD
        0x51 => {
            if let Some(last) = block_ops.last()
                && last.kind == MicroOpKind::PushU64
                && last.imm <= u64::from(u32::MAX)
            {
                let off = last.imm;
                block_ops.pop();
                op_origins.pop();
                block_ops.push(MicroOp::mem(MicroOpKind::MloadImm, pc_off, gas_before, off));
                op_origins.push(origin);
                return true;
            }
            block_ops.push(MicroOp::mem(MicroOpKind::Mload, pc_off, gas_before, 0));
            op_origins.push(origin);
            true
        }
        // MSTORE
        0x52 => {
            if let Some(last) = block_ops.last()
                && last.kind == MicroOpKind::PushU64
                && last.imm <= u64::from(u32::MAX)
            {
                let off = last.imm;
                block_ops.pop();
                op_origins.pop();
                block_ops.push(MicroOp::mem(
                    MicroOpKind::MstoreImm,
                    pc_off,
                    gas_before,
                    off,
                ));
                op_origins.push(origin);
                return true;
            }
            block_ops.push(MicroOp::mem(MicroOpKind::Mstore, pc_off, gas_before, 0));
            op_origins.push(origin);
            true
        }
        _ => unreachable!("unexpected opcode {op:#x} in emit_block_op"),
    }
}

/// Fuses consecutive `PushU64(a); PushU64(b)` pairs where both fit in `u32` into `Push2U64`.
#[expect(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "loop index i + 1 explicitly bounded by block_ops.len()"
)]
fn pack_push_pairs(block_ops: &mut Vec<MicroOp>) {
    let len = block_ops.len();
    if len < 2 {
        return;
    }
    let mut read = 0usize;
    let mut write = 0usize;
    while read < len {
        if read + 1 < len
            && block_ops[read].kind == MicroOpKind::PushU64
            && block_ops[read + 1].kind == MicroOpKind::PushU64
            && block_ops[read].imm <= u64::from(u32::MAX)
            && block_ops[read + 1].imm <= u64::from(u32::MAX)
        {
            let a = block_ops[read].imm;
            let b = block_ops[read + 1].imm;
            block_ops[write] = MicroOp::with_imm(MicroOpKind::Push2U64, a | (b << 32));
            read += 2;
            write += 1;
        } else {
            block_ops[write] = block_ops[read];
            read += 1;
            write += 1;
        }
    }
    block_ops.truncate(write);
}

impl BasicBlockTable {
    /// Builds a compiled basic-block table for standalone unpadded `code` (computes the
    /// `JUMPDEST` bitmap on demand; production [`get_or_compile`] calls
    /// [`BasicBlockTable::analyze_padded_with_jumpdests`] directly with `Code::jumpdests()` for
    /// strict single-pass `O(len)` compilation).
    pub fn analyze(code: &[u8]) -> Option<Self> {
        let mut padded = Vec::with_capacity(code.len().saturating_add(BYTECODE_PADDING));
        padded.extend_from_slice(code);
        padded.extend_from_slice(&[0u8; BYTECODE_PADDING]);
        let jumpdests = Code::compute_jumpdests(code);
        Self::analyze_padded_with_jumpdests(&padded, code.len(), &jumpdests)
    }

    /// Builds a compiled basic-block table from `padded` (`Code::dispatch_buf()`), computing
    /// `jumpdests` on demand from `padded[..len]`. Callers that already hold `Code::jumpdests()`
    /// should use [`BasicBlockTable::analyze_padded_with_jumpdests`] for strict single-pass work.
    pub fn analyze_padded(padded: &[u8], len: usize) -> Option<Self> {
        let code = padded.get(..len)?;
        let jumpdests = Code::compute_jumpdests(code);
        Self::analyze_padded_with_jumpdests(padded, len, &jumpdests)
    }

    /// Builds a compiled basic-block table and quickened dispatch buffer from `padded`
    /// (`Code::dispatch_buf()`, whose first `len` bytes are the logical bytecode followed by
    /// `BYTECODE_PADDING` zero bytes) and its precomputed `jumpdests` bitmap in a strict single
    /// linear `O(len)` pass (each instruction is visited at most once).
    #[expect(
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        reason = "cur_pc, pc, and padded accesses are explicitly bounded by len + BYTECODE_PADDING"
    )]
    pub fn analyze_padded_with_jumpdests(
        padded: &[u8],
        len: usize,
        jumpdests: &[u8],
    ) -> Option<Self> {
        let max_len = usize::try_from(u32::MAX)
            .unwrap_or(usize::MAX)
            .saturating_sub(BYTECODE_PADDING);
        if len < 8 || len > max_len || padded.len() < len.saturating_add(BYTECODE_PADDING) {
            return None;
        }
        let code = &padded[..len];

        let mut quickened = padded.to_vec();
        let mut index = vec![0u16; len];
        let mut blocks: Vec<BasicBlockMeta> = Vec::with_capacity(len / 16);
        let mut all_ops: Vec<MicroOp> = Vec::with_capacity(len / 4);
        let mut consts: Vec<U256> = Vec::new();
        let mut block_ops: Vec<MicroOp> = Vec::with_capacity(MAX_BLOCK_OPS);
        let mut op_origins: Vec<(u16, u32)> = Vec::with_capacity(MAX_BLOCK_OPS);

        let mut pc = 0usize;
        while pc < len {
            let first_op = code[pc];

            // Sanitize any raw instruction byte colliding with our quickened sentinel byte.
            if is_quickened_sentinel(first_op) {
                quickened[pc] = QUICKENED_ESCAPE_SENTINEL;
                pc += 1;
                continue;
            }

            let start_pc = pc;
            let mut cur_pc = pc;
            let mut total_gas: u32 = 0;
            let mut depth: i32 = 0;
            let mut min_stack: i32 = 0;
            let mut max_growth: i32 = 0;
            let mut op_count: usize = 0;
            block_ops.clear();
            op_origins.clear();

            let mut term_kind = TERM_FALLTHROUGH;
            let mut term_target_pc: u32 = 0;
            let mut term_pc_off: u16 = 0;
            let mut term_gas: u8 = 0;
            let mut term_imm: u64 = 0;
            let mut body_gas: u32 = 0;

            while cur_pc < len && op_count < MAX_BLOCK_OPS {
                let op = code[cur_pc];

                // Allow a compiled block to start at `JUMPDEST` (0x5B, 1 gas, 0 stack delta) so
                // taken jumps in `run_dispatch_fast` land directly on a compiled block at `dest`.
                // Always stop before a subsequent `JUMPDEST`.
                if op == 0x5B {
                    if cur_pc == start_pc {
                        total_gas += 1;
                        op_count += 1;
                        cur_pc += 1;
                        continue;
                    }
                    break;
                }

                // Check for a pre-validated static jump terminator (`PUSH1/2 <dest>; JUMP/JUMPI`).
                if ENABLE_BLOCK_TERMINATORS
                    && op_count >= 1
                    && op_count + 2 <= MAX_BLOCK_OPS
                    && (op == 0x60 || op == 0x61)
                    && let Some((is_jumpi, dest, step, jgas)) =
                        match_static_jump(code, padded, jumpdests, cur_pc)
                {
                    // Peak stack depth at `PUSH1/2` is `depth + 1`.
                    // For `JUMPI`, condition must be present (`req = 1` before `PUSH`, net `-1`).
                    // For `JUMP`, `req = 0` before `PUSH`, net `0`.
                    let req = if is_jumpi { 1i32 } else { 0i32 };
                    let next_min = min_stack.max(req - depth);
                    let next_max = max_growth.max(depth + 1);
                    // Reserve +1 gas for landing `JUMPDEST` so taken jumps never OOG at `JUMPDEST`.
                    let next_gas = total_gas + u32::from(jgas) + 1;

                    if next_gas <= MAX_BLOCK_GAS
                        && next_min <= MAX_STACK_BOUND
                        && next_max <= MAX_STACK_BOUND
                    {
                        min_stack = next_min;
                        max_growth = next_max;
                        body_gas = total_gas;
                        term_target_pc = dest as u32;
                        term_pc_off = u16::try_from(cur_pc - start_pc).unwrap_or(u16::MAX);
                        term_gas = jgas as u8;
                        total_gas = next_gas;
                        cur_pc += step;
                        op_count += 2;

                        if !is_jumpi {
                            term_kind = TERM_STATIC_JUMP;
                        } else {
                            // Try absorbing a preceding `ISZERO` and/or comparison into the
                            // conditional jump terminator (zero 0/1 stack write!).
                            let mut invert = false;
                            let mut cur_term_gas = u32::from(jgas);
                            let mut cur_term_pc_off = term_pc_off;
                            let mut cur_body_gas = body_gas;

                            if let Some(last) = block_ops.last()
                                && last.kind == MicroOpKind::IsZero
                                && let Some(&(orig_pc, orig_gas)) = op_origins.last()
                                && cur_term_gas + (cur_body_gas - orig_gas) <= u32::from(u8::MAX)
                            {
                                block_ops.pop();
                                op_origins.pop();
                                invert = true;
                                cur_term_gas += cur_body_gas - orig_gas;
                                cur_body_gas = orig_gas;
                                cur_term_pc_off = orig_pc;
                            }

                            if let Some(last) = block_ops.last().copied()
                                && let Some(&(orig_pc, orig_gas)) = op_origins.last()
                                && cur_term_gas + (cur_body_gas - orig_gas) <= u32::from(u8::MAX)
                            {
                                let absorbed = match last.kind {
                                    MicroOpKind::Eq => Some((
                                        if invert {
                                            TERM_EQ_JUMPI_INV
                                        } else {
                                            TERM_EQ_JUMPI
                                        },
                                        0,
                                    )),
                                    MicroOpKind::Lt => Some((
                                        if invert {
                                            TERM_LT_JUMPI_INV
                                        } else {
                                            TERM_LT_JUMPI
                                        },
                                        0,
                                    )),
                                    MicroOpKind::Gt => Some((
                                        if invert {
                                            TERM_GT_JUMPI_INV
                                        } else {
                                            TERM_GT_JUMPI
                                        },
                                        0,
                                    )),
                                    MicroOpKind::EqImm => Some((
                                        if invert {
                                            TERM_EQ_IMM_JUMPI_INV
                                        } else {
                                            TERM_EQ_IMM_JUMPI
                                        },
                                        last.imm,
                                    )),
                                    MicroOpKind::LtImm => Some((
                                        if invert {
                                            TERM_LT_IMM_JUMPI_INV
                                        } else {
                                            TERM_LT_IMM_JUMPI
                                        },
                                        last.imm,
                                    )),
                                    MicroOpKind::GtImm => Some((
                                        if invert {
                                            TERM_GT_IMM_JUMPI_INV
                                        } else {
                                            TERM_GT_IMM_JUMPI
                                        },
                                        last.imm,
                                    )),
                                    MicroOpKind::RevLtImm => Some((
                                        if invert {
                                            TERM_REV_LT_IMM_JUMPI_INV
                                        } else {
                                            TERM_REV_LT_IMM_JUMPI
                                        },
                                        last.imm,
                                    )),
                                    MicroOpKind::RevGtImm => Some((
                                        if invert {
                                            TERM_REV_GT_IMM_JUMPI_INV
                                        } else {
                                            TERM_REV_GT_IMM_JUMPI
                                        },
                                        last.imm,
                                    )),
                                    _ => None,
                                };
                                if let Some((tk, imm)) = absorbed {
                                    block_ops.pop();
                                    op_origins.pop();
                                    term_kind = tk;
                                    term_imm = imm;
                                    term_gas = (cur_term_gas + (cur_body_gas - orig_gas)) as u8;
                                    body_gas = orig_gas;
                                    term_pc_off = orig_pc;
                                } else {
                                    term_kind = if invert {
                                        TERM_STATIC_JUMPI_INV
                                    } else {
                                        TERM_STATIC_JUMPI
                                    };
                                    term_gas = cur_term_gas as u8;
                                    body_gas = cur_body_gas;
                                    term_pc_off = cur_term_pc_off;
                                }
                            } else {
                                term_kind = if invert {
                                    TERM_STATIC_JUMPI_INV
                                } else {
                                    TERM_STATIC_JUMPI
                                };
                                term_gas = cur_term_gas as u8;
                                body_gas = cur_body_gas;
                                term_pc_off = cur_term_pc_off;
                            }
                        }
                    }
                    break;
                }

                let Some((gas, req, delta, step)) = classify_block_op(op) else {
                    break;
                };

                let next_gas = total_gas + u32::from(gas);
                let next_min = min_stack.max(req - depth);
                let next_depth = depth + delta;
                let next_max = max_growth.max(next_depth);

                if next_gas > MAX_BLOCK_GAS
                    || next_min > MAX_STACK_BOUND
                    || next_max > MAX_STACK_BOUND
                {
                    break;
                }

                if !emit_block_op(
                    padded,
                    start_pc,
                    cur_pc,
                    op,
                    total_gas,
                    &mut block_ops,
                    &mut op_origins,
                    &mut consts,
                ) {
                    break;
                }

                total_gas = next_gas;
                min_stack = next_min;
                depth = next_depth;
                max_growth = next_max;
                op_count += 1;
                cur_pc += step;
            }

            if term_kind == TERM_FALLTHROUGH {
                body_gas = total_gas;
            }

            let is_valid_block = op_count >= MIN_BLOCK_OPS
                && blocks.len() < usize::from(u16::MAX)
                && all_ops.len().saturating_add(block_ops.len()) <= u32::MAX as usize;

            if is_valid_block {
                pack_push_pairs(&mut block_ops);
                let op_start = all_ops.len() as u32;
                let op_len = block_ops.len() as u16;
                all_ops.extend_from_slice(&block_ops);
                blocks.push(BasicBlockMeta {
                    end_pc: cur_pc as u32,
                    op_start,
                    term_target_pc,
                    op_len,
                    gas: total_gas as u16,
                    body_gas: body_gas as u16,
                    term_pc_off,
                    min_stack: min_stack as u8,
                    max_growth: max_growth as u8,
                    term_kind,
                    term_gas,
                    term_imm,
                });
                index[start_pc] = blocks.len() as u16;
                quickened[start_pc] = FUSED_BLOCK_SENTINEL;
                pc = cur_pc;
            } else if cur_pc > start_pc {
                // Strict single pass: the rejected `< MIN_BLOCK_OPS` prefix cannot start a longer
                // valid block at any interior offset, so advance directly to the stopping boundary.
                pc = cur_pc;
            } else {
                let step = if (0x60..=0x7F).contains(&first_op) {
                    1 + usize::from(first_op - 0x5F)
                } else if matches!(first_op, 0xE6..=0xE8) && code.get(pc + 1).copied() != Some(0x5B)
                {
                    // EIP-8024 (Amsterdam): DUPN / SWAPN / EXCHANGE carry a 1-byte immediate.
                    2
                } else {
                    1
                };
                pc += step;
            }
        }

        if blocks.is_empty() {
            return None;
        }

        Some(Self {
            quickened: quickened.into_boxed_slice(),
            index: index.into_boxed_slice(),
            blocks: blocks.into_boxed_slice(),
            ops: all_ops.into_boxed_slice(),
            consts: consts.into_boxed_slice(),
            tracked_bytes: AtomicUsize::new(0),
        })
    }

    /// Returns the quickened dispatch buffer (same padded length as `Code::dispatch_buf()`).
    #[inline(always)]
    pub fn quickened(&self) -> &[u8] {
        &self.quickened
    }

    /// Logical bytecode length this table was analyzed for.
    #[inline(always)]
    pub fn code_len(&self) -> usize {
        self.index.len()
    }

    /// Approximate heap footprint of this table in bytes.
    #[inline]
    pub fn byte_size(&self) -> usize {
        self.quickened
            .len()
            .saturating_add(self.index.len().saturating_mul(core::mem::size_of::<u16>()))
            .saturating_add(
                self.blocks
                    .len()
                    .saturating_mul(core::mem::size_of::<BasicBlockMeta>()),
            )
            .saturating_add(
                self.ops
                    .len()
                    .saturating_mul(core::mem::size_of::<MicroOp>()),
            )
            .saturating_add(
                self.consts
                    .len()
                    .saturating_mul(core::mem::size_of::<U256>()),
            )
    }

    /// Looks up the compiled basic block starting at `pc`, if any.
    #[inline(always)]
    pub fn get(&self, pc: usize) -> Option<BasicBlockMeta> {
        let idx = usize::from(*self.index.get(pc)?);
        if idx == 0 {
            return None;
        }
        #[expect(
            unsafe_code,
            clippy::arithmetic_side_effects,
            reason = "index entries are validated as 1..=blocks.len() on construction"
        )]
        Some(unsafe { *self.blocks.get_unchecked(idx - 1) })
    }

    #[cfg(any(test, not(feature = "perf_opcode_timings")))]
    #[inline(always)]
    pub(crate) fn ops_slice(&self) -> &[MicroOp] {
        &self.ops
    }

    #[cfg(any(test, not(feature = "perf_opcode_timings")))]
    #[inline(always)]
    pub(crate) fn consts_slice(&self) -> &[U256] {
        &self.consts
    }
}

#[cfg(not(feature = "perf_opcode_timings"))]
#[inline(always)]
fn u256_from_20_be(bytes: &[u8; 20]) -> U256 {
    let limb0 = u64::from_be_bytes([
        bytes[12], bytes[13], bytes[14], bytes[15], bytes[16], bytes[17], bytes[18], bytes[19],
    ]);
    let limb1 = u64::from_be_bytes([
        bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
    ]);
    let limb2 = u64::from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
    U256([limb0, limb1, limb2, 0])
}

/// Fast wrapping `U256 * u64` (4 `u128` multiplies instead of full 256×256 `wrapping_mul`).
#[cfg(not(feature = "perf_opcode_timings"))]
#[inline(always)]
#[expect(
    clippy::as_conversions,
    clippy::arithmetic_side_effects,
    reason = "limb arithmetic fits in u128 without overflow"
)]
fn mul_u256_u64(a: U256, b: u64) -> U256 {
    let b128 = u128::from(b);
    let p0 = u128::from(a.0[0]) * b128;
    let p1 = u128::from(a.0[1]) * b128 + (p0 >> 64);
    let p2 = u128::from(a.0[2]) * b128 + (p1 >> 64);
    let p3 = a.0[3].wrapping_mul(b).wrapping_add((p2 >> 64) as u64);
    U256([p0 as u64, p1 as u64, p2 as u64, p3])
}

#[cfg(not(feature = "perf_opcode_timings"))]
#[inline(always)]
#[expect(clippy::as_conversions, reason = "limb extraction from u128")]
fn add_u256(a: U256, b: U256) -> U256 {
    let a_lo = u128::from(a.0[0]) | (u128::from(a.0[1]) << 64);
    let b_lo = u128::from(b.0[0]) | (u128::from(b.0[1]) << 64);
    let (lo, carry) = a_lo.overflowing_add(b_lo);
    let a_hi = u128::from(a.0[2]) | (u128::from(a.0[3]) << 64);
    let b_hi = u128::from(b.0[2]) | (u128::from(b.0[3]) << 64);
    let hi = a_hi.wrapping_add(b_hi).wrapping_add(u128::from(carry));
    U256([lo as u64, (lo >> 64) as u64, hi as u64, (hi >> 64) as u64])
}

#[cfg(not(feature = "perf_opcode_timings"))]
#[inline(always)]
#[expect(clippy::as_conversions, reason = "limb extraction from u128")]
fn sub_u256(a: U256, b: U256) -> U256 {
    let a_lo = u128::from(a.0[0]) | (u128::from(a.0[1]) << 64);
    let b_lo = u128::from(b.0[0]) | (u128::from(b.0[1]) << 64);
    let (lo, borrow) = a_lo.overflowing_sub(b_lo);
    let a_hi = u128::from(a.0[2]) | (u128::from(a.0[3]) << 64);
    let b_hi = u128::from(b.0[2]) | (u128::from(b.0[3]) << 64);
    let hi = a_hi.wrapping_sub(b_hi).wrapping_sub(u128::from(borrow));
    U256([lo as u64, (lo >> 64) as u64, hi as u64, (hi >> 64) as u64])
}

#[cfg(not(feature = "perf_opcode_timings"))]
#[inline(always)]
fn add_u256_u64_inplace(slot: &mut U256, imm: u64) {
    let (l0, c0) = slot.0[0].overflowing_add(imm);
    slot.0[0] = l0;
    if c0 {
        let (l1, c1) = slot.0[1].overflowing_add(1);
        slot.0[1] = l1;
        if c1 {
            let (l2, c2) = slot.0[2].overflowing_add(1);
            slot.0[2] = l2;
            if c2 {
                slot.0[3] = slot.0[3].wrapping_add(1);
            }
        }
    }
}

#[cfg(not(feature = "perf_opcode_timings"))]
#[inline(always)]
fn sub_u256_u64_inplace(slot: &mut U256, imm: u64) {
    let (l0, b0) = slot.0[0].overflowing_sub(imm);
    slot.0[0] = l0;
    if b0 {
        let (l1, b1) = slot.0[1].overflowing_sub(1);
        slot.0[1] = l1;
        if b1 {
            let (l2, b2) = slot.0[2].overflowing_sub(1);
            slot.0[2] = l2;
            if b2 {
                slot.0[3] = slot.0[3].wrapping_sub(1);
            }
        }
    }
}

#[cfg(not(feature = "perf_opcode_timings"))]
#[inline(always)]
fn write_u64(slot: &mut U256, val: u64) {
    slot.0[0] = val;
    slot.0[1] = 0;
    slot.0[2] = 0;
    slot.0[3] = 0;
}

/// Zero-copy borrowed view of immutable frame/env metadata used by `execute_compiled_block_body`.
#[cfg(not(feature = "perf_opcode_timings"))]
pub(crate) struct FusedBlockEnv<'a> {
    pub(crate) to: &'a [u8; 20],
    pub(crate) origin: &'a [u8; 20],
    pub(crate) msg_sender: &'a [u8; 20],
    pub(crate) msg_value: &'a U256,
    pub(crate) gas_price: &'a U256,
    pub(crate) chain_id: &'a U256,
    pub(crate) base_fee: &'a U256,
    pub(crate) block_number: u64,
    pub(crate) calldata_ptr: *const u8,
    pub(crate) calldata_len: usize,
    pub(crate) bytecode_len: usize,
    pub(crate) sub_return_data_len: usize,
}

/// Result of executing a compiled basic block's body micro-ops.
#[cfg(not(feature = "perf_opcode_timings"))]
#[derive(Debug, Clone, Copy)]
pub(crate) enum CompiledBodyExit {
    /// All body micro-ops completed cleanly with updated stack index `sp` (`0..=STACK_LIMIT`).
    Done(usize),
    /// An `MLOAD` (`is_mstore = false`) or `MSTORE` (`is_mstore = true`) required memory expansion
    /// (`offset + 32 > memory.len()`). Stack is in the exact canonical state expected at `op_pc`
    /// (if `imm` was folded, it has already been pushed back onto the stack), and `gas_spent` is
    /// the exact gas consumed strictly BEFORE `op_pc`.
    MemGrow {
        sp: usize,
        op_pc: usize,
        gas_spent: u32,
        is_mstore: bool,
    },
    /// A `CALLDATALOAD` encountered a null `calldata_ptr` (rare non-shared CallerMemory).
    /// Stack is at exact canonical state expected at `op_pc`, `gas_spent` strictly before `op_pc`.
    CalldataBail {
        sp: usize,
        op_pc: usize,
        gas_spent: u32,
    },
}

/// Executes the compiled micro-ops of a verified basic block with zero per-op gas or stack
/// bounds checks.
///
/// # Safety
/// - `sp <= STACK_LIMIT`, and every slot in `stack_values[sp..STACK_LIMIT]` must be initialized.
/// - `STACK_LIMIT - sp >= bb.min_stack` and `(STACK_LIMIT - sp) + bb.max_growth <= STACK_LIMIT`.
/// - `env.calldata_ptr` must be either null or valid for `env.calldata_len` immutable bytes.
/// - `memory.cached_base` must be freshly refreshed and valid for `0..memory.len()` bytes.
#[cfg(not(feature = "perf_opcode_timings"))]
#[inline]
#[expect(
    unsafe_code,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing,
    reason = "caller verified gas, stack envelope, memory cached_base, and compiled block range"
)]
pub(crate) unsafe fn execute_compiled_block_body(
    stack_values: *mut core::mem::MaybeUninit<U256>,
    memory: &mut Memory,
    table: &BasicBlockTable,
    bb: &BasicBlockMeta,
    env: &FusedBlockEnv<'_>,
    start_pc: usize,
    mut sp: usize,
) -> CompiledBodyExit {
    unsafe {
        let vals = stack_values;
        let ops_ptr = table.ops_slice().as_ptr().add(bb.op_start as usize);
        let ops_end = ops_ptr.add(usize::from(bb.op_len));
        let consts_ptr = table.consts_slice().as_ptr();
        let mut cur = ops_ptr;

        while cur < ops_end {
            let mop = *cur;
            cur = cur.add(1);

            match mop.kind {
                MicroOpKind::PushU64 => {
                    sp -= 1;
                    (*vals.add(sp)).write(U256([mop.imm, 0, 0, 0]));
                }
                MicroOpKind::PushConst => {
                    sp -= 1;
                    (*vals.add(sp)).write(*consts_ptr.add(usize::from(mop.aux2)));
                }
                MicroOpKind::Push2U64 => {
                    let a = mop.imm & 0xffff_ffff;
                    let b = mop.imm >> 32;
                    (*vals.add(sp - 1)).write(U256([a, 0, 0, 0]));
                    sp -= 2;
                    (*vals.add(sp)).write(U256([b, 0, 0, 0]));
                }
                MicroOpKind::PopN => {
                    sp += usize::from(mop.aux);
                }
                MicroOpKind::Dup => {
                    let v = (*vals.add(sp + usize::from(mop.aux))).assume_init();
                    sp -= 1;
                    (*vals.add(sp)).write(v);
                }
                MicroOpKind::Swap => {
                    core::ptr::swap(vals.add(sp), vals.add(sp + usize::from(mop.aux)));
                }
                MicroOpKind::Swap1Pop => {
                    let top = (*vals.add(sp)).assume_init();
                    sp += 1;
                    (*vals.add(sp)).write(top);
                }
                MicroOpKind::Swap2Pop => {
                    let a = (*vals.add(sp)).assume_init();
                    (*vals.add(sp + 2)).write(a);
                    sp += 1;
                }
                MicroOpKind::Swap2Swap1 => {
                    let a = (*vals.add(sp)).assume_init();
                    let b = (*vals.add(sp + 1)).assume_init();
                    let c = (*vals.add(sp + 2)).assume_init();
                    (*vals.add(sp)).write(b);
                    (*vals.add(sp + 1)).write(c);
                    (*vals.add(sp + 2)).write(a);
                }
                MicroOpKind::Dup2Swap1 => {
                    let top = (*vals.add(sp)).assume_init();
                    let second = (*vals.add(sp + 1)).assume_init();
                    sp -= 1;
                    (*vals.add(sp)).write(top);
                    (*vals.add(sp + 1)).write(second);
                }
                MicroOpKind::Add => {
                    let a = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = add_u256(a, *slot);
                }
                MicroOpKind::Mul => {
                    let a = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = wrapping_mul(&a, slot);
                }
                MicroOpKind::Sub => {
                    let a = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = sub_u256(a, *slot);
                }
                MicroOpKind::Div => {
                    let a = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = ethrex_crypto::u256_div::div(a, *slot);
                }
                MicroOpKind::Mod => {
                    let a = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = ethrex_crypto::u256_div::rem(a, *slot);
                }
                MicroOpKind::Lt => {
                    let a = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    write_u64(slot, u64::from(a < *slot));
                }
                MicroOpKind::Gt => {
                    let a = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    write_u64(slot, u64::from(a > *slot));
                }
                MicroOpKind::Slt => {
                    let lhs = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let rhs = *slot;
                    let res = match (lhs.bit(255), rhs.bit(255)) {
                        (false, true) => 0,
                        (true, false) => 1,
                        _ => u64::from(lhs < rhs),
                    };
                    write_u64(slot, res);
                }
                MicroOpKind::Sgt => {
                    let lhs = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let rhs = *slot;
                    let res = match (lhs.bit(255), rhs.bit(255)) {
                        (false, true) => 1,
                        (true, false) => 0,
                        _ => u64::from(lhs > rhs),
                    };
                    write_u64(slot, res);
                }
                MicroOpKind::Eq => {
                    let a = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    write_u64(slot, u64::from(a == *slot));
                }
                MicroOpKind::And => {
                    let a = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = a & *slot;
                }
                MicroOpKind::Or => {
                    let a = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = a | *slot;
                }
                MicroOpKind::Xor => {
                    let a = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = a ^ *slot;
                }
                MicroOpKind::Byte => {
                    let index = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let byte_val: u64 =
                        if (index.0[1] | index.0[2] | index.0[3]) == 0 && index.0[0] < 32 {
                            let idx = index.0[0] as usize;
                            let le_byte = 31 - idx;
                            let limb = slot.0[le_byte >> 3];
                            (limb >> ((le_byte & 7) << 3)) & 0xff
                        } else {
                            0
                        };
                    write_u64(slot, byte_val);
                }
                MicroOpKind::Shl => {
                    let shift_amount = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = match u8::try_from(shift_amount) {
                        Ok(s) => shift_left(slot, s),
                        Err(_) => U256::zero(),
                    };
                }
                MicroOpKind::Shr => {
                    let shift_amount = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = match u8::try_from(shift_amount) {
                        Ok(s) => shift_right(slot, s, 0),
                        Err(_) => U256::zero(),
                    };
                }
                MicroOpKind::Sar => {
                    let shift_amount = (*vals.add(sp)).assume_init();
                    sp += 1;
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let fill = 0u64.wrapping_sub(slot.0[3] >> 63);
                    *slot = match u8::try_from(shift_amount) {
                        Ok(s) => shift_right(slot, s, fill),
                        Err(_) => U256([fill; 4]),
                    };
                }
                MicroOpKind::IsZero => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let z = u64::from(slot.is_zero());
                    write_u64(slot, z);
                }
                MicroOpKind::Not => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = !*slot;
                }
                MicroOpKind::AddImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    add_u256_u64_inplace(slot, mop.imm);
                }
                MicroOpKind::AddConst => {
                    let c = *consts_ptr.add(usize::from(mop.aux2));
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = add_u256(*slot, c);
                }
                MicroOpKind::SubImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = sub_u256(U256([mop.imm, 0, 0, 0]), *slot);
                }
                MicroOpKind::RevSubImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    sub_u256_u64_inplace(slot, mop.imm);
                }
                MicroOpKind::MulImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = mul_u256_u64(*slot, mop.imm);
                }
                MicroOpKind::AndImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    write_u64(slot, slot.0[0] & mop.imm);
                }
                MicroOpKind::AndConst => {
                    let c = *consts_ptr.add(usize::from(mop.aux2));
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot &= c;
                }
                MicroOpKind::OrImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    slot.0[0] |= mop.imm;
                }
                MicroOpKind::OrConst => {
                    let c = *consts_ptr.add(usize::from(mop.aux2));
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot |= c;
                }
                MicroOpKind::XorImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    slot.0[0] ^= mop.imm;
                }
                MicroOpKind::XorConst => {
                    let c = *consts_ptr.add(usize::from(mop.aux2));
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot ^= c;
                }
                MicroOpKind::EqImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let eq = (slot.0[1] | slot.0[2] | slot.0[3]) == 0 && slot.0[0] == mop.imm;
                    write_u64(slot, u64::from(eq));
                }
                MicroOpKind::EqConst => {
                    let c = *consts_ptr.add(usize::from(mop.aux2));
                    let slot = (*vals.add(sp)).assume_init_mut();
                    write_u64(slot, u64::from(*slot == c));
                }
                MicroOpKind::LtImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let res = (slot.0[1] | slot.0[2] | slot.0[3]) != 0 || mop.imm < slot.0[0];
                    write_u64(slot, u64::from(res));
                }
                MicroOpKind::GtImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let res = (slot.0[1] | slot.0[2] | slot.0[3]) == 0 && mop.imm > slot.0[0];
                    write_u64(slot, u64::from(res));
                }
                MicroOpKind::RevLtImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let res = (slot.0[1] | slot.0[2] | slot.0[3]) == 0 && slot.0[0] < mop.imm;
                    write_u64(slot, u64::from(res));
                }
                MicroOpKind::RevGtImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let res = (slot.0[1] | slot.0[2] | slot.0[3]) != 0 || slot.0[0] > mop.imm;
                    write_u64(slot, u64::from(res));
                }
                MicroOpKind::ShlImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = shift_left(slot, mop.aux);
                }
                MicroOpKind::ShrImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = shift_right(slot, mop.aux, 0);
                }
                MicroOpKind::SarImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let fill = 0u64.wrapping_sub(slot.0[3] >> 63);
                    *slot = shift_right(slot, mop.aux, fill);
                }
                MicroOpKind::ByteImm => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let le_byte = 31 - usize::from(mop.aux);
                    let limb = slot.0[le_byte >> 3];
                    write_u64(slot, (limb >> ((le_byte & 7) << 3)) & 0xff);
                }
                MicroOpKind::PopPushZero => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    write_u64(slot, 0);
                }
                MicroOpKind::DupAdd => {
                    let src = (*vals.add(sp + usize::from(mop.aux))).assume_init();
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = add_u256(src, *slot);
                }
                MicroOpKind::DupSub => {
                    let src = (*vals.add(sp + usize::from(mop.aux))).assume_init();
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = sub_u256(src, *slot);
                }
                MicroOpKind::DupAnd => {
                    let src = (*vals.add(sp + usize::from(mop.aux))).assume_init();
                    let slot = (*vals.add(sp)).assume_init_mut();
                    *slot = src & *slot;
                }
                MicroOpKind::DupEq => {
                    let src = (*vals.add(sp + usize::from(mop.aux))).assume_init();
                    let slot = (*vals.add(sp)).assume_init_mut();
                    write_u64(slot, u64::from(src == *slot));
                }
                MicroOpKind::Address => {
                    sp -= 1;
                    (*vals.add(sp)).write(u256_from_20_be(env.to));
                }
                MicroOpKind::Origin => {
                    sp -= 1;
                    (*vals.add(sp)).write(u256_from_20_be(env.origin));
                }
                MicroOpKind::Caller => {
                    sp -= 1;
                    (*vals.add(sp)).write(u256_from_20_be(env.msg_sender));
                }
                MicroOpKind::CallValue => {
                    sp -= 1;
                    (*vals.add(sp)).write(*env.msg_value);
                }
                MicroOpKind::CalldataSize => {
                    sp -= 1;
                    (*vals.add(sp)).write(U256([env.calldata_len as u64, 0, 0, 0]));
                }
                MicroOpKind::CodeSize => {
                    sp -= 1;
                    (*vals.add(sp)).write(U256([env.bytecode_len as u64, 0, 0, 0]));
                }
                MicroOpKind::GasPrice => {
                    sp -= 1;
                    (*vals.add(sp)).write(*env.gas_price);
                }
                MicroOpKind::ReturnDataSize => {
                    sp -= 1;
                    (*vals.add(sp)).write(U256([env.sub_return_data_len as u64, 0, 0, 0]));
                }
                MicroOpKind::Number => {
                    sp -= 1;
                    (*vals.add(sp)).write(U256([env.block_number, 0, 0, 0]));
                }
                MicroOpKind::ChainId => {
                    sp -= 1;
                    (*vals.add(sp)).write(*env.chain_id);
                }
                MicroOpKind::BaseFee => {
                    sp -= 1;
                    (*vals.add(sp)).write(*env.base_fee);
                }
                MicroOpKind::Pc => {
                    sp -= 1;
                    (*vals.add(sp)).write(U256([mop.imm, 0, 0, 0]));
                }
                MicroOpKind::MSize => {
                    sp -= 1;
                    (*vals.add(sp)).write(U256([memory.len() as u64, 0, 0, 0]));
                }
                MicroOpKind::CalldataLoad => {
                    if env.calldata_ptr.is_null() {
                        return CompiledBodyExit::CalldataBail {
                            sp,
                            op_pc: start_pc + usize::from(mop.aux2),
                            gas_spent: mop.aux3,
                        };
                    }
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let val = if let Ok(offset) = usize::try_from(*slot) {
                        load_calldata_word_ptr(env.calldata_ptr, env.calldata_len, offset)
                    } else {
                        U256::zero()
                    };
                    *slot = val;
                }
                MicroOpKind::CalldataLoadImm => {
                    if env.calldata_ptr.is_null() {
                        sp -= 1;
                        (*vals.add(sp)).write(U256([mop.imm, 0, 0, 0]));
                        return CompiledBodyExit::CalldataBail {
                            sp,
                            op_pc: start_pc + usize::from(mop.aux2),
                            gas_spent: mop.aux3,
                        };
                    }
                    let val = load_calldata_word_ptr(
                        env.calldata_ptr,
                        env.calldata_len,
                        mop.imm as usize,
                    );
                    sp -= 1;
                    (*vals.add(sp)).write(val);
                }
                MicroOpKind::CalldataSelector => {
                    if env.calldata_ptr.is_null() {
                        sp -= 1;
                        (*vals.add(sp)).write(U256([mop.imm, 0, 0, 0]));
                        return CompiledBodyExit::CalldataBail {
                            sp,
                            op_pc: start_pc + usize::from(mop.aux2),
                            gas_spent: mop.aux3,
                        };
                    }
                    let off = mop.imm as usize;
                    let sel: u64 = if off >= env.calldata_len {
                        0
                    } else if env.calldata_len - off >= 4 {
                        let chunk = env.calldata_ptr.add(off).cast::<[u8; 4]>().read_unaligned();
                        u64::from(u32::from_be_bytes(chunk))
                    } else {
                        let mut buf = [0u8; 4];
                        let avail = env.calldata_len - off;
                        core::ptr::copy_nonoverlapping(
                            env.calldata_ptr.add(off),
                            buf.as_mut_ptr(),
                            avail,
                        );
                        u64::from(u32::from_be_bytes(buf))
                    };
                    sp -= 1;
                    (*vals.add(sp)).write(U256([sel, 0, 0, 0]));
                }
                MicroOpKind::Mload => {
                    let slot = (*vals.add(sp)).assume_init_mut();
                    let off = slot.0[0];
                    if ((off >> 32) | slot.0[1] | slot.0[2] | slot.0[3]) == 0
                        && (off as usize)
                            .checked_add(32)
                            .is_some_and(|end| end <= memory.len())
                    {
                        *slot = memory.load_word_cached(off as usize);
                    } else {
                        return CompiledBodyExit::MemGrow {
                            sp,
                            op_pc: start_pc + usize::from(mop.aux2),
                            gas_spent: mop.aux3,
                            is_mstore: false,
                        };
                    }
                }
                MicroOpKind::MloadImm => {
                    let off = mop.imm as usize;
                    if off.checked_add(32).is_some_and(|end| end <= memory.len()) {
                        let w = memory.load_word_cached(off);
                        sp -= 1;
                        (*vals.add(sp)).write(w);
                    } else {
                        sp -= 1;
                        (*vals.add(sp)).write(U256([mop.imm, 0, 0, 0]));
                        return CompiledBodyExit::MemGrow {
                            sp,
                            op_pc: start_pc + usize::from(mop.aux2),
                            gas_spent: mop.aux3,
                            is_mstore: false,
                        };
                    }
                }
                MicroOpKind::Mstore => {
                    let off_u256 = (*vals.add(sp)).assume_init();
                    let off = off_u256.0[0];
                    if ((off >> 32) | off_u256.0[1] | off_u256.0[2] | off_u256.0[3]) == 0
                        && (off as usize)
                            .checked_add(32)
                            .is_some_and(|end| end <= memory.len())
                    {
                        let val = (*vals.add(sp + 1)).assume_init();
                        memory.store_word_cached(off as usize, val);
                        sp += 2;
                    } else {
                        return CompiledBodyExit::MemGrow {
                            sp,
                            op_pc: start_pc + usize::from(mop.aux2),
                            gas_spent: mop.aux3,
                            is_mstore: true,
                        };
                    }
                }
                MicroOpKind::MstoreImm => {
                    let off = mop.imm as usize;
                    if off.checked_add(32).is_some_and(|end| end <= memory.len()) {
                        let val = (*vals.add(sp)).assume_init();
                        memory.store_word_cached(off, val);
                        sp += 1;
                    } else {
                        sp -= 1;
                        (*vals.add(sp)).write(U256([mop.imm, 0, 0, 0]));
                        return CompiledBodyExit::MemGrow {
                            sp,
                            op_pc: start_pc + usize::from(mop.aux2),
                            gas_spent: mop.aux3,
                            is_mstore: true,
                        };
                    }
                }
            }
        }

        CompiledBodyExit::Done(sp)
    }
}

/// Evaluates a non-fallthrough block terminator for `run_dispatch_fast`, returning
/// `(taken, new_sp)`.
///
/// # Safety
/// Caller verified `bb.min_stack` and executed the compiled body cleanly up to `sp`.
#[cfg(not(feature = "perf_opcode_timings"))]
#[inline(always)]
#[expect(
    unsafe_code,
    clippy::arithmetic_side_effects,
    reason = "caller verified stack envelope via BasicBlockMeta::min_stack"
)]
pub(crate) unsafe fn eval_block_terminator(
    vals: &[core::mem::MaybeUninit<U256>; crate::constants::STACK_LIMIT],
    bb: &BasicBlockMeta,
    mut sp: usize,
) -> (bool, usize) {
    let take = match bb.term_kind {
        TERM_STATIC_JUMP => true,
        TERM_STATIC_JUMPI | TERM_STATIC_JUMPI_INV => {
            let is_z = unsafe { vals.get_unchecked(sp).assume_init_ref().is_zero() };
            sp += 1;
            if bb.term_kind == TERM_STATIC_JUMPI_INV {
                is_z
            } else {
                !is_z
            }
        }
        TERM_EQ_JUMPI..=TERM_GT_JUMPI_INV => {
            let (lhs, rhs) = unsafe {
                (
                    vals.get_unchecked(sp).assume_init(),
                    vals.get_unchecked(sp + 1).assume_init(),
                )
            };
            sp += 2;
            let cmp = match bb.term_kind {
                TERM_EQ_JUMPI | TERM_EQ_JUMPI_INV => lhs == rhs,
                TERM_LT_JUMPI | TERM_LT_JUMPI_INV => lhs < rhs,
                _ => lhs > rhs,
            };
            if (bb.term_kind & 1) == 1 { !cmp } else { cmp }
        }
        _ => {
            let top = unsafe { vals.get_unchecked(sp).assume_init() };
            sp += 1;
            let hi = top.0[1] | top.0[2] | top.0[3];
            let cmp = match bb.term_kind {
                TERM_EQ_IMM_JUMPI | TERM_EQ_IMM_JUMPI_INV => hi == 0 && top.0[0] == bb.term_imm,
                TERM_LT_IMM_JUMPI | TERM_LT_IMM_JUMPI_INV => hi != 0 || bb.term_imm < top.0[0],
                TERM_GT_IMM_JUMPI | TERM_GT_IMM_JUMPI_INV => hi == 0 && bb.term_imm > top.0[0],
                TERM_REV_LT_IMM_JUMPI | TERM_REV_LT_IMM_JUMPI_INV => {
                    hi == 0 && top.0[0] < bb.term_imm
                }
                _ => hi != 0 || top.0[0] > bb.term_imm,
            };
            if (bb.term_kind & 1) == 1 { !cmp } else { cmp }
        }
    };
    (take, sp)
}

/// Loads a 32-byte big-endian calldata word (zero-padded past `cd_len`) from a validated
/// non-null pointer.
#[cfg(not(feature = "perf_opcode_timings"))]
#[inline(always)]
#[expect(
    unsafe_code,
    clippy::arithmetic_side_effects,
    reason = "caller verified cd_ptr is valid for cd_len bytes and bounds are checked before read"
)]
unsafe fn load_calldata_word_ptr(cd_ptr: *const u8, cd_len: usize, offset: usize) -> U256 {
    if offset >= cd_len {
        return U256::zero();
    }
    let avail = cd_len - offset;
    if avail >= 32 {
        let chunk = unsafe { cd_ptr.add(offset).cast::<[u8; 32]>().read_unaligned() };
        ethrex_common::utils::u256_from_big_endian_const(chunk)
    } else {
        let mut buf = [0u8; 32];
        unsafe {
            core::ptr::copy_nonoverlapping(cd_ptr.add(offset), buf.as_mut_ptr(), avail);
        }
        ethrex_common::utils::u256_from_big_endian_const(buf)
    }
}

#[cfg(all(test, not(feature = "perf_opcode_timings")))]
pub(crate) mod test_probe {
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct BbProbe {
        pub blocks_executed: u64,
        pub completed_blocks: u64,
        pub terminators_evaluated: u64,
        pub mem_grow_bailouts: u64,
        pub calldata_bailouts: u64,
        pub completed_start_pcs: [usize; 16],
        pub completed_start_pcs_len: usize,
    }

    impl BbProbe {
        pub(crate) fn record_completed_start_pc(&mut self, pc: usize) {
            if self.completed_start_pcs_len < self.completed_start_pcs.len() {
                #[expect(clippy::indexing_slicing, reason = "checked < len")]
                {
                    self.completed_start_pcs[self.completed_start_pcs_len] = pc;
                }
                self.completed_start_pcs_len = self.completed_start_pcs_len.saturating_add(1);
            }
        }

        pub(crate) fn completed_at(&self, pc: usize) -> bool {
            #[expect(clippy::indexing_slicing, reason = "completed_start_pcs_len <= 16")]
            self.completed_start_pcs[..self.completed_start_pcs_len].contains(&pc)
        }
    }

    thread_local! {
        static PROBE: Cell<BbProbe> = const { Cell::new(BbProbe {
            blocks_executed: 0,
            completed_blocks: 0,
            terminators_evaluated: 0,
            mem_grow_bailouts: 0,
            calldata_bailouts: 0,
            completed_start_pcs: [0; 16],
            completed_start_pcs_len: 0,
        }) };
    }

    pub(crate) fn record(f: impl FnOnce(&mut BbProbe)) {
        PROBE.with(|cell| {
            let mut p = cell.get();
            f(&mut p);
            cell.set(p);
        });
    }

    pub(crate) fn take() -> BbProbe {
        PROBE.with(|cell| cell.replace(BbProbe::default()))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn splits_at_jumpdest_and_computes_exact_stack_and_gas() {
        let code = [0x60, 0x01, 0x60, 0x02, 0x01, 0x5B, 0x81, 0x50, 0x92, 0x00];
        let table = BasicBlockTable::analyze(&code).unwrap();

        let bb0 = table.get(0).unwrap();
        assert_eq!(bb0.end_pc, 5);
        assert_eq!(bb0.gas, 9);
        assert_eq!(bb0.min_stack, 0);
        assert_eq!(bb0.max_growth, 2);
        // Constant folding collapses `PUSH1 1; PUSH1 2; ADD` into a single `PushU64(3)`!
        assert_eq!(bb0.op_len, 1);
        let op0 = table.ops_slice()[usize::try_from(bb0.op_start).unwrap()];
        assert_eq!(op0.kind, MicroOpKind::PushU64);
        assert_eq!(op0.imm, 3);

        // Block starts directly AT `JUMPDEST` (pc = 5, 1 gas) so `run_dispatch_fast` jumps land
        // straight on the compiled block sentinel.
        let bb1 = table.get(5).unwrap();
        assert_eq!(bb1.end_pc, 9);
        assert_eq!(bb1.gas, 9);
        assert_eq!(bb1.min_stack, 4);
        assert_eq!(bb1.max_growth, 1);
        // `DUP2; POP` eliminated, leaving only `SWAP3`!
        assert_eq!(bb1.op_len, 1);
        let op1 = table.ops_slice()[usize::try_from(bb1.op_start).unwrap()];
        assert_eq!(op1.kind, MicroOpKind::Swap);
        assert_eq!(op1.aux, 3);
        assert!(table.get(6).is_none());

        assert!(table.get(2).is_none());
    }

    #[test]
    fn ignores_jumpdest_byte_inside_push_immediate() {
        let code = [0x60, 0x5B, 0x60, 0x01, 0x01, 0x50, 0x00, 0x00];
        let table = BasicBlockTable::analyze(&code).unwrap();
        let bb = table.get(0).unwrap();
        assert_eq!(bb.end_pc, 6);
        assert_eq!(bb.gas, 3 + 3 + 3 + 2);
        assert_eq!(bb.min_stack, 0);
        assert_eq!(bb.max_growth, 2);
        // `PUSH1 0x5B; PUSH1 1; ADD; POP` folds completely to 0 micro-ops!
        assert_eq!(bb.op_len, 0);
        assert!(table.get(1).is_none());
    }

    #[test]
    fn folds_solidity_address_mask_and_static_jump_terminator() {
        // PUSH1 1; PUSH1 1; PUSH1 0xa0; SHL; SUB; AND; ISZERO; PUSH1 0x0e; JUMPI; STOP; JUMPDEST; STOP
        let code = [
            0x60, 0x01, // 0: PUSH1 1
            0x60, 0x01, // 2: PUSH1 1
            0x60, 0xA0, // 4: PUSH1 160
            0x1B, // 6: SHL
            0x03, // 7: SUB
            0x16, // 8: AND
            0x15, // 9: ISZERO
            0x60, 0x0E, // 10: PUSH1 14
            0x57, // 12: JUMPI
            0x00, // 13: STOP
            0x5B, // 14: JUMPDEST
            0x00, // 15: STOP
        ];
        let table = BasicBlockTable::analyze(&code).unwrap();
        let bb = table.get(0).unwrap();
        assert_eq!(bb.end_pc, 13);
        assert_eq!(bb.term_kind, TERM_STATIC_JUMPI_INV);
        assert_eq!(bb.term_target_pc, 14);
        // 6 ops collapsed into 1 `AndConst` micro-op, plus `ISZERO; PUSH1 14; JUMPI` in terminator!
        assert_eq!(bb.op_len, 1);
        let mop = table.ops_slice()[usize::try_from(bb.op_start).unwrap()];
        assert_eq!(mop.kind, MicroOpKind::AndConst);
        assert_eq!(
            table.consts_slice()[usize::from(mop.aux2)],
            (U256::one() << 160) - U256::one()
        );
    }

    #[test]
    fn handles_truncated_push_at_eof() {
        let code = [0x60, 0x01, 0x60, 0x02, 0x01, 0x63, 0xAA, 0xBB];
        let table = BasicBlockTable::analyze(&code).unwrap();
        let bb = table.get(0).unwrap();
        assert_eq!(bb.end_pc, 10);
        assert_eq!(bb.gas, 12);
        assert_eq!(bb.min_stack, 0);
        assert_eq!(bb.max_growth, 2);
    }

    /// Executes `bytecode` end-to-end through `run_dispatch_fast` (with compiled BB-IR enabled vs
    /// disabled via `H256::zero()`) and canonical traced `run_execution`, asserting identical exit
    /// reason, `gas_used`, and `output` even when `nightly-tco` is enabled.
    #[cfg(not(feature = "perf_opcode_timings"))]
    fn assert_fused_matches_unfused(bytecode: &[u8], gas_limit: u64, calldata: &[u8]) {
        use crate::{
            Environment,
            db::{Database, gen_db::GeneralizedDatabase},
            errors::DatabaseError,
            vm::{VM, VMType},
        };
        use bytes::Bytes;
        use ethrex_common::{
            Address,
            types::{
                AccountState, ChainConfig, CodeMetadata, EIP1559Transaction, Fork, Transaction,
                TxKind,
            },
        };
        use ethrex_crypto::NativeCrypto;

        struct SingleContractDb {
            sender: Address,
            contract: Address,
            code: Code,
        }
        impl Database for SingleContractDb {
            fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                if addr == self.sender {
                    Ok(AccountState {
                        nonce: 0,
                        balance: U256::from(10u64.pow(18)),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                    })
                } else if addr == self.contract {
                    Ok(AccountState {
                        nonce: 1,
                        balance: U256::zero(),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: self.code.hash,
                    })
                } else {
                    Ok(AccountState::default())
                }
            }
            fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                if code_hash == self.code.hash {
                    Ok(self.code.clone())
                } else {
                    Ok(Code::default())
                }
            }
            fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                let len = if code_hash == self.code.hash {
                    u64::try_from(self.code.len()).unwrap()
                } else {
                    0
                };
                Ok(CodeMetadata { length: len })
            }
        }

        let sender = Address::from_low_u64_be(0x1001);
        let contract = Address::from_low_u64_be(0x2002);
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: U256::from(0u64),
            max_fee_per_gas: U256::from(1u64),
            gas_limit,
            to: TxKind::Call(contract),
            value: U256::from(77),
            data: Bytes::copy_from_slice(calldata),
            ..Default::default()
        });

        let run = |hash: H256, traced: bool| {
            let code = Code::from_bytecode_unchecked(Bytes::copy_from_slice(bytecode), hash);
            let store = Arc::new(SingleContractDb {
                sender,
                contract,
                code,
            });
            let mut db = GeneralizedDatabase::new(store);
            let mut env = Environment {
                origin: sender,
                gas_limit,
                block_gas_limit: 30_000_000,
                block_number: 22_000_123,
                chain_id: U256::from(1),
                base_fee_per_gas: U256::from(15_000_000_000u64),
                tx_max_fee_per_gas: Some(U256::from(20_000_000_000u64)),
                gas_price: U256::from(17_000_000_000u64),
                ..Default::default()
            };
            env.config.fork = Fork::Prague;
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            #[cfg(feature = "debug")]
            {
                vm.debug_mode.enabled = false;
            }
            if traced {
                vm.opcode_tracer.active = true;
                vm.opcode_tracer.cfg.disable_storage = true;
            }
            vm.prepare_execution().unwrap();
            let _ = test_probe::take();
            let ctx = if traced {
                vm.run_execution().unwrap()
            } else {
                vm.run_dispatch_fast().unwrap()
            };
            (ctx, test_probe::take())
        };

        let fused_hash = H256(ethrex_crypto::keccak::keccak_hash(bytecode));
        let (fused, _fused_probe) = run(fused_hash, false);
        let (unfused, unfused_probe) = run(H256::zero(), false);
        let (canonical, _) = run(H256::zero(), true);
        assert_eq!(unfused_probe.blocks_executed, 0);

        assert_eq!(
            fused.result, canonical.result,
            "fused vs canonical exit mismatch"
        );
        assert_eq!(
            fused.gas_used, canonical.gas_used,
            "fused vs canonical gas mismatch"
        );
        assert_eq!(
            fused.output, canonical.output,
            "fused vs canonical output mismatch"
        );
        assert_eq!(
            fused.result, unfused.result,
            "fused vs unfused exit mismatch"
        );
        assert_eq!(
            fused.gas_used, unfused.gas_used,
            "fused vs unfused gas mismatch"
        );
        assert_eq!(
            fused.output, unfused.output,
            "fused vs unfused output mismatch"
        );
    }

    #[cfg(not(feature = "perf_opcode_timings"))]
    #[test]
    fn fused_execution_matches_unfused_across_all_ops_and_gas_opcode() {
        let mut code = vec![
            0x5F, // PUSH0
            0x60, 0x07, // PUSH1 7
            0x61, 0x01, 0x23, // PUSH2 0x0123
            0x01, // ADD
            0x60, 0x05, // PUSH1 5
            0x02, // MUL
            0x60, 0x03, // PUSH1 3
            0x04, // DIV
            0x60, 0x11, // PUSH1 0x11
            0x06, // MOD
            0x80, // DUP1
            0x60, 0x02, // PUSH1 2
            0x03, // SUB
            0x90, // SWAP1
            0x10, // LT
            0x15, // ISZERO
            0x60, 0x08, // PUSH1 8
            0x1B, // SHL
            0x60, 0x04, // PUSH1 4
            0x1C, // SHR
            0x19, // NOT
            0x60, 0x02, // PUSH1 2
            0x1D, // SAR
            0x63, 0xde, 0xad, 0xbe, 0xef, // PUSH4
            0x18, // XOR
            0x30, // ADDRESS
            0x17, // OR
            0x33, // CALLER
            0x16, // AND
            0x34, // CALLVALUE
            0x01, // ADD
            0x36, // CALLDATASIZE
            0x01, // ADD
            0x38, // CODESIZE
            0x01, // ADD
            0x3D, // RETURNDATASIZE
            0x01, // ADD
            0x58, // PC
            0x01, // ADD
            0x59, // MSIZE
            0x01, // ADD
            0x60, 0x1F, // PUSH1 31
            0x1A, // BYTE
            0x5A, // GAS
            0x01, // ADD
            0x60, 0x00, // PUSH1 0
            0x52, // MSTORE
            0x60, 0x20, // PUSH1 32
            0x60, 0x00, // PUSH1 0
            0xF3, // RETURN
        ];
        code.push(0x5B);
        assert_fused_matches_unfused(&code, 100_000, &[1, 2, 3, 4, 5]);
    }

    #[cfg(not(feature = "perf_opcode_timings"))]
    #[test]
    fn fused_fallback_matches_unfused_on_oog_and_stack_underflow() {
        let oog_code = [0x60, 0x01, 0x60, 0x02, 0x01, 0x60, 0x03, 0x01, 0x00];
        assert_fused_matches_unfused(&oog_code, 21_007, &[]);
        assert_fused_matches_unfused(&oog_code, 21_011, &[]);
        assert_fused_matches_unfused(&oog_code, 21_012, &[]);

        let underflow_code = [0x60, 0x01, 0x01, 0x50, 0x60, 0x02, 0x60, 0x03, 0x00];
        assert_fused_matches_unfused(&underflow_code, 21_005, &[]);
        assert_fused_matches_unfused(&underflow_code, 100_000, &[]);

        // Real bytecode containing quickened sentinel bytes (`0xEE`, `0xEF`) both as PUSH1
        // immediates (valid) and as executed invalid opcodes must match canonical execution.
        let real_sentinel_invalid = [0x60, 0xEE, 0x60, 0xEF, 0x01, 0xEE, 0x00, 0x00];
        assert_fused_matches_unfused(&real_sentinel_invalid, 100_000, &[]);

        let real_escape_invalid = [0x60, 0x01, 0x60, 0x02, 0x01, 0xEF, 0x00, 0x00];
        assert_fused_matches_unfused(&real_escape_invalid, 100_000, &[]);
    }

    #[cfg(not(feature = "perf_opcode_timings"))]
    #[test]
    fn fused_execution_matches_unfused_across_mem_calldata_revimm_and_static_jumps() {
        // Exercises CALLDATALOAD (full, partial tail, OOB), CalldataSelector, cold+warm MSTORE/MLOAD,
        // RevSubImm/RevLtImm/RevGtImm, AndConst (mask160), CmpImmStaticJumpi, StaticJump,
        // invalid static jump (both taken -> InvalidJump and not-taken -> succeeds!).
        let code = vec![
            // Cold MSTORE(0x40, 0x80) inside compiled block (triggers MemGrow mid-block!)
            0x60, 0x80, 0x60, 0x40, 0x52, // Warm MLOAD(0x40) + RevSubImm(0x20) + MSTORE(0x00)
            0x60, 0x40, 0x51, // MLOAD(0x40) -> 0x80
            0x60, 0x20, 0x90, 0x03, // 0x80 - 0x20 = 0x60 (RevSubImm)
            0x60, 0x00, 0x52, // MSTORE(0x00, 0x60) (warm in-bounds!)
            // CalldataSelector(0)
            0x5F, 0x35, 0x60, 0xE0, 0x1C, // PUSH0; CALLDATALOAD; PUSH1 0xe0; SHR
            // Compare selector == 0xdeadbeef and jump to label
            0x63, 0xde, 0xad, 0xbe, 0xef, 0x14, // EQ
            0x60, 0x22, 0x57, // PUSH1 34; JUMPI (taken!)
            0xFE, 0xFE, 0xFE, 0xFE, 0xFE, // padding
            // offset 34 (0x22): JUMPDEST
            0x5B, // PUSH1 0x04; CALLDATALOAD (partial tail) + mask160 + MLOAD(0) + ADD
            0x60, 0x04, 0x35, 0x60, 0x01, 0x60, 0x01, 0x60, 0xA0, 0x1B, 0x03, 0x16, 0x5F, 0x51,
            0x01, // RevLtImm + CmpImmStaticJumpi (not taken, fallthrough)
            0x80, 0x60, 0x05, 0x90, 0x10, 0x60, 0x22, 0x57,
            // Store result at 0x00 and return 32 bytes
            0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
        ];
        assert_fused_matches_unfused(&code, 200_000, &[0xde, 0xad, 0xbe, 0xef, 0xca, 0xfe]);
        // Also test tight gas around MemGrow OOG (empty calldata: intrinsic = 21_000).
        let memgrow_code = [0x60, 0x80, 0x60, 0x40, 0x52, 0x60, 0x40, 0x51, 0x50, 0x00];
        assert_fused_matches_unfused(&memgrow_code, 21_017, &[]);
        assert_fused_matches_unfused(&memgrow_code, 21_018, &[]);

        // Not-taken JUMPI to INVALID destination must SUCCEED; taken JUMPI must raise InvalidJump!
        let invalid_jumpi = vec![
            0x5F, 0x35, // calldata[0]
            0x60, 0x00, 0x14, // == 0
            0x60, 0xFF, 0x57, // PUSH1 0xFF (invalid dest); JUMPI
            0x60, 0x01, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3,
        ];
        assert_fused_matches_unfused(&invalid_jumpi, 100_000, &[1u8; 32]); // not taken -> Ok
        assert_fused_matches_unfused(&invalid_jumpi, 100_000, &[0u8; 32]); // taken -> InvalidJump
    }

    #[cfg(not(feature = "perf_opcode_timings"))]
    #[test]
    fn fused_execution_matches_unfused_across_expanded_alu_env_and_calldataload() {
        let mut code = vec![
            0x5F, 0x35, 0x60, 0x04, 0x35, 0x01, 0x60, 0x01, 0x60, 0xFF, 0x1B, 0x35, 0x01, 0x60,
            0x03, 0x60, 0x11, 0x5F, 0x03, 0x05, 0x01, 0x5F, 0x19, 0x60, 0x01, 0x60, 0xFF, 0x1B,
            0x05, 0x01, 0x5F, 0x60, 0x05, 0x05, 0x01, 0x60, 0x05, 0x60, 0x11, 0x5F, 0x03, 0x07,
            0x01, 0x60, 0x05, 0x5F, 0x03, 0x60, 0x11, 0x5F, 0x03, 0x07, 0x01, 0x5F, 0x60, 0x05,
            0x07, 0x01, 0x60, 0x61, 0x5F, 0x19, 0x5F, 0x19, 0x08, 0x01, 0x5F, 0x60, 0x06, 0x60,
            0x05, 0x08, 0x01, 0x60, 0x65, 0x60, 0x02, 0x5F, 0x03, 0x5F, 0x19, 0x09, 0x01, 0x5F,
            0x60, 0x06, 0x60, 0x05, 0x09, 0x01, 0x60, 0x80, 0x5F, 0x0B, 0x01, 0x60, 0x7F, 0x5F,
            0x0B, 0x01, 0x60, 0x80, 0x60, 0x1F, 0x0B, 0x01, 0x73, 0x11, 0x22, 0x33, 0x44, 0x55,
            0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x01, 0x02, 0x03, 0x04,
            0x05, 0x18, 0x32, 0x01, 0x3A, 0x01, 0x43, 0x01, 0x46, 0x01, 0x48, 0x01, 0x5A, 0x01,
            0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3,
        ];
        let mut oog_ternary = vec![0x60, 0x07, 0x60, 0x05, 0x60, 0x03, 0x08, 0x00];
        assert_fused_matches_unfused(&code, 200_000, &[0xde, 0xad, 0xbe, 0xef, 0xca, 0xfe]);
        assert_fused_matches_unfused(&oog_ternary, 21_010, &[]);
        oog_ternary[6] = 0x09;
        assert_fused_matches_unfused(&oog_ternary, 21_010, &[]);
        code.clear();
    }

    /// 5-way Dispatcher Parity Matrix:
    /// Proves identical halt classification, gas, PC, stack, memory, output, and logs across:
    ///   1. Canonical traced interpreter (`run_execution` with `opcode_tracer.active = true`)
    ///   2. Unfused `run_dispatch_fast` (`hash = H256::zero()`, `blocks_executed == 0`)
    ///   3. Compiled BB-IR `run_dispatch_fast` (asserting `test_probe` proves compiled blocks,
    ///      terminators, and `MemGrow` bailouts actually executed)
    ///   4. Production TCO `run_dispatch_tco` (matching `lib.rs` TCO cfg predicate, asserting TCO
    ///      chains ran, covering all 7 in-place stack/memory fusions)
    ///   5. Cancellation-aware execution (`CANCEL_ATOMIC` + real mid-loop `CANCEL_CALLBACK`,
    ///      verifying exact intermediate checkpoint PC, gas, stack, memory, poll count, and clean
    ///      resume across unfused fast, compiled BB-IR fast, and TCO).
    #[cfg(not(feature = "perf_opcode_timings"))]
    #[test]
    fn dispatcher_5way_parity_matrix_proves_bb_ir_and_tco_exact_equivalence() {
        use crate::{
            db::{Database, gen_db::GeneralizedDatabase},
            environment::Environment,
            errors::{DatabaseError, TxResult},
            vm::{AtomicCancel, VM, VMType},
        };
        use bytes::Bytes;
        use ethrex_common::{
            Address,
            types::{AccountState, CodeMetadata, EIP1559Transaction, Fork, Transaction, TxKind},
        };
        use ethrex_crypto::NativeCrypto;
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        struct SingleContractDb {
            sender: Address,
            contract: Address,
            code: Code,
        }
        impl Database for SingleContractDb {
            fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
                if address == self.sender {
                    Ok(AccountState {
                        nonce: 0,
                        balance: U256::from(10_000_000_000_000_000u64),
                        storage_root: H256::zero(),
                        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                    })
                } else if address == self.contract {
                    Ok(AccountState {
                        nonce: 1,
                        balance: U256::zero(),
                        storage_root: H256::zero(),
                        code_hash: self.code.hash,
                    })
                } else {
                    Ok(AccountState::default())
                }
            }
            fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ethrex_common::types::ChainConfig, DatabaseError> {
                Ok(ethrex_common::types::ChainConfig::default())
            }
            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                if code_hash == self.code.hash {
                    Ok(self.code.clone())
                } else {
                    Ok(Code::default())
                }
            }
            fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                let len = if code_hash == self.code.hash {
                    u64::try_from(self.code.len()).unwrap()
                } else {
                    0
                };
                Ok(CodeMetadata { length: len })
            }
        }

        #[derive(Debug, PartialEq, Eq)]
        struct Snapshot {
            result: TxResult,
            gas_used: u64,
            gas_remaining: i64,
            pc: usize,
            stack: Vec<U256>,
            memory: Vec<u8>,
            output: Bytes,
            logs_len: usize,
        }

        #[derive(Clone, Copy)]
        enum Mode {
            Traced,
            UnfusedFast,
            CompiledBbIrFast,
            #[cfg(all(
                feature = "nightly-tco",
                not(feature = "perf_opcode_timings"),
                not(target_os = "zkvm"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            Tco,
            FastCancelCallback,
            FastCancelAtomic,
            #[cfg(all(
                feature = "nightly-tco",
                not(feature = "perf_opcode_timings"),
                not(target_os = "zkvm"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            TcoCancelCallback,
            #[cfg(all(
                feature = "nightly-tco",
                not(feature = "perf_opcode_timings"),
                not(target_os = "zkvm"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            TcoCancelAtomic,
        }

        let sender = Address::from_low_u64_be(0x3001);
        let contract = Address::from_low_u64_be(0x4002);

        let run_mode = |label: &str,
                        fork: Fork,
                        bytecode: &[u8],
                        gas_limit: u64,
                        calldata: &[u8],
                        mode: Mode|
         -> (Snapshot, test_probe::BbProbe) {
            let hash = match mode {
                Mode::UnfusedFast => H256::zero(),
                _ => H256(ethrex_crypto::keccak::keccak_hash(bytecode)),
            };
            let code = Code::from_bytecode_unchecked(Bytes::copy_from_slice(bytecode), hash);
            let store = Arc::new(SingleContractDb {
                sender,
                contract,
                code,
            });
            let mut db = GeneralizedDatabase::new(store);
            let mut env = Environment {
                origin: sender,
                gas_limit,
                block_gas_limit: 30_000_000,
                block_number: 22_000_123,
                chain_id: U256::from(1),
                base_fee_per_gas: U256::from(15_000_000_000u64),
                tx_max_fee_per_gas: Some(U256::from(20_000_000_000u64)),
                gas_price: U256::from(17_000_000_000u64),
                ..Default::default()
            };
            env.config.fork = fork;
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: U256::from(0u64),
                max_fee_per_gas: U256::from(1u64),
                gas_limit,
                to: TxKind::Call(contract),
                value: U256::from(77),
                data: Bytes::copy_from_slice(calldata),
                ..Default::default()
            });
            let cancel_flag = AtomicBool::new(false);
            let cancel_cb = || false;
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            #[cfg(feature = "debug")]
            {
                vm.debug_mode.enabled = false;
            }
            match mode {
                Mode::Traced => {
                    vm.opcode_tracer.active = true;
                    vm.opcode_tracer.cfg.disable_storage = true;
                }
                Mode::FastCancelCallback => vm.cancel_check = Some(&cancel_cb),
                Mode::FastCancelAtomic => {
                    vm.cancel_atomic = Some(AtomicCancel::from_flag(&cancel_flag));
                }
                #[cfg(all(
                    feature = "nightly-tco",
                    not(feature = "perf_opcode_timings"),
                    not(target_os = "zkvm"),
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))]
                Mode::TcoCancelCallback => vm.cancel_check = Some(&cancel_cb),
                #[cfg(all(
                    feature = "nightly-tco",
                    not(feature = "perf_opcode_timings"),
                    not(target_os = "zkvm"),
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))]
                Mode::TcoCancelAtomic => {
                    vm.cancel_atomic = Some(AtomicCancel::from_flag(&cancel_flag));
                }
                _ => {}
            }
            vm.prepare_execution().unwrap();
            let _ = test_probe::take();
            let ctx = match mode {
                Mode::Traced => vm.run_execution().unwrap(),
                Mode::UnfusedFast
                | Mode::CompiledBbIrFast
                | Mode::FastCancelCallback
                | Mode::FastCancelAtomic => vm.run_dispatch_fast().unwrap(),
                #[cfg(all(
                    feature = "nightly-tco",
                    not(feature = "perf_opcode_timings"),
                    not(target_os = "zkvm"),
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))]
                Mode::Tco | Mode::TcoCancelCallback | Mode::TcoCancelAtomic => {
                    let _ = crate::tco_dispatch::test_probe::take();
                    let res = vm.run_dispatch_tco().unwrap();
                    let probe = crate::tco_dispatch::test_probe::take();
                    assert!(
                        probe.chains > 0,
                        "{label}: TCO mode did not execute any TCO chain"
                    );
                    res
                }
            };
            let bb_probe = test_probe::take();
            if matches!(mode, Mode::UnfusedFast) {
                assert!(
                    vm.current_call_frame.basic_blocks.is_none(),
                    "{label}: unfused fast unexpectedly populated basic_blocks"
                );
                assert_eq!(bb_probe.blocks_executed, 0);
            }
            let stack = vm.current_call_frame.stack.as_slice().to_vec();
            let memory = vm.current_call_frame.memory.live_bytes();
            let gas_remaining = vm.current_call_frame.gas_remaining;
            let pc = vm.current_call_frame.pc;
            let logs_len = vm.substate.logs_len();
            (
                Snapshot {
                    result: ctx.result,
                    gas_used: ctx.gas_used,
                    gas_remaining,
                    pc,
                    stack,
                    memory,
                    output: ctx.output.into_bytes(),
                    logs_len,
                },
                bb_probe,
            )
        };

        // 1) Program with symbolic JUMPDEST label exercising warm compiled BB-IR (without early
        //    MemGrow bailout), static jump terminator, JUMPDEST-start compiled block, AND all 7
        //    in-place TCO fusions (DUP2+MSTORE, DUP2+AND, DUP2+ADD, DUP1+MLOAD, SWAP1+SWAP2,
        //    SWAP1+DUP2, SWAP3+POP).
        let mut rich_program: Vec<u8> = vec![
            // Expand memory to 128B first, then break block with GASLIMIT+POP so the following
            // warm-memory compiled block executes cleanly without MemGrow bailout.
            0x61, 0x12, 0x34, 0x60, 0x60, 0x52, 0x45, 0x50,
            // Warm compiled block: DUP2+MSTORE, DUP1+MLOAD, DUP2+ADD, DUP2+AND,
            // SWAP1+SWAP2, SWAP1+DUP2, SWAP3+POP, CalldataSelector, EQ + static JUMPI.
            0x60, 0x20, 0x61, 0xAB, 0xCD, 0x81, 0x52, // mem[0x20]=0xABCD, stack=[0x20]
            0x80, 0x51, // stack=[0xABCD, 0x20]
            0x81, 0x01, // stack=[0xABED, 0x20]
            0x81, 0x16, // stack=[0x20, 0x20]
            0x60, 0x11, 0x60, 0x22, 0x60, 0x33, // stack=[0x33, 0x22, 0x11, 0x20, 0x20]
            0x90, 0x91, // SWAP1+SWAP2 -> [0x11, 0x33, 0x22, 0x20, 0x20]
            0x90, 0x81, // SWAP1+DUP2  -> [0x11, 0x33, 0x11, 0x22, 0x20, 0x20]
            0x92, 0x50, // SWAP3+POP   -> [0x33, 0x11, 0x11, 0x20, 0x20]
            0x5F, 0x35, 0x60, 0xE0, 0x1C, // selector 0xdeadbeef
            0x63, 0xde, 0xad, 0xbe, 0xef, 0x14, // EQ -> 1
            0x60, 0x00, // PUSH1 <dest_pc> (patched symbolically below)
        ];
        let dest_patch_idx = rich_program.len() - 1;
        rich_program.extend_from_slice(&[
            0x57, // JUMPI
            0xFE, 0xFE, 0xFE, // unreachable on matching selector
        ]);
        let dest_pc = rich_program.len();
        rich_program[dest_patch_idx] = u8::try_from(dest_pc).unwrap();
        rich_program.extend_from_slice(&[
            // JUMPDEST-start compiled block: combine 0x33 + 0x11 + 0x11 + 0x20 = 0x75,
            // mask160, store at 0x00, return 32 bytes.
            0x5B, 0x01, 0x01, 0x01, 0x60, 0x01, 0x60, 0x01, 0x60, 0xA0, 0x1B, 0x03, 0x16, 0x60,
            0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3,
        ]);
        let rich_table = BasicBlockTable::analyze(&rich_program).unwrap();
        assert!(
            rich_table.get(dest_pc).is_some(),
            "JUMPDEST at dest_pc must start a compiled block"
        );

        // 2) Cold-memory grow through DUP2+MSTORE and DUP1+MLOAD + tight OOG boundaries.
        let dup_mem_grow = vec![
            0x60, 0x40, 0x60, 0x99, 0x81, 0x52, // DUP2+MSTORE growing memory 0 -> 96B
            0x80, 0x51, // DUP1+MLOAD in-bounds
            0x60, 0x80, 0x80, 0x51, // DUP1+MLOAD growing memory 96 -> 160B
            0x01, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3,
        ];

        // 3) Underflow / overflow / InvalidJump / raw executed 0xEE & 0xEF sentinels.
        let swap1_swap2_underflow = vec![0x60, 0x01, 0x60, 0x02, 0x90, 0x91, 0x00, 0x00];
        let swap3_pop_underflow = vec![0x60, 0x01, 0x60, 0x02, 0x60, 0x03, 0x92, 0x50, 0x00];
        let sentinel_0xee_executed = vec![0x60, 0xEE, 0x60, 0xEF, 0x01, 0xEE, 0x00, 0x00];
        let sentinel_0xef_executed = vec![0x60, 0xEE, 0x60, 0xEF, 0x01, 0xEF, 0x00, 0x00];
        let invalid_jumpi = vec![
            0x5F, 0x35, 0x60, 0x00, 0x14, 0x60, 0xFF, 0x57, 0x60, 0x07, 0x60, 0x00, 0x52, 0x60,
            0x20, 0x60, 0x00, 0xF3,
        ];
        // Depth-1024 boundary for SWAP1+DUP2 (1024 pushes -> SWAP1 ok, DUP2 StackOverflow!).
        let mut overflow_swap1_dup2 = vec![0x5F; 1024];
        overflow_swap1_dup2.extend_from_slice(&[0x90, 0x81, 0x00]);
        // Depth-1023 boundary for DUP2+MSTORE / DUP1+MLOAD (1023 pushes -> peak 1024 ok!).
        let mut depth1023_dup_mem = vec![0x5F; 1023];
        depth1023_dup_mem.extend_from_slice(&[0x81, 0x52, 0x80, 0x51, 0x00]);

        type ParityCase<'a> = (&'a str, &'a [u8], u64, &'a [u8]);
        let cases: &[ParityCase<'_>] = &[
            (
                "rich_program",
                &rich_program,
                200_000,
                &[0xde, 0xad, 0xbe, 0xef, 1, 2],
            ),
            ("rich_tight_oog_1", &rich_program, 21_020, &[]),
            ("rich_tight_oog_2", &rich_program, 21_035, &[]),
            ("dup_mem_grow_ok", &dup_mem_grow, 200_000, &[]),
            ("dup_mem_grow_oog_1", &dup_mem_grow, 21_015, &[]),
            ("dup_mem_grow_oog_2", &dup_mem_grow, 21_020, &[]),
            ("dup_mem_grow_oog_3", &dup_mem_grow, 21_032, &[]),
            (
                "swap1_swap2_underflow",
                &swap1_swap2_underflow,
                100_000,
                &[],
            ),
            ("swap3_pop_underflow", &swap3_pop_underflow, 100_000, &[]),
            (
                "sentinel_0xEE_executed",
                &sentinel_0xee_executed,
                100_000,
                &[],
            ),
            (
                "sentinel_0xEF_executed",
                &sentinel_0xef_executed,
                100_000,
                &[],
            ),
            (
                "invalid_jumpi_not_taken",
                &invalid_jumpi,
                100_000,
                &[1u8; 32],
            ),
            ("invalid_jumpi_taken", &invalid_jumpi, 100_000, &[0u8; 32]),
            ("overflow_swap1_dup2", &overflow_swap1_dup2, 200_000, &[]),
            ("depth1023_dup_mem", &depth1023_dup_mem, 200_000, &[]),
        ];

        #[cfg(miri)]
        let forks: &[Fork] = &[Fork::Osaka];
        #[cfg(not(miri))]
        let forks: &[Fork] = &[
            Fork::Shanghai,
            Fork::Cancun,
            Fork::Prague,
            Fork::Osaka,
            Fork::Amsterdam,
        ];
        for &fork in forks {
            for &(label, bc, gas_limit, cd) in cases {
                let (canonical, _) = run_mode(label, fork, bc, gas_limit, cd, Mode::Traced);
                if label == "rich_program" {
                    assert!(
                        matches!(canonical.result, TxResult::Success),
                        "rich_program must succeed and execute the destination block ({fork:?})"
                    );
                    assert_eq!(
                        U256::from_big_endian(&canonical.output),
                        U256::from(0x33u64 + 0x11 + 0x11 + 0x20),
                        "rich_program returned unexpected arithmetic result"
                    );
                }
                let modes: &[(&str, Mode)] = &[
                    ("unfused_fast", Mode::UnfusedFast),
                    ("compiled_bb_ir_fast", Mode::CompiledBbIrFast),
                    ("fast_cancel_cb", Mode::FastCancelCallback),
                    ("fast_cancel_atomic", Mode::FastCancelAtomic),
                    #[cfg(all(
                        feature = "nightly-tco",
                        not(feature = "perf_opcode_timings"),
                        not(target_os = "zkvm"),
                        any(target_arch = "x86_64", target_arch = "aarch64")
                    ))]
                    ("tco", Mode::Tco),
                    #[cfg(all(
                        feature = "nightly-tco",
                        not(feature = "perf_opcode_timings"),
                        not(target_os = "zkvm"),
                        any(target_arch = "x86_64", target_arch = "aarch64")
                    ))]
                    ("tco_cancel_cb", Mode::TcoCancelCallback),
                    #[cfg(all(
                        feature = "nightly-tco",
                        not(feature = "perf_opcode_timings"),
                        not(target_os = "zkvm"),
                        any(target_arch = "x86_64", target_arch = "aarch64")
                    ))]
                    ("tco_cancel_atomic", Mode::TcoCancelAtomic),
                ];
                for &(mname, mode) in modes {
                    let (got, bb_probe) = run_mode(label, fork, bc, gas_limit, cd, mode);
                    if matches!(mode, Mode::CompiledBbIrFast) {
                        if label == "rich_program" {
                            assert!(
                                bb_probe.completed_blocks >= 2,
                                "rich_program must complete warm + JUMPDEST compiled blocks (probe={bb_probe:?})"
                            );
                            assert!(
                                bb_probe.completed_at(dest_pc),
                                "rich_program must execute compiled JUMPDEST block at dest_pc={dest_pc} (probe={bb_probe:?})"
                            );
                            assert!(
                                bb_probe.terminators_evaluated >= 1,
                                "rich_program must evaluate compiled static-jump terminator"
                            );
                        } else if label == "dup_mem_grow_ok" {
                            assert!(
                                bb_probe.mem_grow_bailouts >= 1,
                                "dup_mem_grow_ok must exercise mid-block MemGrow bailout"
                            );
                        }
                    }
                    let is_tco_deferred_oog = {
                        #[cfg(all(
                            feature = "nightly-tco",
                            not(feature = "perf_opcode_timings"),
                            not(target_os = "zkvm"),
                            any(target_arch = "x86_64", target_arch = "aarch64")
                        ))]
                        {
                            matches!(
                                mode,
                                Mode::Tco | Mode::TcoCancelCallback | Mode::TcoCancelAtomic
                            ) && matches!(
                                canonical.result,
                                TxResult::Revert(crate::errors::VMError::ExceptionalHalt(
                                    crate::errors::ExceptionalHalt::OutOfGas
                                ))
                            )
                        }
                        #[cfg(not(all(
                            feature = "nightly-tco",
                            not(feature = "perf_opcode_timings"),
                            not(target_os = "zkvm"),
                            any(target_arch = "x86_64", target_arch = "aarch64")
                        )))]
                        {
                            false
                        }
                    };
                    if is_tco_deferred_oog {
                        assert_eq!(
                            got.result, canonical.result,
                            "{label} ({fork:?}) {mname} result"
                        );
                        assert_eq!(
                            got.gas_used, canonical.gas_used,
                            "{label} ({fork:?}) {mname} gas_used"
                        );
                        assert_eq!(
                            got.gas_remaining, canonical.gas_remaining,
                            "{label} ({fork:?}) {mname} gas_rem"
                        );
                        assert_eq!(
                            got.memory, canonical.memory,
                            "{label} ({fork:?}) {mname} memory"
                        );
                        assert_eq!(
                            got.output, canonical.output,
                            "{label} ({fork:?}) {mname} output"
                        );
                        assert_eq!(
                            got.logs_len, canonical.logs_len,
                            "{label} ({fork:?}) {mname} logs"
                        );
                    } else {
                        assert_eq!(
                            got, canonical,
                            "5-way parity mismatch on {label} ({fork:?}) in mode {mname}"
                        );
                    }
                }
            }
        }

        // Live mid-loop cancellation (BOTH CANCEL_CALLBACK cancelling on the 2nd jump poll AND
        // CANCEL_ATOMIC) with exact intermediate checkpoint state verification (pc, gas_remaining,
        // stack, memory, poll count) before resuming across unfused fast, compiled BB-IR fast,
        // and TCO.
        let loop_code = vec![
            0x60, 0x04, // 0..2: counter = 4
            0x5B, // 2: JUMPDEST
            0x60, 0x01, 0x90, 0x03, // 3..7: counter - 1
            0x80, 0x60, 0x02, 0x57, // 7..11: DUP1; PUSH1 2; JUMPI
            0x60, 0x2A, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3,
        ];
        let (expected_loop, _) =
            run_mode("loop", Fork::Osaka, &loop_code, 200_000, &[], Mode::Traced);
        assert!(matches!(expected_loop.result, TxResult::Success));
        assert_eq!(
            U256::from_big_endian(&expected_loop.output),
            U256::from(0x2Au64)
        );

        #[derive(Debug, PartialEq, Eq)]
        struct CancelCheckpoint {
            pc: usize,
            gas_remaining: i64,
            stack: Vec<U256>,
            memory: Vec<u8>,
            polls: usize,
        }

        #[derive(Clone, Copy)]
        enum CancelEngine {
            UnfusedFast,
            CompiledBbIrFast,
            #[cfg(all(
                feature = "nightly-tco",
                not(feature = "perf_opcode_timings"),
                not(target_os = "zkvm"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            Tco,
        }

        let run_callback_cancel = |engine: CancelEngine| -> CancelCheckpoint {
            let hash = match engine {
                CancelEngine::UnfusedFast => H256::zero(),
                _ => H256(ethrex_crypto::keccak::keccak_hash(&loop_code)),
            };
            let code = Code::from_bytecode_unchecked(Bytes::copy_from_slice(&loop_code), hash);
            let store = Arc::new(SingleContractDb {
                sender,
                contract,
                code,
            });
            let mut db = GeneralizedDatabase::new(store);
            let mut env = Environment {
                origin: sender,
                gas_limit: 200_000,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            env.config.fork = Fork::Osaka;
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: U256::from(0u64),
                max_fee_per_gas: U256::from(1u64),
                gas_limit: 200_000,
                to: TxKind::Call(contract),
                ..Default::default()
            });
            let polls = AtomicUsize::new(0);
            let cancel_at = AtomicUsize::new(2);
            let cb = || {
                let n = polls.fetch_add(1, AtomicOrdering::Relaxed) + 1;
                n == cancel_at.load(AtomicOrdering::Relaxed)
            };
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            #[cfg(feature = "debug")]
            {
                vm.debug_mode.enabled = false;
            }
            vm.cancel_check = Some(&cb);
            vm.prepare_execution().unwrap();
            let _ = test_probe::take();
            let err = match engine {
                CancelEngine::UnfusedFast | CancelEngine::CompiledBbIrFast => {
                    vm.run_dispatch_fast().unwrap_err()
                }
                #[cfg(all(
                    feature = "nightly-tco",
                    not(feature = "perf_opcode_timings"),
                    not(target_os = "zkvm"),
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))]
                CancelEngine::Tco => vm.run_dispatch_tco().unwrap_err(),
            };
            assert!(format!("{err:?}").contains("execution cancelled"));
            let bb_probe = test_probe::take();
            if matches!(engine, CancelEngine::CompiledBbIrFast) {
                assert!(
                    bb_probe.blocks_executed >= 2,
                    "compiled BB-IR fast must execute compiled loop body even under CANCEL_CALLBACK"
                );
            }
            let ckpt = CancelCheckpoint {
                pc: vm.current_call_frame.pc,
                gas_remaining: vm.current_call_frame.gas_remaining,
                stack: vm.current_call_frame.stack.as_slice().to_vec(),
                memory: vm.current_call_frame.memory.live_bytes(),
                polls: polls.load(AtomicOrdering::Relaxed),
            };
            // Disable further cancellation and resume cleanly.
            cancel_at.store(usize::MAX, AtomicOrdering::Relaxed);
            let ctx = match engine {
                CancelEngine::UnfusedFast | CancelEngine::CompiledBbIrFast => {
                    vm.run_dispatch_fast().unwrap()
                }
                #[cfg(all(
                    feature = "nightly-tco",
                    not(feature = "perf_opcode_timings"),
                    not(target_os = "zkvm"),
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))]
                CancelEngine::Tco => vm.run_dispatch_tco().unwrap(),
            };
            assert_eq!(ctx.result, expected_loop.result);
            assert_eq!(ctx.gas_used, expected_loop.gas_used);
            assert_eq!(ctx.output.into_bytes(), expected_loop.output);
            assert_eq!(
                vm.current_call_frame.stack.as_slice(),
                expected_loop.stack.as_slice()
            );
            assert_eq!(
                vm.current_call_frame.memory.live_bytes(),
                expected_loop.memory
            );
            ckpt
        };

        let cb_unfused = run_callback_cancel(CancelEngine::UnfusedFast);
        let cb_compiled = run_callback_cancel(CancelEngine::CompiledBbIrFast);
        assert_eq!(
            cb_compiled, cb_unfused,
            "compiled BB-IR vs unfused callback cancel checkpoint"
        );
        assert_eq!(
            cb_compiled,
            CancelCheckpoint {
                pc: 10,
                gas_remaining: 178_955,
                stack: vec![U256::from(2u64), U256::from(2u64), U256::from(2u64)],
                memory: Vec::new(),
                polls: 2,
            },
            "exact callback cancel checkpoint on 2nd taken jump"
        );
        #[cfg(all(
            feature = "nightly-tco",
            not(feature = "perf_opcode_timings"),
            not(target_os = "zkvm"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            let cb_tco = run_callback_cancel(CancelEngine::Tco);
            assert_eq!(
                cb_tco, cb_unfused,
                "TCO vs unfused callback cancel checkpoint"
            );
        }

        // Also test live CANCEL_ATOMIC checkpoint parity & clean resume (asserting exact
        // intermediate checkpoints for unfused fast, compiled BB-IR fast, AND TCO's fusion-entry
        // checkpoint, plus full resumed stack & memory equality).
        let run_atomic_cancel = |engine: CancelEngine| -> CancelCheckpoint {
            let hash = match engine {
                CancelEngine::UnfusedFast => H256::zero(),
                _ => H256(ethrex_crypto::keccak::keccak_hash(&loop_code)),
            };
            let code = Code::from_bytecode_unchecked(Bytes::copy_from_slice(&loop_code), hash);
            let store = Arc::new(SingleContractDb {
                sender,
                contract,
                code,
            });
            let mut db = GeneralizedDatabase::new(store);
            let mut env = Environment {
                origin: sender,
                gas_limit: 200_000,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            env.config.fork = Fork::Osaka;
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: U256::from(0u64),
                max_fee_per_gas: U256::from(1u64),
                gas_limit: 200_000,
                to: TxKind::Call(contract),
                ..Default::default()
            });
            let flag = AtomicBool::new(true);
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            #[cfg(feature = "debug")]
            {
                vm.debug_mode.enabled = false;
            }
            vm.cancel_atomic = Some(AtomicCancel::from_flag(&flag));
            vm.prepare_execution().unwrap();
            let _ = test_probe::take();
            let err = match engine {
                CancelEngine::UnfusedFast | CancelEngine::CompiledBbIrFast => {
                    vm.run_dispatch_fast().unwrap_err()
                }
                #[cfg(all(
                    feature = "nightly-tco",
                    not(feature = "perf_opcode_timings"),
                    not(target_os = "zkvm"),
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))]
                CancelEngine::Tco => vm.run_dispatch_tco().unwrap_err(),
            };
            assert!(format!("{err:?}").contains("execution cancelled"));
            let bb_probe = test_probe::take();
            if matches!(engine, CancelEngine::CompiledBbIrFast) {
                assert!(
                    bb_probe.completed_blocks >= 1,
                    "compiled BB-IR fast must execute compiled loop body before atomic cancel"
                );
            }
            let ckpt = CancelCheckpoint {
                pc: vm.current_call_frame.pc,
                gas_remaining: vm.current_call_frame.gas_remaining,
                stack: vm.current_call_frame.stack.as_slice().to_vec(),
                memory: vm.current_call_frame.memory.live_bytes(),
                polls: 1,
            };
            flag.store(false, AtomicOrdering::Relaxed);
            let ctx = match engine {
                CancelEngine::UnfusedFast | CancelEngine::CompiledBbIrFast => {
                    vm.run_dispatch_fast().unwrap()
                }
                #[cfg(all(
                    feature = "nightly-tco",
                    not(feature = "perf_opcode_timings"),
                    not(target_os = "zkvm"),
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))]
                CancelEngine::Tco => vm.run_dispatch_tco().unwrap(),
            };
            assert_eq!(ctx.result, expected_loop.result);
            assert_eq!(ctx.gas_used, expected_loop.gas_used);
            assert_eq!(ctx.output.into_bytes(), expected_loop.output);
            assert_eq!(
                vm.current_call_frame.stack.as_slice(),
                expected_loop.stack.as_slice()
            );
            assert_eq!(
                vm.current_call_frame.memory.live_bytes(),
                expected_loop.memory
            );
            ckpt
        };

        let at_unfused = run_atomic_cancel(CancelEngine::UnfusedFast);
        let at_compiled = run_atomic_cancel(CancelEngine::CompiledBbIrFast);
        assert_eq!(
            at_compiled, at_unfused,
            "compiled BB-IR vs unfused atomic cancel checkpoint"
        );
        assert_eq!(
            at_compiled,
            CancelCheckpoint {
                pc: 10,
                gas_remaining: 178_981,
                stack: vec![U256::from(2u64), U256::from(3u64), U256::from(3u64)],
                memory: Vec::new(),
                polls: 1,
            },
            "exact fast-dispatch atomic cancel checkpoint at JUMPI"
        );
        #[cfg(all(
            feature = "nightly-tco",
            not(feature = "perf_opcode_timings"),
            not(target_os = "zkvm"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            let at_tco = run_atomic_cancel(CancelEngine::Tco);
            assert_eq!(
                at_tco,
                CancelCheckpoint {
                    pc: 8,
                    gas_remaining: 178_984,
                    stack: vec![U256::from(3u64), U256::from(3u64)],
                    memory: Vec::new(),
                    polls: 1,
                },
                "exact TCO fusion-entry atomic cancel checkpoint at PUSH1+JUMPI"
            );
        }
    }

    /// Exercises cold `MSTORE` -> non-BB warm `PUSH1+MSTORE` / `MSTORE` / `MLOAD` ->
    /// compiled `JUMPDEST; PUSH1 0x20; MLOAD; ...; MSTORE; MLOAD` -> non-BB `PUSH1+MLOAD`
    /// in a single `run_dispatch_fast` invocation to verify `memory.cached_base` provenance
    /// under both Miri Tree Borrows and Stacked Borrows.
    #[cfg(not(feature = "perf_opcode_timings"))]
    #[test]
    fn miri_cached_memory_fast_dispatch_and_compiled_blocks_interleaved() {
        use crate::{
            Environment,
            db::{Database, gen_db::GeneralizedDatabase},
            errors::DatabaseError,
            vm::{VM, VMType},
        };
        use bytes::Bytes;
        use ethrex_common::{
            Address,
            types::{
                AccountState, ChainConfig, CodeMetadata, EIP1559Transaction, Fork, Transaction,
                TxKind,
            },
        };
        use ethrex_crypto::NativeCrypto;

        struct SingleContractDb {
            sender: Address,
            contract: Address,
            code: Code,
        }
        impl Database for SingleContractDb {
            fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                if addr == self.sender {
                    Ok(AccountState {
                        nonce: 0,
                        balance: U256::from(10u64.pow(18)),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                    })
                } else if addr == self.contract {
                    Ok(AccountState {
                        nonce: 1,
                        balance: U256::zero(),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: self.code.hash,
                    })
                } else {
                    Ok(AccountState::default())
                }
            }
            fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                if code_hash == self.code.hash {
                    Ok(self.code.clone())
                } else {
                    Ok(Code::default())
                }
            }
            fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                let len = if code_hash == self.code.hash {
                    u64::try_from(self.code.len()).unwrap()
                } else {
                    0
                };
                Ok(CodeMetadata { length: len })
            }
        }

        // Every non-BB memory sequence has at most 2 fusible ops between `0x45` (`GASLIMIT`, never
        // fused), so `BasicBlockTable` strictly leaves the pre- and post-regions unfused while
        // compiling the middle `JUMPDEST` block.
        let mut code = vec![
            0x45, 0x60, 0x40, 0x52, // cold MSTORE(0x40, gaslimit) -> grows memory to 96B
            0x45, 0x60, 0x20, 0x52, // unfused warm PUSH1+MSTORE(0x20, gaslimit)
            0x45, 0x60, 0x00, 0x52, // unfused warm PUSH1+MSTORE(0x00, gaslimit)
            0x45, 0x60, 0x00, 0x51, // unfused warm PUSH1+MLOAD(0x00)
            0x45, 0x50, // break before JUMPDEST
        ];
        let compiled_pc = code.len();
        code.extend_from_slice(&[
            // Compiled JUMPDEST block: loads 0x00 (gaslimit), adds 0x22, stores at 0x00, loads back.
            0x5B, 0x60, 0x00, 0x51, 0x60, 0x22, 0x01, 0x60, 0x00, 0x52, 0x60, 0x00, 0x51,
        ]);
        let post_warm_mload_pc = code.len() + 1;
        code.extend_from_slice(&[
            // Unfused warm PUSH1+MLOAD(0x00) after compiled block, then unfused RETURN(0x00, 0x20).
            0x45, 0x60, 0x00, 0x51, 0x45, 0x60, 0x20, 0x60, 0x00, 0xF3,
        ]);

        let table = BasicBlockTable::analyze(&code).unwrap();
        assert!(
            !(0..compiled_pc).any(|p| table.get(p).is_some()),
            "pre-compiled warm memory ops must stay unfused to exercise non-BB fast-dispatch paths"
        );
        assert!(
            table.get(compiled_pc).is_some(),
            "JUMPDEST at compiled_pc={compiled_pc} must compile into a basic block"
        );
        assert!(
            !(post_warm_mload_pc..code.len()).any(|p| table.get(p).is_some()),
            "post-compiled warm memory op must stay unfused"
        );

        let sender = Address::from_low_u64_be(0x1001);
        let contract = Address::from_low_u64_be(0x2002);
        let hash = H256(ethrex_crypto::keccak::keccak_hash(&code));
        let store = Arc::new(SingleContractDb {
            sender,
            contract,
            code: Code::from_bytecode_unchecked(Bytes::from(code.clone()), hash),
        });
        let mut db = GeneralizedDatabase::new(store);
        let mut env = Environment {
            origin: sender,
            gas_limit: 200_000,
            block_gas_limit: 30_000_000,
            ..Default::default()
        };
        env.config.fork = Fork::Osaka;
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: U256::from(0u64),
            max_fee_per_gas: U256::from(1u64),
            gas_limit: 200_000,
            to: TxKind::Call(contract),
            ..Default::default()
        });
        let mut vm = VM::new(
            env,
            &mut db,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &NativeCrypto,
            None,
        )
        .unwrap();
        #[cfg(feature = "debug")]
        {
            vm.debug_mode.enabled = false;
        }
        vm.prepare_execution().unwrap();
        let _ = test_probe::take();
        let ctx = vm.run_dispatch_fast().unwrap();
        let bb_probe = test_probe::take();
        assert!(ctx.is_success());
        assert_eq!(
            U256::from_big_endian(&ctx.output),
            U256::from(30_000_000u64 + 0x22)
        );
        assert_eq!(
            bb_probe.completed_blocks, 1,
            "expected exactly the single middle compiled JUMPDEST block (probe={bb_probe:?})"
        );
        assert!(
            bb_probe.completed_at(compiled_pc),
            "compiled JUMPDEST block at pc={compiled_pc} did not run (probe={bb_probe:?})"
        );
        assert_fused_matches_unfused(&code, 200_000, &[]);
    }

    /// Forces a compiled basic block with `CallData::CallerMemory` (as in nested `CALL` frames)
    /// to verify `CompiledBodyExit::CalldataBail` stack reconstruction and exact canonical parity.
    #[cfg(not(feature = "perf_opcode_timings"))]
    #[test]
    fn compiled_calldata_bailout_caller_memory_matches_canonical() {
        use crate::{
            Environment,
            db::{Database, gen_db::GeneralizedDatabase},
            errors::DatabaseError,
            memory::Memory,
            vm::{VM, VMType},
        };
        use bytes::Bytes;
        use ethrex_common::{
            Address,
            types::{
                AccountState, ChainConfig, CodeMetadata, EIP1559Transaction, Fork, Transaction,
                TxKind,
            },
        };
        use ethrex_crypto::NativeCrypto;

        struct SingleContractDb {
            sender: Address,
            contract: Address,
            code: Code,
        }
        impl Database for SingleContractDb {
            fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                if addr == self.sender {
                    Ok(AccountState {
                        nonce: 0,
                        balance: U256::from(10u64.pow(18)),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                    })
                } else if addr == self.contract {
                    Ok(AccountState {
                        nonce: 1,
                        balance: U256::zero(),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: self.code.hash,
                    })
                } else {
                    Ok(AccountState::default())
                }
            }
            fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                if code_hash == self.code.hash {
                    Ok(self.code.clone())
                } else {
                    Ok(Code::default())
                }
            }
            fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                let len = if code_hash == self.code.hash {
                    u64::try_from(self.code.len()).unwrap()
                } else {
                    0
                };
                Ok(CodeMetadata { length: len })
            }
        }

        // Exercises BOTH `CalldataSelector` (`PUSH0; CALLDATALOAD; PUSH1 0xE0; SHR`) and
        // `CalldataLoadImm` (`PUSH1 0x04; CALLDATALOAD`) inside compiled blocks.
        let code = vec![
            0x5F, 0x35, 0x60, 0xE0, 0x1C, // selector = 0xdeadbeef
            0x60, 0x04, 0x35, // word at offset 4
            0x01, // selector + word
            0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3,
        ];
        assert!(BasicBlockTable::analyze(&code).is_some());

        let mut payload = vec![0xde, 0xad, 0xbe, 0xef];
        payload.extend_from_slice(&[0u8; 31]);
        payload.push(0x11);

        let sender = Address::from_low_u64_be(0x1001);
        let contract = Address::from_low_u64_be(0x2002);
        let hash = H256(ethrex_crypto::keccak::keccak_hash(&code));
        let make_run = |traced: bool| {
            let store = Arc::new(SingleContractDb {
                sender,
                contract,
                code: Code::from_bytecode_unchecked(Bytes::from(code.clone()), hash),
            });
            let mut db = GeneralizedDatabase::new(store);
            let mut env = Environment {
                origin: sender,
                gas_limit: 200_000,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            env.config.fork = Fork::Osaka;
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: U256::from(0u64),
                max_fee_per_gas: U256::from(1u64),
                gas_limit: 200_000,
                to: TxKind::Call(contract),
                data: Bytes::from(payload.clone()),
                ..Default::default()
            });
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            #[cfg(feature = "debug")]
            {
                vm.debug_mode.enabled = false;
            }
            if traced {
                vm.opcode_tracer.active = true;
                vm.opcode_tracer.cfg.disable_storage = true;
            }
            vm.prepare_execution().unwrap();
            // Replace owned calldata with a `CallData::CallerMemory` slice backed by a shared
            // parent `Memory` buffer so compiled `CALLDATALOAD` / `CalldataSelector` must take
            // `CompiledBodyExit::CalldataBail`.
            let mut caller_mem = Memory::new();
            caller_mem.store_data(32, &payload).unwrap();
            vm.current_call_frame.calldata = caller_mem.calldata_view(32, payload.len()).unwrap();
            let _ = test_probe::take();
            let ctx = if traced {
                vm.run_execution().unwrap()
            } else {
                vm.run_dispatch_fast().unwrap()
            };
            (ctx, test_probe::take())
        };

        let (canonical, _) = make_run(true);
        let (compiled, probe) = make_run(false);
        assert!(canonical.is_success());
        assert_eq!(compiled.result, canonical.result);
        assert_eq!(compiled.gas_used, canonical.gas_used);
        assert_eq!(compiled.output, canonical.output);
        assert_eq!(
            U256::from_big_endian(&compiled.output),
            U256::from(0xdead_beef_u64 + 0x11)
        );
        assert!(
            probe.calldata_bailouts >= 1,
            "expected compiled CalldataBail on CallData::CallerMemory (probe={probe:?})"
        );
    }

    /// A table compiled at one fork must never be served at another, from any cache level.
    #[test]
    fn compiled_tables_are_cached_per_fork() {
        fn address(code: &Code, fork: Fork) -> usize {
            let handle = get_or_compile(code, fork).unwrap();
            std::ptr::from_ref(handle.as_table()).addr()
        }
        let compile = |tag: u8| {
            // PUSH1 tag; PUSH1 0x37; ADD; PUSH1 0; MSTORE; PUSH1 0x20; PUSH1 0; RETURN
            let code = [
                0x60, tag, 0x60, 0x37, 0x01, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3,
            ];
            Code::from_bytecode(code.to_vec().into(), &ethrex_crypto::NativeCrypto)
        };
        let (code, other) = (compile(0xA7), compile(0xA8));
        assert!(!is_cached_compiled(code.hash));

        let forks = [Fork::Shanghai, Fork::Prague, Fork::Osaka, Fork::Amsterdam];
        let tables = forks.map(|fork| address(&code, fork));
        assert!(is_cached_compiled(code.hash));
        for (i, table) in tables.iter().enumerate() {
            assert!(
                !tables[..i].contains(table),
                "{:?} shares a table",
                forks[i]
            );
        }
        for (fork, table) in forks.into_iter().zip(tables) {
            // From the global cache, then the thread's last entry, then the thread's slot.
            assert_eq!(address(&code, fork), table);
            assert_eq!(address(&code, fork), table);
            address(&other, fork);
            assert_eq!(address(&code, fork), table);
        }
        // Another thread starts with an empty local cache.
        std::thread::spawn(move || {
            for (fork, table) in forks.into_iter().zip(tables) {
                assert_eq!(address(&code, fork), table);
            }
        })
        .join()
        .unwrap();
    }

    #[cfg(all(feature = "debug", not(feature = "perf_opcode_timings")))]
    #[test]
    fn debug_mode_bypasses_compiled_basic_blocks() {
        use crate::{
            Environment,
            db::{Database, gen_db::GeneralizedDatabase},
            errors::DatabaseError,
            vm::{VM, VMType},
        };
        use bytes::Bytes;
        use ethrex_common::{
            Address,
            types::{
                AccountState, ChainConfig, CodeMetadata, EIP1559Transaction, Fork, Transaction,
                TxKind,
            },
        };
        use ethrex_crypto::NativeCrypto;

        struct SingleContractDb {
            sender: Address,
            contract: Address,
            code: Code,
        }
        impl Database for SingleContractDb {
            fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                if addr == self.sender {
                    Ok(AccountState {
                        nonce: 0,
                        balance: U256::from(10u64.pow(18)),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                    })
                } else if addr == self.contract {
                    Ok(AccountState {
                        nonce: 1,
                        balance: U256::zero(),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: self.code.hash,
                    })
                } else {
                    Ok(AccountState::default())
                }
            }
            fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                if code_hash == self.code.hash {
                    Ok(self.code.clone())
                } else {
                    Ok(Code::default())
                }
            }
            fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                let len = if code_hash == self.code.hash {
                    u64::try_from(self.code.len()).unwrap()
                } else {
                    0
                };
                Ok(CodeMetadata { length: len })
            }
        }

        let code = vec![
            0x60, 0x10, 0x60, 0x20, 0x01, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xF3,
        ];
        assert!(BasicBlockTable::analyze(&code).is_some());
        let sender = Address::from_low_u64_be(0x1001);
        let contract = Address::from_low_u64_be(0x2002);
        let hash = H256(ethrex_crypto::keccak::keccak_hash(&code));
        let store = Arc::new(SingleContractDb {
            sender,
            contract,
            code: Code::from_bytecode_unchecked(Bytes::from(code), hash),
        });
        let mut db = GeneralizedDatabase::new(store);
        let mut env = Environment {
            origin: sender,
            gas_limit: 200_000,
            block_gas_limit: 30_000_000,
            ..Default::default()
        };
        env.config.fork = Fork::Osaka;
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: U256::from(0u64),
            max_fee_per_gas: U256::from(1u64),
            gas_limit: 200_000,
            to: TxKind::Call(contract),
            ..Default::default()
        });
        let mut vm = VM::new(
            env,
            &mut db,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &NativeCrypto,
            None,
        )
        .unwrap();
        assert!(vm.debug_mode.enabled);
        vm.prepare_execution().unwrap();
        let _ = test_probe::take();
        let ctx = vm.run_dispatch_fast().unwrap();
        let bb_probe = test_probe::take();
        assert!(ctx.is_success());
        assert_eq!(U256::from_big_endian(&ctx.output), U256::from(0x30u64));
        assert!(
            vm.current_call_frame.basic_blocks.is_none(),
            "DebugMode must not populate compiled basic blocks"
        );
        assert_eq!(
            bb_probe.blocks_executed, 0,
            "DebugMode must bypass compiled basic-block execution"
        );
    }
}
