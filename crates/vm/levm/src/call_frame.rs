use crate::{
    account::{AccountStatus, LevmAccount},
    constants::STACK_LIMIT,
    db::gen_db::GeneralizedDatabase,
    errors::{ExceptionalHalt, InternalError, VMError},
    memory::{CallData, Memory},
    vm::VM,
};
use bytes::Bytes;
use ethrex_common::seeded_hash::SeededHashMap;
use ethrex_common::types::block_access_list::BlockAccessListCheckpoint;
use ethrex_common::{
    Address, H256, U256,
    types::{AccountInfo, Code},
};
use std::{
    fmt,
    hash::{Hash, Hasher},
    hint::assert_unchecked,
};

/// [`u64`]s that make up a [`U256`]
const U64_PER_U256: usize = U256::MAX.0.len();

#[derive(Clone, PartialEq, Eq)]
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
pub struct Stack {
    pub values: Box<[U256; STACK_LIMIT]>,
    pub offset: usize,
}

impl Stack {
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
        #[expect(unsafe_code)]
        let values = unsafe {
            self.values
                .get_unchecked(self.offset..)
                .first_chunk::<N>()
                .ok_or(ExceptionalHalt::StackUnderflow)?
        };
        // Due to previous error check in first_chunk, next_offset is guaranteed to be < STACK_LIMIT
        self.offset = next_offset;

        Ok(values)
    }

    #[inline]
    pub fn pop1(&mut self) -> Result<U256, ExceptionalHalt> {
        let value = *self
            .values
            .get(self.offset)
            .ok_or(ExceptionalHalt::StackUnderflow)?;
        // The following operation can never overflow as both `self.offset` and N are within
        // STACK_LIMIT (1024).
        self.offset = self.offset.wrapping_add(1);

        Ok(value)
    }

    /// Mutable reference to the top item without changing depth (one underflow check,
    /// no `offset` write). For stack-neutral unary ops (ISZERO, NOT, CLZ), replacing
    /// `pop1` + `push` with `*top_mut() = f(*top)` avoids the read-modify-write of the
    /// shared `offset`, which is the per-opcode serial dependency that pins dispatch IPC.
    #[inline]
    pub fn top_mut(&mut self) -> Result<&mut U256, ExceptionalHalt> {
        self.values
            .get_mut(self.offset)
            .ok_or(ExceptionalHalt::StackUnderflow)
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
            *self.values.get_unchecked_mut(self.offset) = value;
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
        if new_top >= self.values.len() {
            return Err(ExceptionalHalt::StackUnderflow);
        }
        self.offset = new_top;
        let (popped, rest) = self.values.split_at_mut(new_top);
        match (popped.last(), rest.first_mut()) {
            (Some(a), Some(b)) => Ok((a, b)),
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
        // Store each limb individually so LLVM treats them as 4 independent i64 scalars.
        // This prevents LLVM from grouping limbs[1..3] into a [24 x i8] alloca that would
        // then need a memset + memcpy round-trip for values with known-zero upper limbs
        // (e.g. PUSH1-PUSH31), allowing it to emit direct zero stores instead.
        #[expect(unsafe_code, reason = "next_offset == self.offset - 1 >= 0")]
        unsafe {
            let slot = self.values.get_unchecked_mut(next_offset);
            slot.0[0] = value.0[0];
            slot.0[1] = value.0[1];
            slot.0[2] = value.0[2];
            slot.0[3] = value.0[3];
        }
        self.offset = next_offset;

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
        #[expect(unsafe_code, reason = "next_offset == self.offset - 1 >= 0")]
        unsafe {
            *self
                .values
                .get_unchecked_mut(next_offset)
                .0
                .as_mut_ptr()
                .cast() = [0u64; U64_PER_U256];
        }
        self.offset = next_offset;

        Ok(())
    }

    pub fn len(&self) -> usize {
        // The following operation cannot underflow because `self.offset` is known to be less than
        // or equal to `self.values.len()` (aka. `STACK_LIMIT`).
        #[expect(clippy::arithmetic_side_effects)]
        {
            self.values.len() - self.offset
        }
    }

    pub fn is_empty(&self) -> bool {
        self.offset == self.values.len()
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

        if index >= self.values.len() {
            return Err(ExceptionalHalt::StackUnderflow);
        }

        #[expect(unsafe_code, reason = "self.offset always < STACK_LIMIT")]
        unsafe {
            assert_unchecked(self.offset < STACK_LIMIT)
        };

        self.values.swap(self.offset, index);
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
        if index >= self.values.len() {
            return Err(ExceptionalHalt::StackUnderflow);
        }

        self.offset = self
            .offset
            .checked_sub(1)
            .ok_or(ExceptionalHalt::StackOverflow)?;

        #[expect(unsafe_code, reason = "index < size, offset-1 >= 0")]
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.values.get_unchecked_mut(index).0.as_mut_ptr(),
                self.values.get_unchecked_mut(self.offset).0.as_mut_ptr(),
                U64_PER_U256,
            );
        }
        Ok(())
    }
}

impl Default for Stack {
    fn default() -> Self {
        Self {
            values: Box::new([U256::zero(); STACK_LIMIT]),
            offset: STACK_LIMIT,
        }
    }
}

impl fmt::Debug for Stack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct StackValues<'a>(&'a [U256]);

        impl fmt::Debug for StackValues<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_list().entries(self.0.iter().rev()).finish()
            }
        }

        #[expect(clippy::indexing_slicing)]
        f.debug_tuple("Stack")
            .field(&StackValues(&self.values[self.offset..]))
            .finish()
    }
}

impl Hash for Stack {
    #[expect(
        clippy::indexing_slicing,
        reason = "offset is always within bounds of values"
    )]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.values[self.offset..].hash(state);
    }
}

#[derive(Debug)]
/// A call frame, or execution environment, is the context in which
/// the EVM is currently executing.
/// One context can trigger another with opcodes like CALL or CREATE.
/// Call frames relationships can be thought of as a parent-child relation.
pub struct CallFrame {
    /// Max gas a callframe can use
    pub gas_limit: u64,
    /// Keeps track of the remaining gas in the current context.
    ///
    /// This is a i64 for performance reasons, to allow faster gas cost substraction and checks.
    ///
    /// Additionally, gas limit won't be a problem since https://eips.ethereum.org/EIPS/eip-7825 limits it to 2^24, which is lower than i64::MAX.
    pub gas_remaining: i64,
    /// Program Counter
    pub pc: usize,
    /// Address of the account that sent the message
    pub msg_sender: Address,
    /// Address of the recipient of the message
    pub to: Address,
    /// Address of the code to execute. Usually the same as `to`, but can be different
    pub code_address: Address,
    /// Bytecode to execute.
    /// Its hash field will be bogus for initcodes, as it is inaccessible to the VM
    /// unless associated to an account, which doesn't happen for its initcode.
    pub bytecode: Code,
    /// Value sent along the transaction
    pub msg_value: U256,
    pub stack: Stack,
    pub memory: Memory,
    /// Data sent along the transaction. Empty in CREATE transactions.
    pub calldata: CallData,
    /// Return data of the CURRENT CONTEXT (see docs for more details)
    pub output: Bytes,
    /// Return data of the SUB-CONTEXT (see docs for more details)
    pub sub_return_data: Bytes,
    /// Indicates if current context is static (if it is, it can't alter state)
    pub is_static: bool,
    /// Call stack current depth
    pub depth: usize,
    /// This is set to true if the function that created this callframe is CREATE or CREATE2
    pub is_create: bool,
    /// Where this frame's state changes begin in the transaction's [`StateJournal`], and the
    /// BAL checkpoint its revert restores. Reverting the frame undoes every change recorded
    /// from there on: its own and those of the children it committed.
    pub state_checkpoint: StateCheckpoint,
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

/// The original values a set of state changes replaced: for each account and slot, its value
/// before the first change, as read from the [`StateJournal`] for the consumers that keep a
/// backup beyond its frame (the tx-level undo snapshot, `BackupHook`, frame transactions).
#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub struct CallFrameBackup {
    /// Both maps are seeded: the
    /// accounts and slots a frame touches are chosen by contract code.
    pub original_accounts_info: SeededHashMap<Address, LevmAccount>,
    pub original_account_storage_slots: SeededHashMap<Address, SeededHashMap<H256, U256>>,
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
    /// Merges `other` into `self`, per-address. For slots present in both,
    /// `other`'s values win. Callers MUST pass the older/more-original backup
    /// as `other` so the truly-original value is preserved (matches the
    /// `or_insert` semantic in `backup_storage_slot`).
    pub fn extend(&mut self, other: CallFrameBackup) {
        // Per-slot merge: plain HashMap::extend would let `other`'s inner slot map
        // replace `self`'s, dropping any slots `self` had for the same address.
        for (address, other_storage) in other.original_account_storage_slots {
            self.original_account_storage_slots
                .entry(address)
                .or_default()
                .extend(other_storage);
        }
        self.original_accounts_info
            .extend(other.original_accounts_info);
        self.inserted_code_hashes.extend(other.inserted_code_hashes);
        // Don't extend bal_checkpoint - it's specific to each call frame
    }

    /// Absorb another backup, keeping the EARLIEST original value for each
    /// account/slot (first-seen-wins), as a frame's backup keeps its own older value over
    /// that of a child it committed.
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
        for (address, storage) in other.original_account_storage_slots.iter() {
            let slot = self
                .original_account_storage_slots
                .entry(*address)
                .or_default();
            for (key, value) in storage.iter() {
                slot.entry(*key).or_insert(*value);
            }
        }
    }
}

/// A position in the transaction's [`StateJournal`], where a call frame's (or the EIP-8037
/// prepare region's) state changes begin, and the BAL checkpoint (EIP-7928) that reverting
/// them restores.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StateCheckpoint {
    accounts_len: usize,
    storage_len: usize,
    code_hashes_len: usize,
    /// BAL checkpoint for EIP-7928 - used to restore state changes on revert
    /// while preserving touched_addresses.
    pub bal_checkpoint: Option<BlockAccessListCheckpoint>,
}

/// The fields of an account that a write may change, as they were before it.
#[derive(Debug, Clone)]
struct AccountUndo {
    address: Address,
    info: AccountInfo,
    status: AccountStatus,
    has_storage: bool,
    exists: bool,
}

/// A storage slot's value before a write.
#[derive(Debug, Clone, Copy)]
struct StorageUndo {
    address: Address,
    key: H256,
    previous: U256,
}

/// The transaction's undo log for the database cache: every account and storage write and
/// every code inserted into the by-hash code cache, in order, with the value each write
/// replaced.
///
/// A call frame records where its changes begin ([`StateCheckpoint`]), so pushing a frame is
/// O(1) and a frame that returns successfully leaves its entries in place for its parent. A
/// revert undoes the entries recorded since the checkpoint newest first, which leaves each
/// account and slot with the value its oldest entry recorded: the value it had before the
/// first write since the checkpoint. A frame's backup, for the consumers that need one as a
/// value ([`CallFrameBackup`]), is that oldest value per account and slot.
///
/// The entries since a frame's checkpoint are what a per-frame first-write backup merged into
/// its parent on success would hold, plus newer entries for keys already recorded, which
/// neither a revert nor a backup uses. Wherever such a backup would be dropped instead of
/// merged, the caller truncates the journal back to the frame's checkpoint.
#[derive(Debug, Default)]
pub struct StateJournal {
    accounts: Vec<AccountUndo>,
    storage: Vec<StorageUndo>,
    /// Code hashes inserted into the by-hash code cache (`GeneralizedDatabase::codes`) for
    /// codes deployed. Evicted on revert: a stale entry would make a later read of the same
    /// hash (from a pre-existing account) hit the cache instead of the store, hiding the read
    /// from execution-witness recording (EIP-8025).
    code_hashes: Vec<H256>,
    /// Lengths of `accounts` and `storage` when the newest checkpoint was opened. Every
    /// checkpoint still in use starts at or before them: each one is opened at the end of the
    /// journal and moves them there, and truncating only ever goes back to a checkpoint. So a
    /// write whose key is the newest entry's, with that entry at or past them, already has an
    /// older entry in the range of every checkpoint in use, and is not recorded again.
    accounts_floor: usize,
    storage_floor: usize,
}

impl StateJournal {
    /// Open a checkpoint at the end of the journal.
    pub fn checkpoint(
        &mut self,
        bal_checkpoint: Option<BlockAccessListCheckpoint>,
    ) -> StateCheckpoint {
        self.accounts_floor = self.accounts.len();
        self.storage_floor = self.storage.len();
        StateCheckpoint {
            accounts_len: self.accounts.len(),
            storage_len: self.storage.len(),
            code_hashes_len: self.code_hashes.len(),
            bal_checkpoint,
        }
    }

    /// Record the state of `account` before a write to it.
    pub fn record_account(&mut self, address: Address, account: &LevmAccount) {
        if self.accounts.len() > self.accounts_floor
            && self
                .accounts
                .last()
                .is_some_and(|newest| newest.address == address)
        {
            return;
        }
        self.accounts.push(AccountUndo {
            address,
            info: account.info.clone(),
            status: account.status.clone(),
            has_storage: account.has_storage,
            exists: account.exists,
        });
    }

    /// Record the value of a storage slot before a write to it.
    pub fn record_storage(&mut self, address: Address, key: H256, previous: U256) {
        if self.storage.len() > self.storage_floor
            && self
                .storage
                .last()
                .is_some_and(|newest| newest.address == address && newest.key == key)
        {
            return;
        }
        self.storage.push(StorageUndo {
            address,
            key,
            previous,
        });
    }

    /// Record a code inserted into the by-hash code cache.
    pub fn record_code_hash(&mut self, code_hash: H256) {
        self.code_hashes.push(code_hash);
    }

    /// Undo every change recorded since `checkpoint`, newest first, evict the codes inserted
    /// since then and restore the BAL recorder to the checkpoint's (keeping touched addresses,
    /// per EIP-7928). The entries stay in the journal.
    pub fn restore(
        &self,
        db: &mut GeneralizedDatabase,
        checkpoint: &StateCheckpoint,
    ) -> Result<(), InternalError> {
        let accounts = self
            .accounts
            .get(checkpoint.accounts_len..)
            .unwrap_or_default();
        for undo in accounts.iter().rev() {
            if let Some(account) = db.current_accounts_state.get_mut(&undo.address) {
                account.info = undo.info.clone();
                account.status = undo.status.clone();
                account.has_storage = undo.has_storage;
                account.exists = undo.exists;
            }
        }

        let storage = self
            .storage
            .get(checkpoint.storage_len..)
            .unwrap_or_default();
        for undo in storage.iter().rev() {
            // A slot is written through its account, so the account is in the cache.
            let account = db
                .current_accounts_state
                .get_mut(&undo.address)
                .ok_or(InternalError::AccountNotFound)?;
            account.storage.insert(undo.key, undo.previous);
        }

        let code_hashes = self
            .code_hashes
            .get(checkpoint.code_hashes_len..)
            .unwrap_or_default();
        for code_hash in code_hashes {
            db.codes.remove(code_hash);
        }

        if let Some(bal_checkpoint) = &checkpoint.bal_checkpoint
            && let Some(recorder) = db.bal_recorder.as_mut()
        {
            recorder.restore(bal_checkpoint.clone());
        }

        Ok(())
    }

    /// Drop the entries recorded since `checkpoint`, keeping the changes they describe.
    pub fn truncate(&mut self, checkpoint: &StateCheckpoint) {
        self.accounts.truncate(checkpoint.accounts_len);
        self.storage.truncate(checkpoint.storage_len);
        self.code_hashes.truncate(checkpoint.code_hashes_len);
    }

    /// The backup of the changes recorded since `checkpoint`: for each account and slot, the
    /// value before the first of them; every code they inserted into the cache; and the
    /// checkpoint's BAL checkpoint.
    pub fn backup_since(&self, checkpoint: &StateCheckpoint) -> CallFrameBackup {
        let mut backup = CallFrameBackup {
            bal_checkpoint: checkpoint.bal_checkpoint.clone(),
            ..Default::default()
        };
        let accounts = self
            .accounts
            .get(checkpoint.accounts_len..)
            .unwrap_or_default();
        for undo in accounts {
            backup
                .original_accounts_info
                .entry(undo.address)
                .or_insert_with(|| LevmAccount {
                    info: undo.info.clone(),
                    storage: Default::default(),
                    status: undo.status.clone(),
                    has_storage: undo.has_storage,
                    exists: undo.exists,
                });
        }
        let storage = self
            .storage
            .get(checkpoint.storage_len..)
            .unwrap_or_default();
        for undo in storage {
            backup
                .original_account_storage_slots
                .entry(undo.address)
                .or_default()
                .entry(undo.key)
                .or_insert(undo.previous);
        }
        backup.inserted_code_hashes.extend_from_slice(
            self.code_hashes
                .get(checkpoint.code_hashes_len..)
                .unwrap_or_default(),
        );
        backup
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
            state_checkpoint: StateCheckpoint::default(),
            output: Bytes::default(),
            pc: 0,
            sub_return_data: Bytes::default(),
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
    #[expect(clippy::arithmetic_side_effects, reason = "arithmethic checked")]
    pub fn increase_consumed_gas(&mut self, gas: u64) -> Result<(), ExceptionalHalt> {
        self.gas_remaining -= gas as i64;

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
        Ok(())
    }
}

impl<'a> VM<'a> {
    /// Adds current calframe to call_frames, sets current call frame to the passed callframe.
    #[inline(always)]
    pub fn add_callframe(&mut self, new_call_frame: CallFrame) {
        // A child's changes begin where the journal ends when it is created, so never before
        // its parent's: a frame left at the default checkpoint would revert the whole tx.
        debug_assert!(
            new_call_frame.state_checkpoint.accounts_len
                >= self.current_call_frame.state_checkpoint.accounts_len
                && new_call_frame.state_checkpoint.storage_len
                    >= self.current_call_frame.state_checkpoint.storage_len
                && new_call_frame.state_checkpoint.code_hashes_len
                    >= self.current_call_frame.state_checkpoint.code_hashes_len
        );
        // Reserve once on the first sub-call (p99 depth ~10, max 27): keeps the ~43% of txs that
        // never make a call alloc-free (`call_frames` starts as `Vec::new()`), while avoiding the
        // repeated reallocs a call-heavy tx would otherwise incur as depth grows.
        if self.call_frames.is_empty() {
            self.call_frames.reserve(8);
        }
        self.call_frames.push(new_call_frame);
        #[allow(unsafe_code, reason = "just pushed, so the vec is not empty")]
        unsafe {
            std::mem::swap(
                &mut self.current_call_frame,
                self.call_frames.last_mut().unwrap_unchecked(),
            );
        }
    }

    #[inline(always)]
    pub fn pop_call_frame(&mut self) -> Result<CallFrame, InternalError> {
        let mut new = self.call_frames.pop().ok_or(InternalError::CallFrame)?;

        std::mem::swap(&mut new, &mut self.current_call_frame);

        Ok(new)
    }

    pub fn is_initial_call_frame(&self) -> bool {
        self.call_frames.is_empty()
    }

    /// Restores the cache state to the state before the current frame's changes (its own and
    /// those of the children it committed), and the BAL recorder to the frame's checkpoint.
    /// The journal keeps the frame's entries, so they can be restored again or read as the
    /// frame's backup later.
    pub fn restore_cache_state(&mut self) -> Result<(), VMError> {
        self.state_journal
            .restore(self.db, &self.current_call_frame.state_checkpoint)?;
        Ok(())
    }

    /// Like [`Self::restore_cache_state`] but also drops the frame's entries from the journal
    /// and its BAL checkpoint. Only sound when nothing reads the frame's backup afterward: the
    /// inner-call revert in `handle_return` (the frame is popped right after), and the
    /// top-level / invalid-tx revert when no `BackupHook` is installed (normal L1 block
    /// execution, gated on `VM::preserve_top_level_backup`).
    ///
    /// When a `BackupHook` IS present (L2 / stateless) the top-level paths must keep the
    /// entries, because `BackupHook::finalize` reads the backup to build the tx-level undo
    /// snapshot.
    pub fn restore_cache_state_consuming(&mut self) -> Result<(), VMError> {
        self.restore_cache_state()?;
        self.state_journal
            .truncate(&self.current_call_frame.state_checkpoint);
        self.current_call_frame.state_checkpoint.bal_checkpoint = None;
        Ok(())
    }

    /// The current frame's backup: for each account and slot it (or a child it committed)
    /// changed, the value before the first change; the codes they inserted into the cache;
    /// and the frame's BAL checkpoint.
    pub fn call_frame_backup(&self) -> CallFrameBackup {
        self.state_journal
            .backup_since(&self.current_call_frame.state_checkpoint)
    }

    /// Forget the current frame's recorded changes, keeping them applied: its backup starts
    /// empty from here, without a BAL checkpoint.
    pub fn clear_call_frame_backup(&mut self) {
        self.state_journal
            .truncate(&self.current_call_frame.state_checkpoint);
        self.current_call_frame.state_checkpoint = self.state_journal.checkpoint(None);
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
            .entry(addr)
            .or_default()
            .insert(H256::zero(), U256::from(10));

        let mut second = CallFrameBackup::default();
        second
            .original_account_storage_slots
            .entry(addr)
            .or_default()
            .insert(H256::zero(), U256::from(20));

        acc.absorb(&first);
        acc.absorb(&second);

        // First-seen-wins: the earliest original (10) is preserved.
        let value = acc
            .original_account_storage_slots
            .get(&addr)
            .and_then(|slots| slots.get(&H256::zero()))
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
}

#[cfg(test)]
#[allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::indexing_slicing,
    reason = "test-only: small counters, fixed pools and a reference model"
)]
mod state_journal_tests {
    //! Differential test: the state journal against the per-frame first-write backups it
    //! replaced, kept below as the reference model, driven by the same random writes and
    //! frame operations on two databases.
    use super::{CallFrameBackup, StateCheckpoint, StateJournal};
    use crate::{
        account::LevmAccount,
        db::{Database, gen_db::GeneralizedDatabase},
        errors::DatabaseError,
        utils::restore_cache_state,
    };
    use ethrex_common::seeded_hash::{SeededHashMap, SeededHashSet};
    use ethrex_common::types::{
        AccountState, ChainConfig, Code, CodeMetadata,
        block_access_list::{BlockAccessListCheckpoint, BlockAccessListRecorder},
    };
    use ethrex_common::{Address, H256, U256};
    use std::sync::Arc;

    /// Every account starts empty, every slot at zero.
    struct EmptyStore;

    impl Database for EmptyStore {
        fn get_account_state(&self, _: Address) -> Result<AccountState, DatabaseError> {
            Ok(AccountState::default())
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
            Ok(Code::from_bytecode_unchecked(
                bytes::Bytes::new(),
                code_hash,
            ))
        }
        fn get_code_metadata(&self, _: H256) -> Result<CodeMetadata, DatabaseError> {
            Ok(CodeMetadata { length: 0 })
        }
    }

    fn database() -> GeneralizedDatabase {
        let mut db = GeneralizedDatabase::new(Arc::new(EmptyStore));
        db.bal_recorder = Some(BlockAccessListRecorder::new());
        db
    }

    fn bal_checkpoint(db: &GeneralizedDatabase) -> Option<BlockAccessListCheckpoint> {
        db.bal_recorder
            .as_ref()
            .map(|recorder| recorder.checkpoint())
    }

    // ---- Reference model: the per-frame backup operations the journal replaced ----

    fn backup_account_info(backup: &mut CallFrameBackup, address: Address, account: &LevmAccount) {
        backup
            .original_accounts_info
            .entry(address)
            .or_insert_with(|| LevmAccount {
                info: account.info.clone(),
                storage: Default::default(),
                status: account.status.clone(),
                has_storage: account.has_storage,
                exists: account.exists,
            });
    }

    fn backup_storage_slot(
        backup: &mut CallFrameBackup,
        address: Address,
        key: H256,
        current_value: U256,
    ) {
        backup
            .original_account_storage_slots
            .entry(address)
            .or_default()
            .entry(key)
            .or_insert(current_value);
    }

    fn clear(backup: &mut CallFrameBackup) {
        backup.original_accounts_info.clear();
        backup.original_account_storage_slots.clear();
        backup.bal_checkpoint = None;
        backup.inserted_code_hashes.clear();
    }

    fn merge_call_frame_backup_with_parent(
        parent: &mut CallFrameBackup,
        child_call_frame_backup: &CallFrameBackup,
    ) {
        let parent_backup_accounts = &mut parent.original_accounts_info;
        for (address, account) in child_call_frame_backup.original_accounts_info.iter() {
            if parent_backup_accounts.get(address).is_none() {
                parent_backup_accounts.insert(*address, account.clone());
            }
        }
        let parent_backup_storage = &mut parent.original_account_storage_slots;
        for (address, storage) in child_call_frame_backup
            .original_account_storage_slots
            .iter()
        {
            let parent_storage = parent_backup_storage.entry(*address).or_default();
            for (key, value) in storage {
                if parent_storage.get(key).is_none() {
                    parent_storage.insert(*key, *value);
                }
            }
        }
        parent
            .inserted_code_hashes
            .extend(child_call_frame_backup.inserted_code_hashes.iter().copied());
    }

    /// The prepare-region marker: the top frame's backed-up keys at region entry.
    struct RegionMarker {
        accounts: SeededHashSet<Address>,
        storage: SeededHashSet<Address>,
        code_hashes_len: usize,
        entry_state: SeededHashMap<Address, LevmAccount>,
        bal_checkpoint: Option<BlockAccessListCheckpoint>,
    }

    fn enter_prepare_region(db: &GeneralizedDatabase, backup: &CallFrameBackup) -> RegionMarker {
        let accounts: SeededHashSet<Address> =
            backup.original_accounts_info.keys().copied().collect();
        let storage: SeededHashSet<Address> = backup
            .original_account_storage_slots
            .keys()
            .copied()
            .collect();
        let entry_state = accounts
            .iter()
            .filter_map(|address| {
                db.current_accounts_state
                    .get(address)
                    .map(|account| (*address, account.clone()))
            })
            .collect();
        RegionMarker {
            accounts,
            storage,
            code_hashes_len: backup.inserted_code_hashes.len(),
            entry_state,
            bal_checkpoint: bal_checkpoint(db),
        }
    }

    fn fail_prepare_region(
        db: &mut GeneralizedDatabase,
        frame_backup: &mut CallFrameBackup,
        marker: RegionMarker,
    ) {
        let mut backup = std::mem::take(frame_backup);
        let region_accounts: Vec<Address> = backup
            .original_accounts_info
            .keys()
            .filter(|address| !marker.accounts.contains(*address))
            .copied()
            .collect();
        for address in region_accounts {
            if let Some(account) = backup.original_accounts_info.remove(&address)
                && let Some(current_account) = db.current_accounts_state.get_mut(&address)
            {
                current_account.info = account.info;
                current_account.status = account.status;
                current_account.has_storage = account.has_storage;
                current_account.exists = account.exists;
            }
        }
        let region_storage: Vec<Address> = backup
            .original_account_storage_slots
            .keys()
            .filter(|address| !marker.storage.contains(*address))
            .copied()
            .collect();
        for address in region_storage {
            if let Some(slots) = backup.original_account_storage_slots.remove(&address)
                && let Some(current_account) = db.current_accounts_state.get_mut(&address)
            {
                for (key, value) in slots {
                    current_account.storage.insert(key, value);
                }
            }
        }
        for code_hash in backup
            .inserted_code_hashes
            .split_off(marker.code_hashes_len)
        {
            db.codes.remove(&code_hash);
        }
        *frame_backup = backup;
        for (address, entry_account) in marker.entry_state {
            if let Some(current) = db.current_accounts_state.get_mut(&address) {
                current.info = entry_account.info;
                current.status = entry_account.status;
                current.has_storage = entry_account.has_storage;
                current.exists = entry_account.exists;
            }
        }
        if let Some(checkpoint) = marker.bal_checkpoint
            && let Some(recorder) = db.bal_recorder.as_mut()
        {
            recorder.restore(checkpoint);
        }
    }

    // ---- Writes, applied the way the VM applies them, to both models ----

    /// Records `address` in each model, then marks it modified (`VM::get_account_mut`).
    fn account_for_write<'db>(
        db: &'db mut GeneralizedDatabase,
        address: Address,
        record: &mut dyn FnMut(&LevmAccount),
    ) -> &'db mut LevmAccount {
        record(db.get_account(address).unwrap());
        db.get_account_mut(address).unwrap()
    }

    enum Write {
        Nonce(Address, u64),
        Storage(Address, H256, U256),
        Code(Address, H256),
    }

    fn apply_reference(db: &mut GeneralizedDatabase, backup: &mut CallFrameBackup, write: &Write) {
        match *write {
            Write::Nonce(address, nonce) => {
                account_for_write(db, address, &mut |account| {
                    backup_account_info(backup, address, account)
                })
                .info
                .nonce = nonce;
                db.bal_recorder
                    .as_mut()
                    .unwrap()
                    .record_nonce_change(address, nonce);
            }
            Write::Storage(address, key, value) => {
                // The account is in the cache before any of its slots is read.
                db.get_account(address).unwrap();
                let current = db.storage_value(address, key).unwrap();
                backup_storage_slot(backup, address, key, current);
                account_for_write(db, address, &mut |account| {
                    backup_account_info(backup, address, account)
                })
                .storage
                .insert(key, value);
            }
            Write::Code(address, code_hash) => {
                account_for_write(db, address, &mut |account| {
                    backup_account_info(backup, address, account)
                })
                .info
                .code_hash = code_hash;
                if let std::collections::hash_map::Entry::Vacant(entry) = db.codes.entry(code_hash)
                {
                    entry.insert(Code::from_bytecode_unchecked(
                        bytes::Bytes::new(),
                        code_hash,
                    ));
                    backup.inserted_code_hashes.push(code_hash);
                }
            }
        }
    }

    fn apply_journaled(db: &mut GeneralizedDatabase, journal: &mut StateJournal, write: &Write) {
        match *write {
            Write::Nonce(address, nonce) => {
                account_for_write(db, address, &mut |account| {
                    journal.record_account(address, account)
                })
                .info
                .nonce = nonce;
                db.bal_recorder
                    .as_mut()
                    .unwrap()
                    .record_nonce_change(address, nonce);
            }
            Write::Storage(address, key, value) => {
                // The account is in the cache before any of its slots is read.
                db.get_account(address).unwrap();
                let current = db.storage_value(address, key).unwrap();
                journal.record_storage(address, key, current);
                account_for_write(db, address, &mut |account| {
                    journal.record_account(address, account)
                })
                .storage
                .insert(key, value);
            }
            Write::Code(address, code_hash) => {
                account_for_write(db, address, &mut |account| {
                    journal.record_account(address, account)
                })
                .info
                .code_hash = code_hash;
                if let std::collections::hash_map::Entry::Vacant(entry) = db.codes.entry(code_hash)
                {
                    entry.insert(Code::from_bytecode_unchecked(
                        bytes::Bytes::new(),
                        code_hash,
                    ));
                    journal.record_code_hash(code_hash);
                }
            }
        }
    }

    // ---- Comparison ----

    fn assert_same_state(
        reference: &GeneralizedDatabase,
        journaled: &GeneralizedDatabase,
        addresses: &[Address],
        context: &str,
    ) {
        for address in addresses {
            assert_eq!(
                reference.current_accounts_state.get(address),
                journaled.current_accounts_state.get(address),
                "account {address:?}: {context}"
            );
        }
        let mut reference_codes: Vec<H256> = reference.codes.keys().copied().collect();
        let mut journaled_codes: Vec<H256> = journaled.codes.keys().copied().collect();
        reference_codes.sort();
        journaled_codes.sort();
        assert_eq!(reference_codes, journaled_codes, "code cache: {context}");
        assert_eq!(
            bal_checkpoint(reference),
            bal_checkpoint(journaled),
            "BAL recorder: {context}"
        );
    }

    fn assert_same_backup(reference: &CallFrameBackup, journaled: &CallFrameBackup, context: &str) {
        assert_eq!(
            reference.original_accounts_info, journaled.original_accounts_info,
            "accounts backup: {context}"
        );
        assert_eq!(
            reference.original_account_storage_slots, journaled.original_account_storage_slots,
            "storage backup: {context}"
        );
        let mut reference_codes = reference.inserted_code_hashes.clone();
        let mut journaled_codes = journaled.inserted_code_hashes.clone();
        reference_codes.sort();
        journaled_codes.sort();
        assert_eq!(reference_codes, journaled_codes, "code backup: {context}");
        assert_eq!(
            reference.bal_checkpoint, journaled.bal_checkpoint,
            "BAL checkpoint: {context}"
        );
    }

    struct Lcg(u64);

    impl Lcg {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 33) as usize) % n
        }
    }

    /// Drives random writes and frame operations — nested commits and reverts, restores
    /// that keep or drop the frame's entries, clears into a tx-level backup, frames dropped
    /// after absorbing them, the EIP-8037 prepare region and the L2 finalize phase — through
    /// the reference model and the journal, comparing the database, the BAL recorder, the
    /// code cache and the current frame's backup after every step, and a whole-transaction
    /// undo at the end.
    #[test]
    fn behaves_like_per_frame_backups() {
        let addresses: Vec<Address> = (1..=4).map(Address::repeat_byte).collect();
        let keys: Vec<H256> = (1..=3).map(H256::repeat_byte).collect();
        let code_hashes: Vec<H256> = (0xc1..=0xc3).map(H256::repeat_byte).collect();

        for seed in 0..400u64 {
            let mut rng = Lcg(seed);
            let mut reference_db = database();
            let mut journaled_db = database();
            let mut journal = StateJournal::default();
            // Frame stacks: index 0 is the top-level frame.
            let mut reference_frames = vec![CallFrameBackup::default()];
            let mut journaled_frames = vec![StateCheckpoint::default()];
            let mut reference_tx_level = CallFrameBackup::default();
            let mut journaled_tx_level = CallFrameBackup::default();
            // BackupHook's pre-execution backup.
            let mut reference_pre = CallFrameBackup::default();
            let mut journaled_pre = CallFrameBackup::default();
            let mut region: Option<(RegionMarker, StateCheckpoint)> = None;
            let mut l2_phase: Option<(CallFrameBackup, StateCheckpoint)> = None;

            for step in 0..300 {
                let context = format!("seed {seed} step {step}");
                let depth = reference_frames.len();
                let at_top = depth == 1;
                let address = addresses[rng.below(addresses.len())];
                let write = match rng.below(3) {
                    0 => Write::Nonce(address, rng.below(1000) as u64),
                    1 => Write::Storage(
                        address,
                        keys[rng.below(keys.len())],
                        U256::from(rng.below(4)),
                    ),
                    _ => Write::Code(address, code_hashes[rng.below(code_hashes.len())]),
                };
                match rng.below(16) {
                    // Writes. No storage write happens inside the prepare region.
                    0..=5 => {
                        if region.is_some() && matches!(write, Write::Storage(..)) {
                            continue;
                        }
                        apply_reference(
                            &mut reference_db,
                            reference_frames.last_mut().unwrap(),
                            &write,
                        );
                        apply_journaled(&mut journaled_db, &mut journal, &write);
                    }
                    // A child frame.
                    6 | 7 if region.is_none() && l2_phase.is_none() => {
                        reference_frames.push(CallFrameBackup {
                            bal_checkpoint: bal_checkpoint(&reference_db),
                            ..Default::default()
                        });
                        journaled_frames.push(journal.checkpoint(bal_checkpoint(&journaled_db)));
                    }
                    // A child returns successfully: merged into its parent.
                    8 if depth > 1 => {
                        let child = reference_frames.pop().unwrap();
                        merge_call_frame_backup_with_parent(
                            reference_frames.last_mut().unwrap(),
                            &child,
                        );
                        journaled_frames.pop();
                    }
                    // A child reverts, its backup moved out (`handle_return`).
                    9 if depth > 1 => {
                        let child = reference_frames.pop().unwrap();
                        restore_cache_state(&mut reference_db, child).unwrap();
                        let checkpoint = journaled_frames.pop().unwrap();
                        journal.restore(&mut journaled_db, &checkpoint).unwrap();
                        journal.truncate(&checkpoint);
                    }
                    // A frame transaction's inner frame ends: absorbed into the tx-level
                    // backup when it succeeded, reverted when it failed; dropped either way.
                    10 if depth > 1 => {
                        let child = reference_frames.pop().unwrap();
                        let checkpoint = journaled_frames.pop().unwrap();
                        if rng.below(2) == 0 {
                            reference_tx_level.absorb(&child);
                            journaled_tx_level.absorb(&journal.backup_since(&checkpoint));
                        } else {
                            restore_cache_state(&mut reference_db, child.clone()).unwrap();
                            journal.restore(&mut journaled_db, &checkpoint).unwrap();
                        }
                        journal.truncate(&checkpoint);
                    }
                    // The current frame's changes restored, its backup kept. (Inside the
                    // prepare region this only happens when the transaction is invalid.)
                    11 if region.is_none() => {
                        restore_cache_state(
                            &mut reference_db,
                            reference_frames.last().unwrap().clone(),
                        )
                        .unwrap();
                        journal
                            .restore(&mut journaled_db, journaled_frames.last().unwrap())
                            .unwrap();
                    }
                    // The top-level frame reverts with its backup moved out.
                    12 if at_top && region.is_none() => {
                        let top = std::mem::take(&mut reference_frames[0]);
                        restore_cache_state(&mut reference_db, top).unwrap();
                        let top = &mut journaled_frames[0];
                        journal.restore(&mut journaled_db, top).unwrap();
                        journal.truncate(top);
                        top.bal_checkpoint = None;
                    }
                    // The top-level backup is set aside (BackupHook's prepare), absorbed into
                    // the tx-level backup, then cleared.
                    13 if at_top && region.is_none() && l2_phase.is_none() => {
                        reference_pre = reference_frames[0].clone();
                        journaled_pre = journal.backup_since(&journaled_frames[0]);
                        reference_tx_level.absorb(&reference_frames[0]);
                        journaled_tx_level.absorb(&journal.backup_since(&journaled_frames[0]));
                        clear(&mut reference_frames[0]);
                        journal.truncate(&journaled_frames[0]);
                        journaled_frames[0] = journal.checkpoint(None);
                    }
                    // The EIP-8037 prepare region: entered, then failed or left.
                    14 if at_top && l2_phase.is_none() => match region.take() {
                        None => {
                            let marker = enter_prepare_region(&reference_db, &reference_frames[0]);
                            let checkpoint = journal.checkpoint(bal_checkpoint(&journaled_db));
                            region = Some((marker, checkpoint));
                        }
                        Some((marker, checkpoint)) => {
                            if rng.below(2) == 0 {
                                fail_prepare_region(
                                    &mut reference_db,
                                    &mut reference_frames[0],
                                    marker,
                                );
                                journal.restore(&mut journaled_db, &checkpoint).unwrap();
                                journal.truncate(&checkpoint);
                            }
                        }
                    },
                    // The L2 finalize phase: the execution backup set aside, then merged back
                    // on success or the phase's own changes restored on failure.
                    15 if at_top && region.is_none() => match l2_phase.take() {
                        None => {
                            let execution = std::mem::take(&mut reference_frames[0]);
                            let new_checkpoint = journal.checkpoint(None);
                            let execution_checkpoint =
                                std::mem::replace(&mut journaled_frames[0], new_checkpoint);
                            l2_phase = Some((execution, execution_checkpoint));
                        }
                        Some((execution, mut execution_checkpoint)) => {
                            if rng.below(2) == 0 {
                                reference_frames[0].extend(execution);
                                execution_checkpoint.bal_checkpoint = None;
                                journaled_frames[0] = execution_checkpoint;
                            } else {
                                restore_cache_state(&mut reference_db, reference_frames[0].clone())
                                    .unwrap();
                                journal
                                    .restore(&mut journaled_db, &journaled_frames[0])
                                    .unwrap();
                            }
                        }
                    },
                    _ => continue,
                }

                assert_same_state(&reference_db, &journaled_db, &addresses, &context);
                assert_same_backup(
                    reference_frames.last().unwrap(),
                    &journal.backup_since(journaled_frames.last().unwrap()),
                    &context,
                );
                assert_eq!(
                    reference_tx_level.original_accounts_info,
                    journaled_tx_level.original_accounts_info,
                    "tx-level accounts: {context}"
                );
                assert_eq!(
                    reference_tx_level.original_account_storage_slots,
                    journaled_tx_level.original_account_storage_slots,
                    "tx-level storage: {context}"
                );
            }

            // The whole transaction undone from BackupHook's snapshot: the top-level backup
            // extended with the pre-execution one.
            while reference_frames.len() > 1 {
                let child = reference_frames.pop().unwrap();
                merge_call_frame_backup_with_parent(reference_frames.last_mut().unwrap(), &child);
                journaled_frames.pop();
            }
            let mut reference_tx = reference_frames[0].clone();
            reference_tx.extend(reference_pre);
            let mut journaled_tx = journal.backup_since(&journaled_frames[0]);
            journaled_tx.extend(journaled_pre);
            assert_same_backup(&reference_tx, &journaled_tx, &format!("seed {seed} tx"));
            restore_cache_state(&mut reference_db, reference_tx).unwrap();
            restore_cache_state(&mut journaled_db, journaled_tx).unwrap();
            assert_same_state(
                &reference_db,
                &journaled_db,
                &addresses,
                &format!("seed {seed} tx undo"),
            );
        }
    }

    /// Repeated writes to one account and one slot inside a frame record one entry each.
    #[test]
    fn repeated_writes_in_a_frame_record_one_entry() {
        let mut db = database();
        let mut journal = StateJournal::default();
        let address = Address::repeat_byte(1);
        let key = H256::repeat_byte(1);
        let outer = journal.checkpoint(None);
        for value in 0..100u64 {
            apply_journaled(
                &mut db,
                &mut journal,
                &Write::Storage(address, key, value.into()),
            );
        }
        assert_eq!((journal.accounts.len(), journal.storage.len()), (1, 1));
        // A new checkpoint records the key again, so its revert has the value to restore.
        let inner = journal.checkpoint(None);
        apply_journaled(
            &mut db,
            &mut journal,
            &Write::Storage(address, key, U256::from(7)),
        );
        assert_eq!((journal.accounts.len(), journal.storage.len()), (2, 2));
        journal.restore(&mut db, &inner).unwrap();
        assert_eq!(db.storage_value(address, key).unwrap(), U256::from(99));
        journal.restore(&mut db, &outer).unwrap();
        assert_eq!(db.storage_value(address, key).unwrap(), U256::zero());
    }
}
