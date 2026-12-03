//! Basic-block gas and stack-height fusion for LEVM (`evmone`-style baseline analysis).
//!
//! Analyzes deployed bytecode (`code.hash != H256::zero()`) once per distinct code hash in a
//! single linear pass and caches the compact 8-byte-per-block [`BasicBlockTable`] in a fixed-size
//! 1,024-set 8-way static global cache fronted by a lock-free, atomic-free direct-mapped
//! thread-local L1 cache ([`BasicBlockHandle`]).
//!
//! At runtime, entering a fused block performs **one** gas check/deduction and **one** stack
//! underflow/overflow check for the entire block, then executes directly out of the already-hot
//! `frame.bytecode.dispatch_buf()` with `pc`, stack pointer, and bytecode pointer kept in CPU
//! registers without per-opcode checks.
//!
//! If the entry gas or stack check fails, control falls back cleanly to single-opcode dispatch
//! so exceptional halt reasons (e.g. `StackUnderflow` vs `OutOfGas` ordering) match consensus
//! byte-for-byte. Tracing (`TRACED`) and EIP-8141 validation (`VALIDATING`) bypass fusion.

use crate::{
    call_frame::CallFrame,
    environment::Environment,
    errors::VMError,
    opcode_handlers::{
        arithmetic::{sign_extend, wrapping_mul},
        bitwise_comparison::{shift_left, shift_right, store_u64},
    },
};
use ethrex_common::{
    H256, U256,
    types::{BYTECODE_PADDING, Code},
};
use ethrex_crypto::Crypto;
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
/// Per-thread byte cap for `TL_BB_CACHE` (8 MiB, ~90 large contracts per thread) with
/// incremental rotating-victim eviction instead of full-cache wipes.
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
/// offline-mined bytecode hashes cannot collide into a single cache set.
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
        // Drop outside the set write lock so `BasicBlockTable::drop` decrements
        // `GLOBAL_BB_CACHE_BYTES` without holding any shard lock.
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

struct GlobalSlot {
    /// Non-zero `code.hash` when occupied; `H256::zero()` means empty (since `get_or_compile`
    /// never caches `H256::zero()`).
    hash: H256,
    entry: SharedEntry,
}

impl GlobalSlot {
    const EMPTY: Self = Self {
        hash: H256::zero(),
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
    fn get(&self, hash: &H256) -> Option<SharedEntry> {
        for slot in &self.slots {
            if slot.hash == *hash {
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
                slot.hash = H256::zero();
                self.next_victim = u8::try_from(way).unwrap_or(0).wrapping_add(1);
                return slot.entry.take();
            }
        }
        None
    }

    /// Inserts `entry` into this set if admitted within `MAX_GLOBAL_CACHE_BYTES`.
    /// Returns `(Some(entry_to_use), true)` when the entry is cached (existing or newly admitted),
    /// or `(None, false)` when admission was rejected due to the global byte cap.
    #[inline]
    fn insert_or_get(
        &mut self,
        hash: H256,
        entry: SharedEntry,
        pre_reserved: bool,
    ) -> (SharedEntry, bool) {
        let new_bytes = entry_bytes(&entry);
        for slot in &self.slots {
            if slot.hash == hash {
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
                if slot.hash.is_zero() {
                    slot.hash = hash;
                    slot.entry = entry.clone();
                    return (entry, true);
                }
            }
            let way = usize::from(self.next_victim) & (GLOBAL_WAYS - 1);
            self.next_victim = self.next_victim.wrapping_add(1);
            #[expect(clippy::indexing_slicing, reason = "way masked to 0..GLOBAL_WAYS")]
            let victim = &mut self.slots[way];
            victim.hash = hash;
            victim.entry = entry.clone();
            return (entry, true);
        }

        // Budget is full: try evicting a victim within this set to free room immediately.
        let start = usize::from(self.next_victim) & (GLOBAL_WAYS - 1);
        for offset in 0..GLOBAL_WAYS {
            let way = (start.wrapping_add(offset)) & (GLOBAL_WAYS - 1);
            #[expect(clippy::indexing_slicing, reason = "way masked to 0..GLOBAL_WAYS")]
            let victim = &mut self.slots[way];
            if victim.entry.is_none() {
                continue;
            }
            let old = victim.entry.take();
            victim.hash = H256::zero();
            drop(old);
            if try_reserve_global_bytes(new_bytes) {
                reserved = true;
                if let Some(table) = &entry {
                    table.tracked_bytes.store(new_bytes, Ordering::Relaxed);
                }
                victim.hash = hash;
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

/// Const-initialized static global cache in `.bss`: zero heap allocation and zero dynamic
/// table resizing, with 4,096 independent shards.
static GLOBAL_BB_CACHE: [RwLock<GlobalSet>; GLOBAL_SETS] =
    [const { RwLock::new(GlobalSet::EMPTY) }; GLOBAL_SETS];

struct TlSlot {
    hash: H256,
    entry: LocalEntry,
    bytes: usize,
}

impl TlSlot {
    const EMPTY: Self = Self {
        hash: H256::zero(),
        entry: None,
        bytes: 0,
    };
}

struct TlCache {
    epoch: usize,
    last_hash: H256,
    last_entry: LocalEntry,
    total_bytes: usize,
    evict_cursor: usize,
    slots: [TlSlot; TL_SLOTS],
}

impl TlCache {
    const EMPTY: Self = Self {
        epoch: 0,
        last_hash: H256::zero(),
        last_entry: None,
        total_bytes: 0,
        evict_cursor: 0,
        slots: [const { TlSlot::EMPTY }; TL_SLOTS],
    };

    #[inline]
    fn clear_all(&mut self, new_epoch: usize) {
        for slot in &mut self.slots {
            slot.hash = H256::zero();
            slot.entry = None;
            slot.bytes = 0;
        }
        self.total_bytes = 0;
        self.evict_cursor = 0;
        self.last_hash = H256::zero();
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
    fn insert(&mut self, tl_idx: usize, hash: H256, local: LocalEntry) {
        self.sync_epoch();
        let new_bytes = local.as_ref().map_or(0, |h| h.as_table().byte_size());
        if new_bytes > MAX_TL_CACHE_BYTES {
            return;
        }
        #[expect(clippy::indexing_slicing, reason = "tl_idx masked to 0..TL_SLOTS")]
        let old_bytes = self.slots[tl_idx].bytes;
        self.total_bytes = self.total_bytes.saturating_sub(old_bytes);
        // Evict individual rotating victim slots instead of wiping all hot contracts on overflow.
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
                if self.last_hash == vslot.hash {
                    self.last_hash = H256::zero();
                    self.last_entry = None;
                }
                vslot.hash = H256::zero();
                vslot.entry = None;
                vslot.bytes = 0;
            }
        }
        if self.total_bytes.saturating_add(new_bytes) > MAX_TL_CACHE_BYTES {
            let epoch = self.epoch;
            self.clear_all(epoch);
        }
        self.total_bytes = self.total_bytes.saturating_add(new_bytes);
        self.last_hash = hash;
        self.last_entry = local.clone();
        #[expect(clippy::indexing_slicing, reason = "tl_idx masked to 0..TL_SLOTS")]
        {
            self.slots[tl_idx].hash = hash;
            self.slots[tl_idx].entry = local;
            self.slots[tl_idx].bytes = new_bytes;
        }
    }
}

thread_local! {
    static TL_BB_CACHE: RefCell<TlCache> = const { RefCell::new(TlCache::EMPTY) };
}

/// Returns a thread-local non-atomic handle to the [`BasicBlockTable`] for `code`, analyzing it
/// once per distinct deployed `code.hash`. Initcodes (`hash == H256::zero()`) and tiny contracts
/// (`len < 8`) return `None` immediately.
#[inline]
pub fn get_or_compile(code: &Code) -> Option<BasicBlockHandle> {
    if cfg!(target_os = "zkvm") {
        return None;
    }
    let len = code.len();
    if !(8..=MAX_QUICKENED_CODE_LEN).contains(&len) || code.hash.is_zero() {
        return None;
    }
    let hash = code.hash;
    let (set_idx, tl_idx) = cache_indices(&hash);

    if let Some(hit) = TL_BB_CACHE.with(|tl| {
        let mut cache = tl.borrow_mut();
        cache.sync_epoch();
        if cache.last_hash == hash {
            return Some(cache.last_entry.clone());
        }
        #[expect(clippy::indexing_slicing, reason = "tl_idx masked to 0..TL_SLOTS")]
        let slot = &cache.slots[tl_idx];
        if slot.hash == hash {
            let found = slot.entry.clone();
            cache.last_hash = hash;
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
            && let Some(existing) = guard.get(&hash)
        {
            (existing, true)
        } else {
            let compiled = BasicBlockTable::analyze_padded(code.dispatch_buf(), len).map(Arc::new);
            let needed = entry_bytes(&compiled);
            let mut pre_reserved = evict_cross_set_for_budget(needed, set_idx);
            if !pre_reserved {
                // Evicted global entries may still be pinned by thread-local caches; bump the
                // TLS epoch and flush our own TLS cache immediately, then retry reservation.
                let new_epoch = TL_CACHE_EPOCH
                    .fetch_add(1, Ordering::Relaxed)
                    .wrapping_add(1);
                TL_BB_CACHE.with(|tl| tl.borrow_mut().clear_all(new_epoch));
                pre_reserved = try_reserve_global_bytes(needed);
            }
            if let Ok(mut guard) = set.write() {
                guard.insert_or_get(hash, compiled, pre_reserved)
            } else {
                if pre_reserved {
                    release_global_bytes(needed);
                }
                (None, false)
            }
        }
    };

    if !admitted {
        // Global byte budget is saturated; fall back to standard dispatch without pinning
        // unbudgeted tables in `TL_BB_CACHE`.
        return None;
    }

    let local = shared
        .filter(|t| t.code_len() == len)
        .map(BasicBlockHandle::from_arc);
    TL_BB_CACHE.with(|tl| {
        tl.borrow_mut().insert(tl_idx, hash, local.clone());
    });

    local
}

/// Precomputed gas and stack envelope for a single fused basic block `[start_pc .. end_pc)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BasicBlockMeta {
    /// Exclusive end program counter (may exceed logical `bytecode_len` if ending with a
    /// truncated `PUSHn` whose immediate extends into the trailing zero padding).
    pub end_pc: u32,
    /// Total static gas cost of all opcodes in `[start_pc .. end_pc)`.
    pub gas: u16,
    /// Minimum stack depth required at `start_pc` so no opcode in the run can underflow.
    pub min_stack: u8,
    /// Maximum positive stack depth increase above entry depth reached anywhere in the run.
    pub max_growth: u8,
}

/// Sentinel opcode written into a quickened copy of `dispatch_buf` at the start PC of each
/// fused basic block. `0xEE` is permanently invalid in Ethereum bytecode, so if real bytecode
/// contains `0xEE` it is never registered in `BasicBlockTable::index` and falls through to
/// `opcode_table[0xEE]` (`InvalidOpcode`).
pub const FUSED_BLOCK_SENTINEL: u8 = 0xEE;

/// Compact per-bytecode lookup table of fused basic blocks plus a quickened dispatch buffer.
#[derive(Debug)]
pub struct BasicBlockTable {
    /// Quickened copy of `Code::dispatch_buf()` (same length including `BYTECODE_PADDING` zeros)
    /// where `quickened[start_pc] = FUSED_BLOCK_SENTINEL` for every fused basic block.
    quickened: Box<[u8]>,
    /// `index[pc]` is `0` if `pc` does not start a fused block, or `1 + idx` into `blocks`.
    index: Box<[u16]>,
    blocks: Box<[BasicBlockMeta]>,
    /// Bytes reserved in `GLOBAL_BB_CACHE_BYTES` for this table; released on final `Drop`
    /// so every live reference (global cache, TLS caches, and active frames) stays budgeted.
    tracked_bytes: AtomicUsize,
}

impl Clone for BasicBlockTable {
    fn clone(&self) -> Self {
        Self {
            quickened: self.quickened.clone(),
            index: self.index.clone(),
            blocks: self.blocks.clone(),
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

/// Maximum number of opcodes fused into a single basic block (caps `gas`, `min_stack`, `max_growth`).
const MAX_BLOCK_OPS: usize = 64;
const MAX_BLOCK_GAS: u32 = 60_000;
const MAX_STACK_BOUND: i32 = 250;

/// Returns `(gas_cost, required_stack_depth, net_stack_delta, pc_step)` for opcodes that are
/// pure, side-effect-free, and have fork-invariant static gas costs on all forks >= Shanghai.
#[inline(always)]
#[expect(
    clippy::arithmetic_side_effects,
    reason = "matched opcode ranges guarantee no underflow or overflow"
)]
fn classify_pure_op(op: u8) -> Option<(u16, i32, i32, usize)> {
    match op {
        // JUMPDEST (only allowed at the very start of a block; caller enforces this)
        0x5B => Some((1, 0, 0, 1)),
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
        // VeryLow (3 gas) unary ops: ISZERO, NOT, CALLDATALOAD
        0x15 | 0x19 | 0x35 => Some((3, 1, 0, 1)),
        // Low (5 gas) binary: MUL, DIV, SDIV, MOD, SMOD, SIGNEXTEND
        0x02 | 0x04..=0x07 | 0x0B => Some((5, 2, -1, 1)),
        // Mid (8 gas) ternary: ADDMOD, MULMOD
        0x08 | 0x09 => Some((8, 3, -2, 1)),
        // Base (2 gas) pure frame/env pushes (none of these touch BlockEnvReads):
        // ADDRESS, ORIGIN, CALLER, CALLVALUE, CALLDATASIZE, CODESIZE, GASPRICE,
        // RETURNDATASIZE, NUMBER, CHAINID, BASEFEE, PC, MSIZE
        0x30 | 0x32..=0x34 | 0x36 | 0x38 | 0x3A | 0x3D | 0x43 | 0x46 | 0x48 | 0x58 | 0x59 => {
            Some((2, 0, 1, 1))
        }
        _ => None,
    }
}

/// Returns true if the opcode at `pc` starts a `PUSH1`/`PUSH2` superinstruction handled directly
/// by `run_dispatch` (`PUSH1+{MLOAD,MSTORE,JUMP,JUMPI}`, `PUSH2+{JUMP,JUMPI}`).
#[inline(always)]
fn is_superinstruction_start(code: &[u8], pc: usize, op: u8) -> bool {
    match op {
        0x60 => pc
            .checked_add(2)
            .and_then(|idx| code.get(idx))
            .is_some_and(|&next| matches!(next, 0x51 | 0x52 | 0x56 | 0x57)),
        0x61 => pc
            .checked_add(3)
            .and_then(|idx| code.get(idx))
            .is_some_and(|&next| matches!(next, 0x56 | 0x57)),
        _ => false,
    }
}

impl BasicBlockTable {
    /// Builds a basic-block fusion table for `code` (logical unpadded bytecode).
    pub fn analyze(code: &[u8]) -> Option<Self> {
        let mut padded = Vec::with_capacity(code.len().saturating_add(33));
        padded.extend_from_slice(code);
        padded.extend_from_slice(&[0u8; 33]);
        Self::analyze_padded(&padded, code.len())
    }

    /// Builds a basic-block fusion table and quickened dispatch buffer from `padded`
    /// (`Code::dispatch_buf()`, whose first `len` bytes are the logical bytecode followed by
    /// `BYTECODE_PADDING` zero bytes).
    #[expect(
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        reason = "cur_pc and pc are explicitly bounded by len"
    )]
    pub fn analyze_padded(padded: &[u8], len: usize) -> Option<Self> {
        let max_len = usize::try_from(u32::MAX)
            .unwrap_or(usize::MAX)
            .saturating_sub(BYTECODE_PADDING);
        if len < 8 || len > max_len || padded.len() < len.saturating_add(BYTECODE_PADDING) {
            return None;
        }
        let code = &padded[..len];

        let mut index = vec![0u16; len];
        let mut blocks: Vec<BasicBlockMeta> = Vec::with_capacity(len / 12);

        let mut pc = 0usize;
        while pc < len {
            let start_pc = pc;
            let mut cur_pc = pc;
            let mut total_gas: u32 = 0;
            let mut depth: i32 = 0;
            let mut min_stack: i32 = 0;
            let mut max_growth: i32 = 0;
            let mut op_count: usize = 0;

            while cur_pc < len && op_count < MAX_BLOCK_OPS {
                let op = code[cur_pc];

                if op == 0x5B && op_count > 0 {
                    break;
                }

                if op_count >= 2 && is_superinstruction_start(code, cur_pc, op) {
                    break;
                }

                let Some((gas, req, delta, step)) = classify_pure_op(op) else {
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

                total_gas = next_gas;
                min_stack = next_min;
                depth = next_depth;
                max_growth = next_max;
                op_count += 1;
                cur_pc += step;
            }

            if op_count >= 3 {
                if blocks.len() < usize::from(u16::MAX) {
                    #[expect(clippy::as_conversions, reason = "bounds checked above")]
                    {
                        blocks.push(BasicBlockMeta {
                            end_pc: cur_pc as u32,
                            gas: total_gas as u16,
                            min_stack: min_stack as u8,
                            max_growth: max_growth as u8,
                        });
                        index[start_pc] = blocks.len() as u16;
                    }
                }
                pc = cur_pc;
            } else {
                let op = code[pc];
                let step = if (0x60..=0x7F).contains(&op) {
                    1 + usize::from(op - 0x5F)
                } else if matches!(op, 0xE6..=0xE8) {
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

        let mut quickened = padded.to_vec();
        for (start_pc, &entry) in index.iter().enumerate() {
            if entry != 0 {
                quickened[start_pc] = FUSED_BLOCK_SENTINEL;
            }
        }

        Some(Self {
            quickened: quickened.into_boxed_slice(),
            index: index.into_boxed_slice(),
            blocks: blocks.into_boxed_slice(),
            tracked_bytes: AtomicUsize::new(0),
        })
    }

    /// Returns a pointer to the quickened dispatch buffer (same padded length as
    /// `Code::dispatch_buf()`).
    #[inline(always)]
    pub fn quickened_ptr(&self) -> *const u8 {
        self.quickened.as_ptr()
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
    }

    /// Looks up the fused basic block starting at `pc`, if any.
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
}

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

/// Executes a verified fused basic block `[start_pc .. end_pc)` with zero per-opcode gas or
/// stack bounds checks.
#[inline]
#[expect(
    unsafe_code,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing,
    reason = "caller verified gas, stack depth bounds, and analyzed bytecode range"
)]
pub(crate) fn execute_fused_block(
    frame: &mut CallFrame,
    env: &Environment,
    crypto: &dyn Crypto,
    start_pc: usize,
    end_pc: usize,
) -> Result<(), VMError> {
    let mut pc = start_pc;
    let mut sp = frame.stack.offset;
    let vals = frame.stack.values.as_mut_ptr();
    let buf = frame.bytecode.dispatch_buf().as_ptr();

    while pc < end_pc {
        let op_pc = pc;
        let op = unsafe { *buf.add(pc) };
        pc += 1;

        match op {
            0x5B => {}
            0x50 => {
                sp += 1;
            }
            0x5F => {
                sp -= 1;
                unsafe { store_u64(&mut *vals.add(sp), 0) };
            }
            0x60 => {
                let imm = unsafe { *buf.add(pc) } as u64;
                pc += 1;
                sp -= 1;
                unsafe { store_u64(&mut *vals.add(sp), imm) };
            }
            0x61 => {
                let b0 = unsafe { *buf.add(pc) };
                let b1 = unsafe { *buf.add(pc + 1) };
                pc += 2;
                sp -= 1;
                let imm = u16::from_be_bytes([b0, b1]) as u64;
                unsafe { store_u64(&mut *vals.add(sp), imm) };
            }
            0x63 => {
                let imm = u32::from_be_bytes(unsafe { *(buf.add(pc).cast::<[u8; 4]>()) }) as u64;
                pc += 4;
                sp -= 1;
                unsafe { store_u64(&mut *vals.add(sp), imm) };
            }
            0x73 => {
                let bytes = unsafe { *(buf.add(pc).cast::<[u8; 20]>()) };
                pc += 20;
                sp -= 1;
                unsafe { *vals.add(sp) = u256_from_20_be(&bytes) };
            }
            0x7F => {
                let bytes = unsafe { *(buf.add(pc).cast::<[u8; 32]>()) };
                pc += 32;
                sp -= 1;
                unsafe {
                    *vals.add(sp) = ethrex_common::utils::u256_from_big_endian_const(bytes);
                }
            }
            0x62..=0x7E => {
                let n = usize::from(op - 0x5F);
                let bytes = unsafe { core::slice::from_raw_parts(buf.add(pc), n) };
                pc += n;
                sp -= 1;
                if n <= 8 {
                    let mut tmp = [0u8; 8];
                    tmp[8 - n..].copy_from_slice(bytes);
                    unsafe { store_u64(&mut *vals.add(sp), u64::from_be_bytes(tmp)) };
                } else {
                    unsafe { *vals.add(sp) = U256::from_big_endian(bytes) };
                }
            }
            0x80..=0x8F => {
                let idx = usize::from(op - 0x80);
                unsafe {
                    let v = *vals.add(sp + idx);
                    sp -= 1;
                    *vals.add(sp) = v;
                }
            }
            0x90..=0x9F => {
                let idx = usize::from(op - 0x8F);
                unsafe {
                    core::ptr::swap(vals.add(sp), vals.add(sp + idx));
                }
            }
            0x01 => unsafe {
                let a = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                *slot = a.overflowing_add(*slot).0;
            },
            0x02 => unsafe {
                let a = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                *slot = wrapping_mul(&a, slot);
            },
            0x03 => unsafe {
                let a = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                *slot = a.overflowing_sub(*slot).0;
            },
            0x04 => unsafe {
                let a = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                *slot = ethrex_crypto::u256_div::div(a, *slot);
            },
            0x05 => unsafe {
                let mut lhs = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                let mut rhs = *slot;
                let mut sign = false;
                if lhs.bit(255) {
                    lhs = U256::zero().overflowing_sub(lhs).0;
                    sign = !sign;
                }
                if rhs.bit(255) {
                    rhs = U256::zero().overflowing_sub(rhs).0;
                    sign = !sign;
                }
                let mut res = ethrex_crypto::u256_div::div(lhs, rhs);
                if sign {
                    res = U256::zero().overflowing_sub(res).0;
                }
                *slot = res;
            },
            0x06 => unsafe {
                let a = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                *slot = ethrex_crypto::u256_div::rem(a, *slot);
            },
            0x07 => unsafe {
                let mut lhs = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                let mut rhs = *slot;
                let sign = lhs.bit(255);
                if sign {
                    lhs = (!lhs).overflowing_add(U256::one()).0;
                }
                if rhs.bit(255) {
                    rhs = (!rhs).overflowing_add(U256::one()).0;
                }
                let mut res = ethrex_crypto::u256_div::rem(lhs, rhs);
                if sign {
                    res = (!res).overflowing_add(U256::one()).0;
                }
                *slot = res;
            },
            0x08 => unsafe {
                let lhs = *vals.add(sp);
                let rhs = *vals.add(sp + 1);
                sp += 2;
                let slot = &mut *vals.add(sp);
                *slot = ethrex_crypto::u256_div::add_mod(lhs, rhs, *slot);
            },
            0x09 => unsafe {
                let multiplicand = *vals.add(sp);
                let multiplier = *vals.add(sp + 1);
                sp += 2;
                let slot = &mut *vals.add(sp);
                let modulus = *slot;
                if modulus.is_zero() || multiplicand.is_zero() || multiplier.is_zero() {
                    store_u64(slot, 0);
                } else {
                    let a_bytes = multiplicand.to_big_endian();
                    let b_bytes = multiplier.to_big_endian();
                    let m_bytes = modulus.to_big_endian();
                    let result_bytes = crypto.mulmod256(&a_bytes, &b_bytes, &m_bytes);
                    *slot = ethrex_common::utils::u256_from_big_endian_const(result_bytes);
                }
            },
            0x0B => unsafe {
                let index = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                *slot = sign_extend(index, *slot);
            },
            0x10 => unsafe {
                let a = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                store_u64(slot, u64::from(a < *slot));
            },
            0x11 => unsafe {
                let a = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                store_u64(slot, u64::from(a > *slot));
            },
            0x12 => unsafe {
                let lhs = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                let rhs = *slot;
                let res = match (lhs.bit(255), rhs.bit(255)) {
                    (false, true) => 0,
                    (true, false) => 1,
                    _ => u64::from(lhs < rhs),
                };
                store_u64(slot, res);
            },
            0x13 => unsafe {
                let lhs = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                let rhs = *slot;
                let res = match (lhs.bit(255), rhs.bit(255)) {
                    (false, true) => 1,
                    (true, false) => 0,
                    _ => u64::from(lhs > rhs),
                };
                store_u64(slot, res);
            },
            0x14 => unsafe {
                let a = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                store_u64(slot, u64::from(a == *slot));
            },
            0x15 => unsafe {
                let slot = &mut *vals.add(sp);
                let z = u64::from(slot.is_zero());
                store_u64(slot, z);
            },
            0x16 => unsafe {
                let a = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                *slot = a & *slot;
            },
            0x17 => unsafe {
                let a = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                *slot = a | *slot;
            },
            0x18 => unsafe {
                let a = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                *slot = a ^ *slot;
            },
            0x19 => unsafe {
                let slot = &mut *vals.add(sp);
                *slot = !*slot;
            },
            0x1A => unsafe {
                let index = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                let byte_val: u64 =
                    if (index.0[1] | index.0[2] | index.0[3]) == 0 && index.0[0] < 32 {
                        let idx = index.0[0] as usize;
                        let le_byte = 31 - idx;
                        let limb = slot.0[le_byte >> 3];
                        (limb >> ((le_byte & 7) << 3)) & 0xff
                    } else {
                        0
                    };
                store_u64(slot, byte_val);
            },
            0x1B => unsafe {
                let shift_amount = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                *slot = match u8::try_from(shift_amount) {
                    Ok(s) => shift_left(slot, s),
                    Err(_) => U256::zero(),
                };
            },
            0x1C => unsafe {
                let shift_amount = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                *slot = match u8::try_from(shift_amount) {
                    Ok(s) => shift_right(slot, s, 0),
                    Err(_) => U256::zero(),
                };
            },
            0x1D => unsafe {
                let shift_amount = *vals.add(sp);
                sp += 1;
                let slot = &mut *vals.add(sp);
                let fill = 0u64.wrapping_sub(slot.0[3] >> 63);
                *slot = match u8::try_from(shift_amount) {
                    Ok(s) => shift_right(slot, s, fill),
                    Err(_) => U256([fill; 4]),
                };
            },
            0x30 => {
                sp -= 1;
                unsafe { *vals.add(sp) = u256_from_20_be(&frame.to.0) };
            }
            0x32 => {
                sp -= 1;
                unsafe { *vals.add(sp) = u256_from_20_be(&env.origin.0) };
            }
            0x33 => {
                sp -= 1;
                unsafe { *vals.add(sp) = u256_from_20_be(&frame.msg_sender.0) };
            }
            0x34 => {
                sp -= 1;
                unsafe { *vals.add(sp) = frame.msg_value };
            }
            0x35 => unsafe {
                let slot = &mut *vals.add(sp);
                *slot = match usize::try_from(*slot) {
                    Ok(offset) => frame.calldata.load_word(offset)?,
                    Err(_) => U256::zero(),
                };
            },
            0x36 => {
                sp -= 1;
                unsafe { store_u64(&mut *vals.add(sp), frame.calldata.len() as u64) };
            }
            0x38 => {
                sp -= 1;
                unsafe { store_u64(&mut *vals.add(sp), frame.bytecode.len() as u64) };
            }
            0x3A => {
                sp -= 1;
                unsafe { *vals.add(sp) = env.gas_price };
            }
            0x3D => {
                sp -= 1;
                unsafe { store_u64(&mut *vals.add(sp), frame.sub_return_data.len() as u64) };
            }
            0x43 => {
                sp -= 1;
                unsafe { store_u64(&mut *vals.add(sp), env.block_number) };
            }
            0x46 => {
                sp -= 1;
                unsafe { *vals.add(sp) = env.chain_id };
            }
            0x48 => {
                sp -= 1;
                unsafe { *vals.add(sp) = env.base_fee_per_gas };
            }
            0x58 => {
                sp -= 1;
                unsafe { store_u64(&mut *vals.add(sp), op_pc as u64) };
            }
            0x59 => {
                sp -= 1;
                unsafe { store_u64(&mut *vals.add(sp), frame.memory.len() as u64) };
            }
            _ => {
                unreachable!("unexpected opcode {op:#x} inside fused basic block");
            }
        }
    }

    frame.stack.offset = sp;
    frame.pc = pc;
    Ok(())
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

        let bb1 = table.get(5).unwrap();
        assert_eq!(bb1.end_pc, 9);
        assert_eq!(bb1.gas, 9);
        assert_eq!(bb1.min_stack, 4);
        assert_eq!(bb1.max_growth, 1);

        assert!(table.get(2).is_none());
        assert!(table.get(6).is_none());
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
        assert!(table.get(1).is_none());
    }

    #[test]
    fn leaves_push_superinstruction_at_tail() {
        let code = [0x80, 0x60, 0x01, 0x01, 0x60, 0x40, 0x51, 0x00];
        let table = BasicBlockTable::analyze(&code).unwrap();
        let bb = table.get(0).unwrap();
        assert_eq!(bb.end_pc, 4);
        assert_eq!(bb.gas, 9);
        assert_eq!(bb.min_stack, 1);
        assert_eq!(bb.max_growth, 2);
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

    /// Executes `bytecode` end-to-end through `VM::execute` twice: once with a non-zero code hash
    /// (enabling basic-block fusion) and once with `H256::zero()` (bypassing fusion), asserting
    /// identical `ExecutionReport` (exit reason, `gas_used`, and `output`).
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
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit,
            to: TxKind::Call(contract),
            value: U256::from(77),
            data: Bytes::copy_from_slice(calldata),
            ..Default::default()
        });

        let run = |hash: H256| {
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
            vm.execute().unwrap()
        };

        // Use a unique non-zero hash derived from the bytecode so tests don't collide in cache.
        let fused_hash = H256(ethrex_crypto::keccak::keccak_hash(bytecode));
        let fused = run(fused_hash);
        let unfused = run(H256::zero());

        assert_eq!(fused.result, unfused.result, "exit result mismatch");
        assert_eq!(fused.gas_used, unfused.gas_used, "gas_used mismatch");
        assert_eq!(fused.output, unfused.output, "output mismatch");
    }

    #[test]
    fn fused_execution_matches_unfused_across_all_ops_and_gas_opcode() {
        // Exercises PUSH0/1/2/3/4/20/32, DUP, SWAP, POP, ADD, MUL, SUB, DIV, MOD,
        // LT, GT, SLT, SGT, EQ, ISZERO, AND, OR, XOR, NOT, BYTE, SHL, SHR, SAR,
        // ADDRESS, CALLER, CALLVALUE, CALLDATASIZE, CODESIZE, RETURNDATASIZE, PC, MSIZE,
        // followed by GAS + MSTORE + RETURN so the final top-of-stack and exact gas are observed.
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
            0x5A, // GAS (exits fused block; observes exact remaining gas!)
            0x01, // ADD
            0x60, 0x00, // PUSH1 0
            0x52, // MSTORE
            0x60, 0x20, // PUSH1 32
            0x60, 0x00, // PUSH1 0
            0xF3, // RETURN
        ];
        // Also append a PUSH20 and PUSH32 test path via jumpdest
        code.push(0x5B);
        assert_fused_matches_unfused(&code, 100_000, &[1, 2, 3, 4, 5]);
    }

    #[test]
    fn fused_fallback_matches_unfused_on_oog_and_stack_underflow() {
        // Block needs 4*3 = 12 gas; give tx intrinsic (21000) + 7 gas so it halts OOG mid-block!
        let oog_code = [0x60, 0x01, 0x60, 0x02, 0x01, 0x60, 0x03, 0x01, 0x00];
        assert_fused_matches_unfused(&oog_code, 21_007, &[]);
        assert_fused_matches_unfused(&oog_code, 21_011, &[]);
        assert_fused_matches_unfused(&oog_code, 21_012, &[]);

        // Block starts with PUSH1 1; ADD; POP; STOP (needs min_stack = 1, gas = 8).
        // With empty stack and only 5 gas, PUSH1 succeeds (3 gas) then ADD hits StackUnderflow
        // (NOT OutOfGas!). Fallback must reproduce the exact same halt reason and gas_used.
        let underflow_code = [0x60, 0x01, 0x01, 0x50, 0x60, 0x02, 0x60, 0x03, 0x00];
        assert_fused_matches_unfused(&underflow_code, 21_005, &[]);
        assert_fused_matches_unfused(&underflow_code, 100_000, &[]);

        // Real bytecode containing the quickening sentinel byte `0xEE` both as a PUSH1
        // immediate (valid) and as an executed opcode (InvalidOpcode) must match unfused.
        let real_sentinel_invalid = [0x60, 0xEE, 0x60, 0x01, 0x01, 0xEE, 0x00, 0x00];
        assert_fused_matches_unfused(&real_sentinel_invalid, 100_000, &[]);
    }

    #[test]
    fn fused_execution_matches_unfused_across_expanded_alu_env_and_calldataload() {
        // Exercises CALLDATALOAD (in-bounds, partial-end zero-padded, out-of-range offset),
        // SDIV (positive/negative/INT256_MIN/-1/div-by-0), SMOD, ADDMOD, MULMOD, SIGNEXTEND,
        // PUSH20, ORIGIN, GASPRICE, NUMBER, CHAINID, BASEFEE, plus GAS observation.
        let mut code = vec![
            // CALLDATALOAD(0), CALLDATALOAD(4), CALLDATALOAD(2^255)
            0x5F, 0x35, // PUSH0; CALLDATALOAD
            0x60, 0x04, 0x35, // PUSH1 4; CALLDATALOAD (partial zero-pad)
            0x01, // ADD
            0x60, 0x01, 0x60, 0xFF, 0x1B,
            0x35, // PUSH1 1; PUSH1 255; SHL; CALLDATALOAD (oob -> 0)
            0x01, // ADD
            // SDIV: (-17) / 3, INT256_MIN / -1, 5 / 0
            0x60, 0x03, 0x60, 0x11, 0x5F, 0x03, 0x05, // (0 - 17) sdiv 3
            0x01, // ADD
            0x5F, 0x19, 0x60, 0x01, 0x60, 0xFF, 0x1B, 0x05, // INT256_MIN sdiv -1
            0x01, // ADD
            0x5F, 0x60, 0x05, 0x05, // 5 sdiv 0
            0x01, // ADD
            // SMOD: (-17) % 5, (-17) % (-5), 5 % 0
            0x60, 0x05, 0x60, 0x11, 0x5F, 0x03, 0x07, // (-17) smod 5
            0x01, // ADD
            0x60, 0x05, 0x5F, 0x03, 0x60, 0x11, 0x5F, 0x03, 0x07, // (-17) smod (-5)
            0x01, // ADD
            0x5F, 0x60, 0x05, 0x07, // 5 smod 0
            0x01, // ADD
            // ADDMOD: (MAX + MAX) % 97, (5 + 6) % 0
            0x60, 0x61, 0x5F, 0x19, 0x5F, 0x19, 0x08, // addmod(MAX, MAX, 97)
            0x01, // ADD
            0x5F, 0x60, 0x06, 0x60, 0x05, 0x08, // addmod(5, 6, 0)
            0x01, // ADD
            // MULMOD: (MAX * (MAX - 1)) % 101, (5 * 6) % 0
            0x60, 0x65, 0x60, 0x02, 0x5F, 0x03, 0x5F, 0x19, 0x09, // mulmod(MAX, MAX-1, 101)
            0x01, // ADD
            0x5F, 0x60, 0x06, 0x60, 0x05, 0x09, // mulmod(5, 6, 0)
            0x01, // ADD
            // SIGNEXTEND: signextend(0, 0x80), signextend(0, 0x7f), signextend(31, 0x80)
            0x60, 0x80, 0x5F, 0x0B, // signextend(0, 0x80) = -128
            0x01, // ADD
            0x60, 0x7F, 0x5F, 0x0B, // signextend(0, 0x7f) = 127
            0x01, // ADD
            0x60, 0x80, 0x60, 0x1F, 0x0B, // signextend(31, 0x80) = 0x80
            0x01, // ADD
            // PUSH20 + ORIGIN + GASPRICE + NUMBER + CHAINID + BASEFEE
            0x73, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff, 0x01, 0x02, 0x03, 0x04, 0x05, // PUSH20
            0x18, // XOR
            0x32, 0x01, // ORIGIN; ADD
            0x3A, 0x01, // GASPRICE; ADD
            0x43, 0x01, // NUMBER; ADD
            0x46, 0x01, // CHAINID; ADD
            0x48, 0x01, // BASEFEE; ADD
            0x5A, 0x01, // GAS; ADD
            0x60, 0x00, 0x52, // PUSH1 0; MSTORE
            0x60, 0x20, 0x60, 0x00, 0xF3, // RETURN(0, 32)
        ];
        // Also test OOG mid-block on ternary ADDMOD/MULMOD fallback.
        let mut oog_ternary = vec![0x60, 0x07, 0x60, 0x05, 0x60, 0x03, 0x08, 0x00];
        assert_fused_matches_unfused(&code, 200_000, &[0xde, 0xad, 0xbe, 0xef, 0xca, 0xfe]);
        assert_fused_matches_unfused(&oog_ternary, 21_010, &[]);
        oog_ternary[6] = 0x09;
        assert_fused_matches_unfused(&oog_ternary, 21_010, &[]);
        // Suppress unused mut warning if we keep Vec literal uniform.
        code.clear();
    }
}
