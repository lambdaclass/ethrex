use crate::{
    account::{AccountStatus, LevmAccount},
    constants::STACK_LIMIT,
    db::gen_db::GeneralizedDatabase,
    errors::{ExceptionalHalt, InternalError, VMError},
    memory::{CallData, Memory, ReturnData},
    vm::VM,
};
use ethrex_common::seeded_hash::SeededHashMap;
use ethrex_common::types::{AccountInfo, block_access_list::BlockAccessListCheckpoint};
use ethrex_common::{Address, H256, U256, types::Code};
use std::{
    cell::RefCell,
    fmt,
    hash::{Hash, Hasher},
    hint::assert_unchecked,
    mem::MaybeUninit,
};

/// 32-byte-aligned backing storage for the 1024-word (`32 KiB`) EVM stack.
///
/// Guarantees every 32-byte [`U256`] slot starts on a 32-byte boundary (never straddling a
/// 64-byte cache line) under any global allocator, and exposes 32-byte alignment to LLVM.
///
/// Slots below [`Stack::offset`] are left uninitialized so [`Stack::default`] skips a 32 KiB
/// `memset` on every cold nested `CALL` depth; only slots in `offset..STACK_LIMIT` are ever read.
#[repr(C, align(32))]
pub(crate) struct AlignedStackValues(pub(crate) [MaybeUninit<U256>; STACK_LIMIT]);

impl std::ops::Deref for AlignedStackValues {
    type Target = [MaybeUninit<U256>; STACK_LIMIT];

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for AlignedStackValues {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl AsRef<[MaybeUninit<U256>]> for AlignedStackValues {
    #[inline(always)]
    fn as_ref(&self) -> &[MaybeUninit<U256>] {
        &self.0
    }
}

impl AsMut<[MaybeUninit<U256>]> for AlignedStackValues {
    #[inline(always)]
    fn as_mut(&mut self) -> &mut [MaybeUninit<U256>] {
        &mut self.0
    }
}

/// The EVM uses a stack-based architecture and does not use registers like some other VMs.
///
/// The specification says the stack is limited to 1024 items, aka. 32KiB, which is reasonable
/// enough for allocating it all at once to make sense. Every time an item is pushed into the stack,
/// its bounds have to be checked; by making the stack grow downwards, the underflow detection of
/// the offset update operation can also be reused to check for stack overflow.
///
/// A few opcodes require pushing and/or popping multiple elements. The [`push`](Self::push) and
/// [`pop`](Self::pop) methods support working with multiple elements instead of a single one,
/// reducing the number of checks performed on the stack.
///
/// # Initialization Invariant
/// `self.offset <= STACK_LIMIT`, and every slot in `self.values.0[self.offset..STACK_LIMIT]` is
/// initialized. Slots in `0..self.offset` may be uninitialized and are never read.
pub struct Stack {
    pub(crate) values: Box<AlignedStackValues>,
    pub(crate) offset: usize,
}

impl Stack {
    /// Returns the current index of the top of the stack inside `values` (`STACK_LIMIT - self.len()`).
    #[inline]
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// Returns the initialized active stack elements in top-first order (`values[offset..STACK_LIMIT]`).
    #[inline(always)]
    pub fn as_slice(&self) -> &[U256] {
        // SAFETY: `self.offset <= STACK_LIMIT` and all slots in `self.offset..STACK_LIMIT`
        // were initialized before `self.offset` was lowered to include them.
        #[expect(unsafe_code, reason = "offset..STACK_LIMIT slots are initialized")]
        unsafe {
            let slice = self.values.0.get_unchecked(self.offset..);
            core::slice::from_raw_parts(slice.as_ptr().cast::<U256>(), slice.len())
        }
    }

    #[inline]
    pub fn peek<const N: usize>(&self) -> Result<&[U256; N], ExceptionalHalt> {
        const {
            assert!(N <= STACK_LIMIT);
        }
        self.as_slice()
            .first_chunk::<N>()
            .ok_or(ExceptionalHalt::StackUnderflow)
    }

    #[inline]
    pub fn pop<const N: usize>(&mut self) -> Result<&[U256; N], ExceptionalHalt> {
        // Compile-time check for stack underflow.
        const {
            assert!(N <= STACK_LIMIT);
        }

        // The following operation can never overflow as both `self.offset` and N are within
        // STACK_LIMIT (1024).
        let next_offset = self.offset.wrapping_add(N);

        // The index cannot fail because `self.offset` is known to be valid. The `first_chunk()`
        // method will ensure that `next_offset` is within `STACK_LIMIT`, so there's no need to
        // check it again.
        #[expect(
            unsafe_code,
            reason = "self.offset <= STACK_LIMIT and slots offset..STACK_LIMIT are initialized"
        )]
        let values = unsafe {
            let slice = self.values.0.get_unchecked(self.offset..);
            core::slice::from_raw_parts(slice.as_ptr().cast::<U256>(), slice.len())
                .first_chunk::<N>()
                .ok_or(ExceptionalHalt::StackUnderflow)?
        };
        // Due to previous error check in first_chunk, next_offset is guaranteed to be <= STACK_LIMIT
        self.offset = next_offset;

        Ok(values)
    }

    #[inline]
    pub fn pop1(&mut self) -> Result<U256, ExceptionalHalt> {
        let slot = self
            .values
            .0
            .get(self.offset)
            .ok_or(ExceptionalHalt::StackUnderflow)?;
        // SAFETY: `self.offset < STACK_LIMIT` was verified by `get`, so this slot is initialized.
        #[expect(
            unsafe_code,
            reason = "slot at self.offset < STACK_LIMIT is initialized"
        )]
        let value = unsafe { slot.assume_init() };
        // The following operation can never overflow as `self.offset < STACK_LIMIT` (1024).
        self.offset = self.offset.wrapping_add(1);

        Ok(value)
    }

    /// Mutable reference to the top item without changing depth (one underflow check,
    /// no `offset` write). For stack-neutral unary ops (ISZERO, NOT, CLZ), replacing
    /// `pop1` + `push` with `*top_mut() = f(*top)` avoids the read-modify-write of the
    /// shared `offset`, which is the per-opcode serial dependency that pins dispatch IPC.
    #[inline]
    pub fn top_mut(&mut self) -> Result<&mut U256, ExceptionalHalt> {
        let slot = self
            .values
            .0
            .get_mut(self.offset)
            .ok_or(ExceptionalHalt::StackUnderflow)?;
        // SAFETY: `self.offset < STACK_LIMIT` was verified by `get_mut`, so this slot is initialized.
        #[expect(
            unsafe_code,
            reason = "slot at self.offset < STACK_LIMIT is initialized"
        )]
        Ok(unsafe { slot.assume_init_mut() })
    }

    /// Overwrites the top value without a bounds check.
    ///
    /// # Safety
    /// The caller must have already validated that a top element exists (e.g. a
    /// prior `top_mut()?`/`pop1()?` in the same stack-neutral opcode) and must
    /// not have changed the stack depth since, so `self.offset` is in bounds.
    #[expect(unsafe_code, reason = "top validated by caller; depth unchanged")]
    #[inline]
    pub unsafe fn set_top_unchecked(&mut self, value: U256) {
        unsafe {
            self.values.0.get_unchecked_mut(self.offset).write(value);
        }
    }

    /// Pop the top value and return it together with a mutable reference to the new top.
    /// For binary ops: `let (&a, b) = pop1_and_top_mut()?; *b = f(a, *b)` writes the result
    /// in place (one `offset` write instead of `pop::<2>` + `push`'s two), where `a` is the
    /// original top and `*b` the original second operand.
    ///
    /// The popped value is returned by reference. Returned by value inside the `Result`, it
    /// would share its first byte with the error, and LLVM would copy it into a temporary in
    /// pieces that a 32-byte load can't forward from, stalling every EQ.
    #[inline]
    pub fn pop1_and_top_mut(&mut self) -> Result<(&U256, &mut U256), ExceptionalHalt> {
        let new_top = self.offset.wrapping_add(1);
        if new_top >= STACK_LIMIT {
            return Err(ExceptionalHalt::StackUnderflow);
        }
        self.offset = new_top;
        let (popped, rest) = self.values.0.split_at_mut(new_top);
        match (popped.last(), rest.first_mut()) {
            // SAFETY: `popped.last()` is at the previous `self.offset` and `rest.first_mut()` is
            // at `new_top = old_offset + 1 < STACK_LIMIT`; both slots were initialized.
            #[expect(unsafe_code, reason = "old_offset and old_offset + 1 are initialized")]
            (Some(a), Some(b)) => Ok(unsafe { (a.assume_init_ref(), b.assume_init_mut()) }),
            // Unreachable: `new_top` is at least 1 and below the length, so neither half is empty.
            _ => Err(ExceptionalHalt::StackUnderflow),
        }
    }

    /// Push a single U256 value to the stack, faster than the generic push.
    #[inline]
    pub fn push(&mut self, value: U256) -> Result<(), ExceptionalHalt> {
        // Since the stack grows downwards, when an offset underflow is detected the stack is
        // overflowing.
        let next_offset = self
            .offset
            .checked_sub(1)
            .ok_or(ExceptionalHalt::StackOverflow)?;

        // The following index cannot fail because `next_offset` has already been checked and
        // `self.offset` is known to be within `STACK_LIMIT`.
        // Store each limb individually via raw pointer so LLVM treats them as 4 independent i64
        // scalars without creating `&mut U256` to uninitialized memory.
        // This prevents LLVM from grouping limbs[1..3] into a [24 x i8] alloca that would
        // then need a memset + memcpy round-trip for values with known-zero upper limbs
        // (e.g. PUSH1-PUSH31), allowing it to emit direct zero stores instead.
        #[expect(unsafe_code, reason = "next_offset == self.offset - 1 < STACK_LIMIT")]
        unsafe {
            let slot_ptr: *mut U256 = self.values.0.get_unchecked_mut(next_offset).as_mut_ptr();
            let limbs = core::ptr::addr_of_mut!((*slot_ptr).0).cast::<u64>();
            limbs.write(value.0[0]);
            limbs.add(1).write(value.0[1]);
            limbs.add(2).write(value.0[2]);
            limbs.add(3).write(value.0[3]);
        }
        self.offset = next_offset;

        Ok(())
    }

    #[inline(always)]
    pub fn push_u64(&mut self, value: u64) -> Result<(), ExceptionalHalt> {
        let next_offset = self
            .offset
            .checked_sub(1)
            .ok_or(ExceptionalHalt::StackOverflow)?;

        #[expect(unsafe_code, reason = "next_offset == self.offset - 1 < STACK_LIMIT")]
        unsafe {
            crate::opcode_handlers::bitwise_comparison::store_u64_uninit(
                self.values.0.get_unchecked_mut(next_offset),
                value,
            );
        }
        self.offset = next_offset;

        Ok(())
    }

    #[inline(always)]
    pub fn dup_dyn(&mut self, depth: usize) -> Result<(), ExceptionalHalt> {
        let index = self
            .offset
            .checked_add(depth)
            .filter(|&i| i < STACK_LIMIT)
            .ok_or(ExceptionalHalt::StackUnderflow)?;
        let next_offset = self
            .offset
            .checked_sub(1)
            .ok_or(ExceptionalHalt::StackOverflow)?;

        #[expect(
            unsafe_code,
            reason = "index < STACK_LIMIT, next_offset < STACK_LIMIT, index != next_offset"
        )]
        unsafe {
            let base = self.values.0.as_mut_ptr();
            std::ptr::copy_nonoverlapping(base.add(index), base.add(next_offset), 1);
        }
        self.offset = next_offset;
        Ok(())
    }

    #[inline(always)]
    pub fn swap_dyn(&mut self, depth: usize) -> Result<(), ExceptionalHalt> {
        let index = self
            .offset
            .checked_add(depth)
            .filter(|&i| i < STACK_LIMIT)
            .ok_or(ExceptionalHalt::StackUnderflow)?;
        #[expect(unsafe_code, reason = "self.offset < index < STACK_LIMIT")]
        unsafe {
            assert_unchecked(self.offset < STACK_LIMIT);
        }
        self.values.0.swap(self.offset, index);
        Ok(())
    }

    /// Swaps the elements at `depth_a` and `depth_b` (0-indexed from the top of the stack).
    #[inline(always)]
    pub fn exchange(&mut self, depth_a: usize, depth_b: usize) -> Result<(), ExceptionalHalt> {
        let q = self
            .offset
            .checked_add(depth_a)
            .filter(|&i| i < STACK_LIMIT)
            .ok_or(ExceptionalHalt::StackUnderflow)?;
        let r = self
            .offset
            .checked_add(depth_b)
            .filter(|&i| i < STACK_LIMIT)
            .ok_or(ExceptionalHalt::StackUnderflow)?;
        self.values.0.swap(q, r);
        Ok(())
    }

    #[inline]
    pub fn push_zero(&mut self) -> Result<(), ExceptionalHalt> {
        // Since the stack grows downwards, when an offset underflow is detected the stack is
        // overflowing.
        let next_offset = self
            .offset
            .checked_sub(1)
            .ok_or(ExceptionalHalt::StackOverflow)?;

        // The following index cannot fail because `next_offset` has already been checked and
        // `self.offset` is known to be within `STACK_LIMIT`.
        #[expect(unsafe_code, reason = "next_offset == self.offset - 1 < STACK_LIMIT")]
        unsafe {
            crate::opcode_handlers::bitwise_comparison::store_u64_uninit(
                self.values.0.get_unchecked_mut(next_offset),
                0,
            );
        }
        self.offset = next_offset;

        Ok(())
    }

    pub fn len(&self) -> usize {
        // The following operation cannot underflow because `self.offset` is known to be less than
        // or equal to `STACK_LIMIT`.
        #[expect(clippy::arithmetic_side_effects)]
        {
            STACK_LIMIT - self.offset
        }
    }

    pub fn is_empty(&self) -> bool {
        self.offset == STACK_LIMIT
    }

    #[inline(always)]
    pub fn swap<const N: usize>(&mut self) -> Result<(), ExceptionalHalt> {
        // Compile-time check that ensures `self.offset + N` is safe,
        // since self.offset is bounded by STACK_LIMIT
        const {
            assert!(STACK_LIMIT.checked_add(N).is_some());
        }
        #[expect(clippy::arithmetic_side_effects)]
        let index = self.offset + N;

        if index >= STACK_LIMIT {
            return Err(ExceptionalHalt::StackUnderflow);
        }

        #[expect(unsafe_code, reason = "self.offset always < STACK_LIMIT")]
        unsafe {
            assert_unchecked(self.offset < STACK_LIMIT)
        };

        self.values.0.swap(self.offset, index);
        Ok(())
    }

    pub fn clear(&mut self) {
        self.offset = STACK_LIMIT;
    }

    /// Pushes a copy of the value at depth N
    #[inline]
    pub fn dup<const N: usize>(&mut self) -> Result<(), ExceptionalHalt> {
        // Compile-time check that ensures `self.offset + N` is safe,
        // since self.offset is bounded by STACK_LIMIT
        const {
            assert!(STACK_LIMIT.checked_add(N).is_some());
        }
        #[expect(clippy::arithmetic_side_effects)]
        let index = self.offset + N;
        if index >= STACK_LIMIT {
            return Err(ExceptionalHalt::StackUnderflow);
        }

        self.offset = self
            .offset
            .checked_sub(1)
            .ok_or(ExceptionalHalt::StackOverflow)?;

        #[expect(
            unsafe_code,
            reason = "index < STACK_LIMIT, self.offset < STACK_LIMIT, index != self.offset"
        )]
        unsafe {
            let base = self.values.0.as_mut_ptr();
            std::ptr::copy_nonoverlapping(base.add(index), base.add(self.offset), 1);
        }
        Ok(())
    }
}

impl Default for Stack {
    #[inline]
    fn default() -> Self {
        // SAFETY: `AlignedStackValues` wraps `[MaybeUninit<U256>; STACK_LIMIT]`, which has no
        // initialization validity requirement. Leaving slots `0..STACK_LIMIT` uninitialized avoids
        // a 32 KiB `memset` on every cold nested `CALL` depth; `offset` starts at `STACK_LIMIT`
        // so no slot is read before it is initialized by a push.
        #[expect(unsafe_code, reason = "MaybeUninit array requires no initialization")]
        let values = unsafe { Box::<AlignedStackValues>::new_uninit().assume_init() };
        Self {
            values,
            offset: STACK_LIMIT,
        }
    }
}

impl Clone for Stack {
    fn clone(&self) -> Self {
        let mut cloned = Self::default();
        let offset = self.offset.min(STACK_LIMIT);
        #[expect(clippy::indexing_slicing, reason = "offset is clamped to STACK_LIMIT")]
        cloned.values.0[offset..].copy_from_slice(&self.values.0[offset..]);
        cloned.offset = offset;
        cloned
    }
}

impl PartialEq for Stack {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for Stack {}

impl fmt::Debug for Stack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct StackValues<'a>(&'a [U256]);

        impl fmt::Debug for StackValues<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_list().entries(self.0.iter().rev()).finish()
            }
        }

        f.debug_tuple("Stack")
            .field(&StackValues(self.as_slice()))
            .finish()
    }
}

impl Hash for Stack {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state);
    }
}

#[derive(Debug)]
/// A call frame, or execution environment, is the context in which
/// the EVM is currently executing.
/// One context can trigger another with opcodes like CALL or CREATE.
/// Call frames relationships can be thought of as a parent-child relation.
pub struct CallFrame {
    // --- Hot per-opcode fields packed together for cache-line locality ---
    /// Program Counter (kept `pub(crate)` so external callers cannot set out-of-bounds PCs).
    pub(crate) pc: usize,
    /// Keeps track of the remaining gas in the current context.
    ///
    /// This is a i64 for performance reasons, to allow faster gas cost substraction and checks.
    ///
    /// Additionally, gas limit won't be a problem since https://eips.ethereum.org/EIPS/eip-7825 limits it to 2^24, which is lower than i64::MAX.
    pub gas_remaining: i64,
    pub stack: Stack,
    /// Bytecode to execute.
    /// Its hash field will be bogus for initcodes, as it is inaccessible to the VM
    /// unless associated to an account, which doesn't happen for its initcode.
    /// Kept `pub(crate)` so external callers cannot overwrite it without invalidating `basic_blocks`.
    pub(crate) bytecode: Code,
    /// Thread-local handle to the compiled basic-block table for `bytecode`.
    pub(crate) basic_blocks: Option<crate::basic_block::BasicBlockHandle>,
    pub memory: Memory,
    /// Data sent along the transaction. Empty in CREATE transactions.
    pub calldata: CallData,
    /// Indicates if current context is static (if it is, it can't alter state)
    pub is_static: bool,
    /// Max gas a callframe can use
    pub gas_limit: u64,
    // --- Warm / per-call metadata ---
    /// Address of the account that sent the message
    pub msg_sender: Address,
    /// Address of the recipient of the message
    pub to: Address,
    /// Address of the code to execute. Usually the same as `to`, but can be different
    pub code_address: Address,
    /// Value sent along the transaction
    pub msg_value: U256,
    /// Return data of the CURRENT CONTEXT (see docs for more details)
    pub output: ReturnData,
    /// Return data of the SUB-CONTEXT (see docs for more details)
    pub sub_return_data: ReturnData,
    /// Call stack current depth
    pub depth: usize,
    /// This is set to true if the function that created this callframe is CREATE or CREATE2
    pub is_create: bool,
    /// Checkpoint into `VM::state_journal` marking where this call frame's state mutations begin,
    /// so reverting the frame replays and pops only its journal tail in O(writes) without
    /// per-frame HashMaps or parent merges on success.
    pub journal_checkpoint: StateJournalCheckpoint,
    /// Return data offset
    pub ret_offset: usize,
    /// Return data size
    pub ret_size: usize,
    /// If true then transfer value from caller to callee
    pub should_transfer_value: bool,
    /// EIP-8037: snapshot of VM.state_gas_used (signed) at child-frame entry.
    /// Used to restore parent's state_gas_used on child revert.
    pub state_gas_used_at_entry: i64,
    /// EIP-8037: EELS per-frame `state_gas_spilled`; LIFO refund source;
    /// propagated to parent on child success.
    pub frame_state_gas_spilled: u64,
    /// EIP-8037 (#3002): whether this CREATE/CREATE2 child's target address was
    /// already alive (existed and non-empty) before the create mutated state.
    /// Read in `handle_return_create` to refund the unconditional new-account
    /// state gas on the success path (no new account leaf is created).
    pub target_alive: bool,
    /// EIP-8037: whether the parent charged new-account state gas for this CALL
    /// (value transfer to an empty account). Refunded on child revert/error,
    /// mirroring EELS `generic_call` `credit_state_gas_refund(NEW_ACCOUNT)`.
    pub new_account_state_gas_charged: bool,
}

/// Compact account-metadata snapshot stored in [`StateJournal`] without an embedded
/// `SeededHashMap` for storage (eliminating per-backup `RandomState` initialization).
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct AccountBackupSnapshot {
    pub info: AccountInfo,
    pub status: AccountStatus,
    pub has_storage: bool,
    pub exists: bool,
}

impl AccountBackupSnapshot {
    #[inline(always)]
    pub fn from_account(account: &LevmAccount) -> Self {
        Self {
            info: account.info.clone(),
            status: account.status.clone(),
            has_storage: account.has_storage,
            exists: account.exists,
        }
    }
}

/// O(1) Copy checkpoint into [`StateJournal`], replacing per-frame `CallFrameBackup` HashMaps
/// and `PrepareRegionBackupMarker` sets.
///
/// Keeps BAL checkpoints out-of-line in [`StateJournal::bal_checkpoints`] so every `CallFrame`
/// stays compact (32 B on 64-bit instead of 80 B) and `Copy`.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub struct StateJournalCheckpoint {
    pub accounts_len: usize,
    pub slots_len: usize,
    pub displaced_storage_len: u32,
    pub codes_len: u32,
    /// `StateJournal::bal_checkpoints.len()` at checkpoint creation (used to truncate nested
    /// descendant BAL checkpoints on rollback), and the index of this checkpoint's own BAL
    /// checkpoint when [`Self::has_bal_checkpoint`].
    pub bal_checkpoints_len: u32,
    pub has_bal_checkpoint: bool,
    /// `StateJournal::frame_approvals.len()` at checkpoint creation.
    pub frame_approvals_len: u8,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<StateJournalCheckpoint>() == 32);

/// EIP-8141 approval context of a frame transaction: what its `APPROVE`s have granted so far.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub struct FrameApprovals {
    /// `sender_approved`: later frames may run in `SENDER` mode.
    pub sender_approved: bool,
    /// `payer`: the account that approved payment and was charged the maximum cost. `None`
    /// until payment is approved.
    pub payer: Option<Address>,
}

/// Flat chronological undo journal owned by [`VM`].
///
/// - Entering a call frame / prepare region / atomic batch takes a `Copy` [`StateJournalCheckpoint`]
///   (zero heap allocations, zero `RandomState` seeding).
/// - Returning successfully from a child frame is an O(1) no-op: the child's entries stay on the
///   journal tail so any ancestor revert rolls them back in reverse chronological order.
/// - Reverting drains the journal tail back to the checkpoint in reverse order, restoring exact
///   pre-checkpoint values (mathematically equivalent to first-write-wins `CallFrameBackup`).
#[derive(Debug, Default)]
pub struct StateJournal {
    pub accounts: Vec<(Address, AccountBackupSnapshot)>,
    pub slots: Vec<(Address, H256, U256)>,
    /// Whole-account storage tables displaced by `SELFDESTRUCT` wipe/clear so
    /// `rollback` / `undo_last_transaction` restores committed prior-tx slots and
    /// pre-flush dirty baselines verbatim. Empty on >99.99% of transactions.
    pub displaced_storage: Vec<(Address, crate::account::AccountStorage)>,
    pub inserted_code_hashes: Vec<H256>,
    /// Side stack of EIP-7928 BAL checkpoints pushed only when `bal_recorder.is_some()`.
    bal_checkpoints: Vec<BlockAccessListCheckpoint>,
    /// The EIP-8141 approval context after each `APPROVE` still in effect, the current one last.
    /// Kept here so that whatever rolls back an `APPROVE`'s nonce increment and payer debit, a
    /// call, a frame, an atomic batch or the transaction, rolls back the approval with them. An
    /// approval already granted cannot be granted again, so it never holds more than two.
    frame_approvals: Vec<FrameApprovals>,
    /// Minimum index past which duplicate writes to the same key may be elided
    /// without crossing any live checkpoint.
    dedup_floor_accounts: usize,
    dedup_floor_slots: usize,
    /// Monotonic epoch bumped on every checkpoint/rollback so `SlotEntry::journal_epoch` and
    /// `slot_dedup` bound per-frame slot journal entries to 1 per distinct slot without clearing
    /// on every frame. Starts at `1` on tx start and saturates to `0` (disabling elision) on
    /// `u32::MAX` overflow so a wrapped epoch can never alias an earlier frame in the same tx.
    pub(crate) dedup_epoch: u32,
    /// Lazily initialized only when a single frame writes more than `LINEAR_DEDUP_LIMIT`
    /// distinct slots via the non-entry fallback path.
    slot_dedup: Option<SeededHashMap<(Address, H256), u32>>,
}

thread_local! {
    static STATE_JOURNAL_POOL: RefCell<Option<StateJournal>> = const { RefCell::new(None) };
}

impl StateJournal {
    const MAX_POOLED_CAP: usize = 4_096;
    const LINEAR_DEDUP_LIMIT: usize = 8;

    /// Resets epoch counter for a brand-new transaction (whose `tx_epoch` is fresh, so every
    /// `SlotEntry::journal_epoch` resets to 0 on `sync_epoch`).
    #[inline]
    pub fn prepare_for_new_tx(&mut self) {
        self.dedup_epoch = 1;
    }

    /// Clears all entries and enforces bounded buffer capacities before parking this journal
    /// in a per-tx or per-block pool.
    #[inline]
    pub fn clear_and_cap_for_pool(&mut self) {
        self.clear();
        if self.accounts.capacity() > Self::MAX_POOLED_CAP
            || self.slots.capacity() > Self::MAX_POOLED_CAP
            || self.displaced_storage.capacity() > 16
            || self.inserted_code_hashes.capacity() > Self::MAX_POOLED_CAP
            || self.bal_checkpoints.capacity() > 64
            || self
                .slot_dedup
                .as_ref()
                .is_some_and(|m| m.capacity() > Self::MAX_POOLED_CAP)
        {
            self.shrink_oversized_buffers();
        }
    }

    #[cold]
    #[inline(never)]
    fn shrink_oversized_buffers(&mut self) {
        if self.accounts.capacity() > Self::MAX_POOLED_CAP {
            self.accounts.shrink_to(256);
        }
        if self.slots.capacity() > Self::MAX_POOLED_CAP {
            self.slots.shrink_to(256);
        }
        if self.displaced_storage.capacity() > 16 {
            self.displaced_storage = Vec::new();
        }
        if self.inserted_code_hashes.capacity() > Self::MAX_POOLED_CAP {
            self.inserted_code_hashes.shrink_to(64);
        }
        if self.bal_checkpoints.capacity() > 64 {
            self.bal_checkpoints.shrink_to(16);
        }
        if let Some(map) = self.slot_dedup.as_mut()
            && map.capacity() > Self::MAX_POOLED_CAP
        {
            map.clear();
            map.shrink_to(256);
        }
    }

    #[inline]
    pub fn take_pooled() -> Self {
        let mut sj = STATE_JOURNAL_POOL
            .try_with(|cell| cell.try_borrow_mut().ok().and_then(|mut slot| slot.take()))
            .ok()
            .flatten()
            .unwrap_or_default();
        // Fresh tx has a new `tx_epoch`, so all `SlotEntry::journal_epoch` values will be
        // reset to 0 on `sync_epoch(tx_epoch)` and restarting `dedup_epoch` at 1 is exact.
        sj.prepare_for_new_tx();
        sj
    }

    #[inline]
    pub fn return_to_pool(mut self) {
        self.clear_and_cap_for_pool();
        let _ = STATE_JOURNAL_POOL.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                *slot = Some(self);
            }
        });
    }

    #[inline(always)]
    fn bump_epoch(&mut self) {
        if self.dedup_epoch == 0 {
            // Saturated after u32::MAX checkpoints in one tx; keep 0 (no elision) until `clear()`.
            return;
        }
        self.dedup_epoch = self.dedup_epoch.checked_add(1).unwrap_or(0);
    }

    #[inline(always)]
    pub fn checkpoint(
        &mut self,
        bal_checkpoint: Option<BlockAccessListCheckpoint>,
    ) -> StateJournalCheckpoint {
        self.dedup_floor_accounts = self.accounts.len();
        self.dedup_floor_slots = self.slots.len();
        self.bump_epoch();
        let bal_checkpoints_len = u32::try_from(self.bal_checkpoints.len()).unwrap_or(u32::MAX);
        let has_bal_checkpoint = bal_checkpoint.is_some();
        self.bal_checkpoints.extend(bal_checkpoint);
        StateJournalCheckpoint {
            accounts_len: self.accounts.len(),
            slots_len: self.slots.len(),
            displaced_storage_len: u32::try_from(self.displaced_storage.len()).unwrap_or(u32::MAX),
            codes_len: u32::try_from(self.inserted_code_hashes.len()).unwrap_or(u32::MAX),
            bal_checkpoints_len,
            has_bal_checkpoint,
            frame_approvals_len: u8::try_from(self.frame_approvals.len()).unwrap_or(u8::MAX),
        }
    }

    /// Returns the BAL checkpoint associated with `cp`, if any.
    #[inline]
    pub fn bal_checkpoint(
        &self,
        cp: &StateJournalCheckpoint,
    ) -> Option<&BlockAccessListCheckpoint> {
        if !cp.has_bal_checkpoint {
            return None;
        }
        self.bal_checkpoints
            .get(usize::try_from(cp.bal_checkpoints_len).ok()?)
    }

    /// The EIP-8141 approval context in effect.
    #[inline]
    pub fn frame_approvals(&self) -> FrameApprovals {
        self.frame_approvals.last().copied().unwrap_or_default()
    }

    /// Makes `approvals` the approval context in effect, until a rollback to an earlier
    /// checkpoint.
    #[inline]
    pub fn record_frame_approvals(&mut self, approvals: FrameApprovals) {
        self.frame_approvals.push(approvals);
    }

    /// Releases any BAL checkpoints captured at or after `checkpoint` once the associated frame
    /// or elided transfer succeeds. Because child frames commit in strict LIFO order, all live
    /// ancestor checkpoints (including any root checkpoint preserved for `BackupHook`) sit at
    /// indices `< checkpoint.bal_checkpoints_len`.
    #[inline(always)]
    pub fn commit_bal_checkpoint(&mut self, checkpoint: StateJournalCheckpoint) {
        if !self.bal_checkpoints.is_empty() {
            let truncate_len = usize::try_from(checkpoint.bal_checkpoints_len)
                .unwrap_or(self.bal_checkpoints.len());
            if self.bal_checkpoints.len() > truncate_len {
                self.bal_checkpoints.truncate(truncate_len);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn bal_checkpoints_len(&self) -> usize {
        self.bal_checkpoints.len()
    }

    #[inline(always)]
    pub fn record_account(&mut self, address: Address, account: &LevmAccount) {
        self.record_account_parts(
            address,
            &account.info,
            &account.status,
            account.has_storage,
            account.exists,
        );
    }

    #[inline(always)]
    pub fn record_account_parts(
        &mut self,
        address: Address,
        info: &ethrex_common::types::AccountInfo,
        status: &crate::account::AccountStatus,
        has_storage: bool,
        exists: bool,
    ) {
        if self.accounts.len() > self.dedup_floor_accounts
            && self.accounts.last().is_some_and(|(a, _)| *a == address)
        {
            return;
        }
        self.accounts.push((
            address,
            AccountBackupSnapshot {
                info: info.clone(),
                status: status.clone(),
                has_storage,
                exists,
            },
        ));
    }

    /// O(1) slot-backup recording using the unified [`crate::account::SlotEntry::journal_epoch`]
    /// field: avoids linear scans and secondary `slot_dedup` hash probes entirely.
    ///
    /// Caller MUST have already synced the entry's `tx_epoch` (`SlotEntry::sync_epoch`) so
    /// stale `journal_epoch` values from prior transactions were reset to `0`.
    #[inline(always)]
    pub fn record_slot_with_entry(
        &mut self,
        address: Address,
        key: H256,
        current_value: U256,
        entry_journal_epoch: &mut u32,
    ) {
        let epoch = self.dedup_epoch;
        if epoch != 0 {
            if *entry_journal_epoch == epoch {
                return;
            }
            *entry_journal_epoch = epoch;
        }
        self.slots.push((address, key, current_value));
    }

    #[inline(always)]
    pub fn record_slot(&mut self, address: Address, key: H256, current_value: U256) {
        let floor = self.dedup_floor_slots;
        let frame_slots = self.slots.get(floor..).unwrap_or_default();
        if frame_slots.len() <= Self::LINEAR_DEDUP_LIMIT {
            if frame_slots
                .iter()
                .any(|(a, k, _)| *a == address && *k == key)
            {
                return;
            }
            if frame_slots.len() == Self::LINEAR_DEDUP_LIMIT && self.dedup_epoch != 0 {
                let epoch = self.dedup_epoch;
                let map = self.slot_dedup.get_or_insert_with(Default::default);
                for &(a, k, _) in frame_slots {
                    map.insert((a, k), epoch);
                }
                map.insert((address, key), epoch);
            }
            self.slots.push((address, key, current_value));
            return;
        }
        let epoch = self.dedup_epoch;
        if epoch != 0 {
            let map = self.slot_dedup.get_or_insert_with(Default::default);
            if map.insert((address, key), epoch) == Some(epoch) {
                return;
            }
        }
        self.slots.push((address, key, current_value));
    }

    #[inline(always)]
    pub fn record_inserted_code(&mut self, code_hash: H256) {
        self.inserted_code_hashes.push(code_hash);
    }

    #[inline]
    pub fn record_displaced_storage(
        &mut self,
        address: Address,
        storage: crate::account::AccountStorage,
    ) {
        if !storage.is_empty() || !storage.dirty_slots.is_empty() {
            self.displaced_storage.push((address, storage));
        }
    }

    #[inline]
    pub fn clear(&mut self) {
        self.accounts.clear();
        self.slots.clear();
        self.displaced_storage.clear();
        self.inserted_code_hashes.clear();
        self.bal_checkpoints.clear();
        self.frame_approvals.clear();
        self.dedup_floor_accounts = 0;
        self.dedup_floor_slots = 0;
        // Advance `dedup_epoch` rather than resetting to `1` so a logical `clear()` inside an
        // existing VM/tx can never alias a `SlotEntry::journal_epoch` stamped earlier in the tx.
        self.bump_epoch();
        if let Some(map) = self.slot_dedup.as_mut() {
            map.clear();
        }
    }

    /// Reverts all mutations recorded since `checkpoint` in reverse chronological order.
    #[inline(always)]
    pub fn rollback(
        &mut self,
        checkpoint: StateJournalCheckpoint,
        db: &mut GeneralizedDatabase,
    ) -> Result<(), VMError> {
        self.rollback_with_mode(checkpoint, db, true)
    }

    /// Reverts all mutations recorded since `checkpoint` while preserving `checkpoint`'s own
    /// BAL snapshot in `self.bal_checkpoints` (for non-consuming rollback when `BackupHook`
    /// still reads the root BAL checkpoint during `finalize_execution`).
    #[inline(always)]
    pub fn rollback_preserving_bal_checkpoint(
        &mut self,
        checkpoint: StateJournalCheckpoint,
        db: &mut GeneralizedDatabase,
    ) -> Result<(), VMError> {
        self.rollback_with_mode(checkpoint, db, false)
    }

    #[inline(always)]
    fn rollback_with_mode(
        &mut self,
        checkpoint: StateJournalCheckpoint,
        db: &mut GeneralizedDatabase,
        consume_bal_checkpoint: bool,
    ) -> Result<(), VMError> {
        self.frame_approvals
            .truncate(usize::from(checkpoint.frame_approvals_len));
        // Fast path: empty rollback (read-only / static / early-reverting sub-call with no
        // state writes and no active BAL checkpoints).
        if self.accounts.len() == checkpoint.accounts_len
            && self.slots.len() == checkpoint.slots_len
            && self.displaced_storage.len()
                == usize::try_from(checkpoint.displaced_storage_len).unwrap_or(usize::MAX)
            && self.inserted_code_hashes.len()
                == usize::try_from(checkpoint.codes_len).unwrap_or(usize::MAX)
            && self.bal_checkpoints.len()
                == usize::try_from(checkpoint.bal_checkpoints_len).unwrap_or(usize::MAX)
            && !checkpoint.has_bal_checkpoint
        {
            self.dedup_floor_accounts = self.dedup_floor_accounts.min(checkpoint.accounts_len);
            self.dedup_floor_slots = self.dedup_floor_slots.min(checkpoint.slots_len);
            self.bump_epoch();
            return Ok(());
        }
        self.rollback_slow(checkpoint, db, consume_bal_checkpoint)
    }

    #[inline(never)]
    fn rollback_slow(
        &mut self,
        checkpoint: StateJournalCheckpoint,
        db: &mut GeneralizedDatabase,
        consume_bal_checkpoint: bool,
    ) -> Result<(), VMError> {
        let displaced_len = usize::try_from(checkpoint.displaced_storage_len)
            .unwrap_or(self.displaced_storage.len());
        let codes_len =
            usize::try_from(checkpoint.codes_len).unwrap_or(self.inserted_code_hashes.len());
        let bal_checkpoints_len =
            usize::try_from(checkpoint.bal_checkpoints_len).unwrap_or(self.bal_checkpoints.len());

        for (address, account) in self.accounts.drain(checkpoint.accounts_len..).rev() {
            if let Some(current_account) = db.current_accounts_state.get_mut(&address) {
                let needs_dirty = current_account.is_unmodified()
                    && !matches!(account.status, crate::account::AccountStatus::Unmodified);
                current_account.info = account.info;
                current_account.status = account.status;
                current_account.has_storage = account.has_storage;
                current_account.exists = account.exists;
                if needs_dirty {
                    db.dirty_accounts.push(address);
                }
            }
        }
        for (address, mut storage) in self.displaced_storage.drain(displaced_len..).rev() {
            storage.scrub_tx_flags_preserving_dirty();
            if let Some(current_account) = db.current_accounts_state.get_mut(&address) {
                let old_dirty = current_account.storage.dirty_slots.len();
                let new_dirty = storage.dirty_slots.len();
                current_account.storage = storage;
                db.pending_dirty_slots = db
                    .pending_dirty_slots
                    .saturating_sub(old_dirty)
                    .saturating_add(new_dirty);
            }
        }
        for (address, key, value) in self.slots.drain(checkpoint.slots_len..).rev() {
            let account = db
                .current_accounts_state
                .get_mut(&address)
                .ok_or(InternalError::AccountNotFound)?;
            let prev_len = account.storage.dirty_slots.len();
            account.storage.write_slot(key, value, value);
            if account.storage.dirty_slots.len() > prev_len {
                db.pending_dirty_slots = db.pending_dirty_slots.saturating_add(1);
            }
        }
        for code_hash in self.inserted_code_hashes.drain(codes_len..).rev() {
            db.evict_reverted_code(&code_hash);
        }
        self.dedup_floor_accounts = self.dedup_floor_accounts.min(checkpoint.accounts_len);
        self.dedup_floor_slots = self.dedup_floor_slots.min(checkpoint.slots_len);
        self.bump_epoch();
        if checkpoint.has_bal_checkpoint {
            if let Some(bal_cp) = self.bal_checkpoints.get(bal_checkpoints_len).cloned() {
                if let Some(recorder) = db.bal_recorder.as_mut() {
                    recorder.restore(bal_cp);
                }
                let truncate_len = if consume_bal_checkpoint {
                    bal_checkpoints_len
                } else {
                    bal_checkpoints_len.saturating_add(1)
                };
                self.bal_checkpoints.truncate(truncate_len);
            }
        } else {
            self.bal_checkpoints.truncate(bal_checkpoints_len);
        }
        Ok(())
    }

    /// Exports the current journal as a first-write-wins [`CallFrameBackup`] for cold-path
    /// consumers (`BackupHook`, `GeneralizedDatabase::tx_backup`).
    pub fn to_call_frame_backup(
        &self,
        bal_checkpoint: Option<BlockAccessListCheckpoint>,
    ) -> CallFrameBackup {
        let mut backup = CallFrameBackup {
            bal_checkpoint,
            ..Default::default()
        };
        for (address, snap) in &self.accounts {
            backup
                .original_accounts_info
                .entry(*address)
                .or_insert_with(|| LevmAccount {
                    info: snap.info.clone(),
                    storage: Default::default(),
                    status: snap.status.clone(),
                    has_storage: snap.has_storage,
                    exists: snap.exists,
                });
        }
        for &(address, key, value) in &self.slots {
            backup
                .original_account_storage_slots
                .entry((address, key))
                .or_insert(value);
        }
        for (address, storage) in &self.displaced_storage {
            if !backup
                .displaced_account_storage
                .iter()
                .any(|(a, _)| a == address)
            {
                backup
                    .displaced_account_storage
                    .push((*address, storage.clone()));
            }
        }
        backup
            .inserted_code_hashes
            .extend_from_slice(&self.inserted_code_hashes);
        backup
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub struct CallFrameBackup {
    /// Both maps are seeded: the
    /// accounts and slots a frame touches are chosen by contract code.
    pub original_accounts_info: SeededHashMap<Address, LevmAccount>,
    pub original_account_storage_slots: SeededHashMap<(Address, H256), U256>,
    /// Whole-account storage tables displaced by `SELFDESTRUCT` wipe/clear during the
    /// transaction, restored before `original_account_storage_slots` in `restore_cache_state`.
    pub displaced_account_storage: Vec<(Address, crate::account::AccountStorage)>,
    /// BAL checkpoint for EIP-7928 - used to restore state changes on revert
    /// while preserving touched_addresses.
    pub bal_checkpoint: Option<BlockAccessListCheckpoint>,
    /// Code hashes this frame inserted into the by-hash code cache
    /// (`GeneralizedDatabase::codes`) for codes it deployed. Removed from the
    /// cache on revert: a stale entry would make a later read of the same
    /// hash (from a pre-existing account) hit the cache instead of the store,
    /// hiding the read from execution-witness recording (EIP-8025).
    pub inserted_code_hashes: Vec<H256>,
}

impl CallFrameBackup {
    pub fn backup_account_info(
        &mut self,
        address: Address,
        account: &LevmAccount,
    ) -> Result<(), InternalError> {
        self.original_accounts_info
            .entry(address)
            .or_insert_with(|| LevmAccount {
                info: account.info.clone(),
                storage: Default::default(),
                status: account.status.clone(),
                has_storage: account.has_storage,
                exists: account.exists,
            });

        Ok(())
    }

    pub fn clear(&mut self) {
        self.original_accounts_info.clear();
        self.original_account_storage_slots.clear();
        self.displaced_account_storage.clear();
        self.bal_checkpoint = None;
        self.inserted_code_hashes.clear();
    }

    /// Merges `other` into `self`, per-address. For slots present in both,
    /// `other`'s values win. Callers MUST pass the older/more-original backup
    /// as `other` so the truly-original value is preserved (matches the
    /// `or_insert` semantic in `backup_storage_slot`).
    pub fn extend(&mut self, other: CallFrameBackup) {
        self.original_account_storage_slots
            .extend(other.original_account_storage_slots);
        self.original_accounts_info
            .extend(other.original_accounts_info);
        for (address, storage) in other.displaced_account_storage {
            if let Some(slot) = self
                .displaced_account_storage
                .iter_mut()
                .find(|(a, _)| *a == address)
            {
                slot.1 = storage;
            } else {
                self.displaced_account_storage.push((address, storage));
            }
        }
        self.inserted_code_hashes.extend(other.inserted_code_hashes);
        // Don't extend bal_checkpoint - it's specific to each call frame
    }

    /// Absorb another backup, keeping the EARLIEST original value for each
    /// account/slot (first-seen-wins). Mirrors `merge_call_frame_backup_with_parent`.
    /// Does NOT touch `bal_checkpoint` (set once at the tx level).
    ///
    /// Unlike `extend` (last-wins `HashMap::extend`), this preserves the value
    /// that was already recorded, which is required when accumulating per-frame
    /// backups into a tx-level rollback: the original to restore is the value
    /// from before the FIRST frame that modified it.
    pub fn absorb(&mut self, other: &CallFrameBackup) {
        for (address, account) in other.original_accounts_info.iter() {
            self.original_accounts_info
                .entry(*address)
                .or_insert_with(|| account.clone());
        }
        for (&slot_key, &value) in other.original_account_storage_slots.iter() {
            self.original_account_storage_slots
                .entry(slot_key)
                .or_insert(value);
        }
        for (address, storage) in &other.displaced_account_storage {
            if !self
                .displaced_account_storage
                .iter()
                .any(|(a, _)| a == address)
            {
                self.displaced_account_storage
                    .push((*address, storage.clone()));
            }
        }
    }
}

impl CallFrame {
    #[expect(
        clippy::too_many_arguments,
        reason = "inlined constructor, many args needed for performance"
    )]
    // Force inline, due to lot of arguments, inlining must be forced, and it is actually beneficial
    // because passing so much data is costly. Verified with samply.
    #[inline(always)]
    pub fn new(
        msg_sender: Address,
        to: Address,
        code_address: Address,
        bytecode: Code,
        msg_value: U256,
        calldata: CallData,
        is_static: bool,
        gas_limit: u64,
        depth: usize,
        should_transfer_value: bool,
        is_create: bool,
        ret_offset: usize,
        ret_size: usize,
        stack: Stack,
        memory: Memory,
    ) -> Self {
        // Note: Do not use ..Default::default() because it has runtime cost.

        #[expect(clippy::as_conversions, reason = "remaining gas conversion")]
        Self {
            gas_limit,
            gas_remaining: gas_limit as i64,
            msg_sender,
            to,
            code_address,
            bytecode,
            basic_blocks: None,
            msg_value,
            calldata,
            is_static,
            depth,
            should_transfer_value,
            is_create,
            ret_offset,
            ret_size,
            stack,
            memory,
            journal_checkpoint: StateJournalCheckpoint::default(),
            output: ReturnData::default(),
            pc: 0,
            sub_return_data: ReturnData::default(),
            state_gas_used_at_entry: 0,
            frame_state_gas_spilled: 0,
            target_alive: false,
            new_account_state_gas_charged: false,
        }
    }

    #[inline(always)]
    pub fn next_opcode(&self) -> u8 {
        // SAFETY: pc reaches at most bytecode_len + 32 (a PUSH32 at the last real
        // byte advances 33 total: +1 in the dispatch loop, +32 in the handler).
        // dispatch_buf() is bytecode_len + BYTECODE_PADDING (33) long, so the read
        // is always in bounds.
        #[expect(unsafe_code, reason = "pc bounded by padded bytecode len")]
        unsafe {
            *self.bytecode.dispatch_buf().get_unchecked(self.pc)
        }
    }

    pub fn pc(&self) -> usize {
        self.pc
    }

    /// Increases gas consumption of CallFrame and Environment, returning an error if the callframe gas limit is reached.
    #[inline(always)]
    #[expect(clippy::as_conversions, reason = "remaining gas conversion")]
    pub fn increase_consumed_gas(&mut self, gas: u64) -> Result<(), ExceptionalHalt> {
        // Reject costs > i64::MAX before narrowing to signed gas so release builds cannot wrap
        // large u64 costs into a negative i64 (crediting gas) and debug builds cannot panic.
        if gas > i64::MAX as u64 {
            self.gas_remaining = -1;
            return Err(ExceptionalHalt::OutOfGas);
        }
        self.gas_remaining = self.gas_remaining.saturating_sub(gas as i64);

        if self.gas_remaining < 0 {
            return Err(ExceptionalHalt::OutOfGas);
        }

        Ok(())
    }

    /// EELS' `check_gas`: assert gas is available without consuming it.
    #[inline(always)]
    #[expect(clippy::as_conversions, reason = "remaining gas conversion")]
    pub fn check_gas(&self, gas: u64) -> Result<(), ExceptionalHalt> {
        if self.gas_remaining < 0 || (self.gas_remaining as u64) < gas {
            return Err(ExceptionalHalt::OutOfGas);
        }
        Ok(())
    }

    pub fn set_code(&mut self, code: Code) -> Result<(), VMError> {
        self.bytecode = code;
        self.basic_blocks = None;
        Ok(())
    }
}

thread_local! {
    /// Emptied `VM::call_frames` buffer left by the last VM returned through
    /// `VM::reclaim_into_with_substate` on this thread, so the next VM reuses its capacity
    /// instead of allocating on its first sub-call and freeing at the end of every transaction.
    static CALL_FRAMES_POOL: RefCell<Option<Vec<CallFrame>>> = const { RefCell::new(None) };
}

/// Largest `call_frames` capacity kept for the next transaction (p99 call depth is ~10), so one
/// deep transaction cannot pin a large buffer for the rest of the thread's life.
pub(crate) const MAX_POOLED_CALL_FRAMES: usize = 16;

/// Takes the pooled, empty `call_frames` buffer, or a new empty one when the pool is empty.
#[inline]
pub(crate) fn take_pooled_call_frames() -> Vec<CallFrame> {
    CALL_FRAMES_POOL
        .try_with(|cell| cell.try_borrow_mut().ok().and_then(|mut slot| slot.take()))
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Empties `frames` and keeps it, shrunk to at most [`MAX_POOLED_CALL_FRAMES`], for the next
/// VM on this thread.
#[inline]
pub(crate) fn return_call_frames_to_pool(mut frames: Vec<CallFrame>) {
    frames.clear();
    if frames.capacity() > MAX_POOLED_CALL_FRAMES {
        frames.shrink_to(MAX_POOLED_CALL_FRAMES);
    }
    let _ = CALL_FRAMES_POOL.try_with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = Some(frames);
        }
    });
}

impl<'a> VM<'a> {
    /// Adds current calframe to call_frames, sets current call frame to the passed callframe.
    #[inline(always)]
    pub fn add_callframe(&mut self, new_call_frame: CallFrame) {
        // Reserve once on the first sub-call (p99 depth ~10, max 27): keeps the ~43% of txs that
        // never make a call alloc-free (`call_frames` starts empty, with the capacity an earlier
        // tx left in the pool or none), while avoiding the repeated reallocs a call-heavy tx
        // would otherwise incur as depth grows. A no-op when the pooled buffer already holds 8.
        if self.call_frames.is_empty() {
            self.call_frames.reserve(8);
        }
        let parent = std::mem::replace(&mut self.current_call_frame, new_call_frame);
        self.call_frames.push(parent);
        // Populate quickened basic-block table only on forks where fused dispatch is active
        // and when tracing / EIP-8141 validation aren't active.
        // Under `nightly-tco` (without `perf_opcode_timings`), Shanghai+ non-debug frames run
        // directly on raw bytecode via `run_dispatch_tco` and never read `basic_blocks`.
        #[cfg(all(
            feature = "nightly-tco",
            not(feature = "perf_opcode_timings"),
            not(target_os = "zkvm"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        let uses_tco = {
            #[cfg(feature = "debug")]
            let debug_enabled = self.debug_mode.enabled;
            #[cfg(not(feature = "debug"))]
            let debug_enabled = false;
            !debug_enabled
        };
        #[cfg(not(all(
            feature = "nightly-tco",
            not(feature = "perf_opcode_timings"),
            not(target_os = "zkvm"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        let uses_tco = false;

        if !uses_tco
            && self.env.config.fork >= ethrex_common::types::Fork::Shanghai
            && !self.opcode_tracer.active
            && !self.validation_observer.active
        {
            self.ensure_current_frame_basic_blocks();
        }
    }

    /// Populates `current_call_frame.basic_blocks` lazily from the global/thread-local cache.
    #[inline]
    pub fn ensure_current_frame_basic_blocks(&mut self) {
        if self.current_call_frame.basic_blocks.is_none()
            && self.current_call_frame.bytecode.len() >= 8
            && let Some(handle) = crate::basic_block::get_or_compile(
                &self.current_call_frame.bytecode,
                self.env.config.fork,
            )
        {
            self.current_call_frame.basic_blocks = Some(handle);
        }
    }

    #[inline(always)]
    pub fn pop_call_frame(&mut self) -> Result<CallFrame, InternalError> {
        let parent = self.call_frames.pop().ok_or(InternalError::CallFrame)?;
        Ok(std::mem::replace(&mut self.current_call_frame, parent))
    }

    pub fn is_initial_call_frame(&self) -> bool {
        self.call_frames.is_empty()
    }

    /// Restores the cache state to the state before changes made during the current callframe,
    /// preserving the checkpoint's BAL snapshot for `BackupHook::finalize_execution`.
    #[inline]
    pub fn restore_cache_state(&mut self) -> Result<(), VMError> {
        let checkpoint = self.current_call_frame.journal_checkpoint;
        self.state_journal
            .rollback_preserving_bal_checkpoint(checkpoint, self.db)
    }

    /// Consuming alias for [`Self::restore_cache_state`]; with the flat [`StateJournal`],
    /// rollback always drains the frame's journal tail in place with zero cloning.
    #[inline]
    pub fn restore_cache_state_consuming(&mut self) -> Result<(), VMError> {
        let checkpoint = std::mem::take(&mut self.current_call_frame.journal_checkpoint);
        self.state_journal.rollback(checkpoint, self.db)
    }

    #[inline(always)]
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "pc bounded by padded bytecode len"
    )]
    pub fn advance_pc(&mut self) {
        self.current_call_frame.pc += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::AccountInfo;

    #[test]
    fn absorb_keeps_earliest_original_value() {
        let addr = Address::from_low_u64_be(1);
        let mut acc = CallFrameBackup::default();

        let mut first = CallFrameBackup::default();
        first
            .original_account_storage_slots
            .insert((addr, H256::zero()), U256::from(10));

        let mut second = CallFrameBackup::default();
        second
            .original_account_storage_slots
            .insert((addr, H256::zero()), U256::from(20));

        acc.absorb(&first);
        acc.absorb(&second);

        // First-seen-wins: the earliest original (10) is preserved.
        let value = acc
            .original_account_storage_slots
            .get(&(addr, H256::zero()))
            .copied();
        assert_eq!(value, Some(U256::from(10)));
    }

    #[test]
    fn absorb_keeps_earliest_account_info() {
        let addr = Address::from_low_u64_be(2);
        let mut acc = CallFrameBackup::default();

        let first_acc = LevmAccount {
            info: AccountInfo {
                nonce: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut first = CallFrameBackup::default();
        first.original_accounts_info.insert(addr, first_acc);

        let second_acc = LevmAccount {
            info: AccountInfo {
                nonce: 2,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut second = CallFrameBackup::default();
        second.original_accounts_info.insert(addr, second_acc);

        acc.absorb(&first);
        acc.absorb(&second);

        let nonce = acc.original_accounts_info.get(&addr).map(|a| a.info.nonce);
        assert_eq!(nonce, Some(1));
    }

    #[test]
    fn stack_backing_is_32_byte_aligned() {
        assert_eq!(std::mem::align_of::<AlignedStackValues>(), 32);
        assert_eq!(
            std::mem::size_of::<AlignedStackValues>(),
            STACK_LIMIT.saturating_mul(std::mem::size_of::<U256>())
        );

        let mut stack = Stack::default();
        assert_eq!(stack.values.as_ptr().addr() & 31, 0);

        let push_res = stack.push(U256::from(0xdead_beef_u64));
        assert!(push_res.is_ok());

        let cloned = stack.clone();
        assert_eq!(cloned.values.as_ptr().addr() & 31, 0);
        assert_eq!(
            cloned.peek::<1>().ok().map(|s| s[0]),
            Some(U256::from(0xdead_beef_u64))
        );
    }

    #[test]
    fn stack_uninit_backing_all_ops_and_traits_are_sound() {
        use std::collections::hash_map::DefaultHasher;

        let mut stack = Stack::default();
        assert!(stack.is_empty());
        assert_eq!(stack.len(), 0);
        assert_eq!(stack.as_slice(), &[]);
        assert_eq!(stack.pop1(), Err(ExceptionalHalt::StackUnderflow));
        assert_eq!(stack.peek::<1>(), Err(ExceptionalHalt::StackUnderflow));
        assert_eq!(stack.top_mut(), Err(ExceptionalHalt::StackUnderflow));
        assert_eq!(
            stack.pop1_and_top_mut(),
            Err(ExceptionalHalt::StackUnderflow)
        );
        assert_eq!(format!("{stack:?}"), "Stack([])");

        // Exercise push, push_u64, push_zero, dup, dup_dyn, swap, swap_dyn, exchange, top_mut,
        // pop1_and_top_mut, pop, pop1, Clone, PartialEq, Debug, Hash, clear.
        assert!(stack.push(U256::from(10u64)).is_ok());
        assert!(stack.push_u64(20).is_ok());
        assert!(stack.push_zero().is_ok());
        assert!(stack.dup::<2>().is_ok()); // copies 10 to top -> [10, 0, 20, 10]
        assert!(stack.dup_dyn(2).is_ok()); // copies 20 to top -> [20, 10, 0, 20, 10]
        assert!(stack.swap::<1>().is_ok()); // [10, 20, 0, 20, 10]
        assert!(stack.swap_dyn(2).is_ok()); // [0, 20, 10, 20, 10]
        assert!(stack.exchange(1, 4).is_ok()); // [0, 10, 10, 20, 20]
        if let Ok(top) = stack.top_mut() {
            *top = U256::from(99u64);
        }
        assert_eq!(
            stack.as_slice(),
            &[
                U256::from(99u64),
                U256::from(10u64),
                U256::from(10u64),
                U256::from(20u64),
                U256::from(20u64),
            ]
        );

        let cloned = stack.clone();
        assert_eq!(stack, cloned);
        assert_eq!(format!("{stack:?}"), format!("{cloned:?}"));
        let mut h1 = DefaultHasher::new();
        let mut h2 = DefaultHasher::new();
        stack.hash(&mut h1);
        cloned.hash(&mut h2);
        assert_eq!(h1.finish(), h2.finish());

        // Different popped history in uninit prefix must NOT affect PartialEq or Hash.
        let mut stack_b = Stack::default();
        assert!(stack_b.push_u64(777).is_ok());
        let _ = stack_b.pop1();
        for &v in stack.as_slice().iter().rev() {
            assert!(stack_b.push(v).is_ok());
        }
        assert_eq!(stack, stack_b);

        if let Ok((&a, b)) = stack.pop1_and_top_mut() {
            assert_eq!(a, U256::from(99u64));
            *b = U256::from(111u64);
        }
        assert_eq!(
            stack.pop::<2>().copied(),
            Ok([U256::from(111u64), U256::from(10u64)])
        );
        assert_eq!(stack.pop1(), Ok(U256::from(20u64)));
        assert_eq!(stack.pop1(), Ok(U256::from(20u64)));
        assert!(stack.is_empty());

        stack.clear();
        assert!(stack.is_empty());
    }
}
