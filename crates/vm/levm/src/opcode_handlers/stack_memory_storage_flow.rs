//! # Control flow and memory operations
//!
//! Includes the following opcodes:
//!   - `POP`
//!   - `GAS`
//!   - `PC`
//!   - `MLOAD`
//!   - `MSTORE`
//!   - `MSTORE8`
//!   - `MCOPY`
//!   - `MSIZE`
//!   - `TLOAD`
//!   - `TSTORE`
//!   - `SLOAD`
//!   - `SSTORE`
//!   - `JUMPDEST`
//!   - `JUMP`
//!   - `JUMPI`

use crate::{
    account::{
        AccountStatus, LevmAccount, SLOT_FLAG_DIRTY, SLOT_FLAG_HAS_ORIGINAL,
        SLOT_FLAG_READ_RECORDED, SLOT_FLAG_WARM,
    },
    constants::WORD_SIZE_IN_BYTES_USIZE,
    db::gen_db::AccountSnapshot,
    errors::{ExceptionalHalt, InternalError, OpcodeResult, VMError},
    gas_cost::{self, SSTORE_DEFAULT_DYNAMIC, SSTORE_STIPEND, STORAGE_CLEAR_REFUND_AMSTERDAM},
    memory::calculate_memory_size,
    opcode_handlers::OpcodeHandler,
    opcodes::Opcode,
    utils::{size_offset_to_usize, u256_to_usize},
    vm::VM,
};
use ethrex_common::{
    Address, H256, U256,
    seeded_hash::{SeededHashMap, SeededHashSet},
    types::Fork,
    utils::u256_to_h256,
};
use std::slice;

/// Implementation for the `POP` opcode.
pub struct OpPopHandler;
impl OpcodeHandler for OpPopHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame.increase_consumed_gas(gas_cost::POP)?;

        vm.current_call_frame.stack.pop1()?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `GAS` opcode.
pub struct OpGasHandler;
impl OpcodeHandler for OpGasHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame.increase_consumed_gas(gas_cost::GAS)?;

        vm.current_call_frame
            .stack
            .push(vm.current_call_frame.gas_remaining.into())?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `PC` opcode.
pub struct OpPcHandler;
impl OpcodeHandler for OpPcHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame.increase_consumed_gas(gas_cost::PC)?;

        // Note: Since the PC has been preincremented, subtracting 1 from it to get the operation's
        //   offset will never cause an underflow condition.
        vm.current_call_frame
            .stack
            .push(vm.current_call_frame.pc.wrapping_sub(1).into())?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `MLOAD` opcode.
pub struct OpMLoadHandler;
impl OpcodeHandler for OpMLoadHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        // Stack-neutral: replace the top (the offset) with the loaded word in place.
        let offset = u256_to_usize(*vm.current_call_frame.stack.top_mut()?)?;
        let current_len = vm.current_call_frame.memory.len();
        let word = if offset
            .checked_add(WORD_SIZE_IN_BYTES_USIZE)
            .is_some_and(|end| end <= current_len)
        {
            vm.current_call_frame
                .increase_consumed_gas(gas_cost::MLOAD_STATIC)?;
            #[expect(unsafe_code, reason = "offset + 32 <= current_len checked above")]
            unsafe {
                vm.current_call_frame.memory.load_word_in_bounds(offset)
            }
        } else {
            let new_size = calculate_memory_size(offset, WORD_SIZE_IN_BYTES_USIZE)?;
            vm.current_call_frame
                .increase_consumed_gas(gas_cost::mload(new_size, current_len)?)?;
            vm.current_call_frame
                .memory
                .load_word_prerounded(offset, new_size)?
        };
        // MLOAD is stack-neutral: the top was validated by the `top_mut()?` read
        // above and the depth is unchanged, so skip the redundant bounds check.
        #[expect(unsafe_code, reason = "top validated above; MLOAD is stack-neutral")]
        unsafe {
            vm.current_call_frame.stack.set_top_unchecked(word);
        }

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `MSTORE` opcode.
pub struct OpMStoreHandler;
impl OpcodeHandler for OpMStoreHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [offset, value] = *vm.current_call_frame.stack.pop()?;

        // Handle debug text printing for solidity contracts that enable it.
        #[cfg(feature = "debug")]
        if vm.debug_mode.enabled && vm.debug_mode.handle_debug(offset, value)? {
            return Ok(OpcodeResult::Continue);
        }

        let offset = u256_to_usize(offset)?;
        let current_len = vm.current_call_frame.memory.len();
        if offset
            .checked_add(WORD_SIZE_IN_BYTES_USIZE)
            .is_some_and(|end| end <= current_len)
        {
            vm.current_call_frame
                .increase_consumed_gas(gas_cost::MSTORE_STATIC)?;
            #[expect(unsafe_code, reason = "offset + 32 <= current_len checked above")]
            unsafe {
                vm.current_call_frame
                    .memory
                    .store_word_in_bounds(offset, value);
            }
        } else {
            // Round the new memory size up to a word once, then reuse it for both the
            // gas charge and the store (store_word would otherwise re-round it).
            let new_size = calculate_memory_size(offset, WORD_SIZE_IN_BYTES_USIZE)?;
            vm.current_call_frame
                .increase_consumed_gas(gas_cost::mstore(new_size, current_len)?)?;
            vm.current_call_frame
                .memory
                .store_word_prerounded(offset, value, new_size)?;
        }

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `MSTORE8` opcode.
pub struct OpMStore8Handler;
impl OpcodeHandler for OpMStore8Handler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [offset, value] = *vm.current_call_frame.stack.pop()?;
        let offset = u256_to_usize(offset)?;
        let value = value.byte(0);

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::mstore8(
                calculate_memory_size(offset, size_of::<u8>())?,
                vm.current_call_frame.memory.len(),
            )?)?;

        vm.current_call_frame
            .memory
            .store_data(offset, slice::from_ref(&value))?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `MCOPY` opcode.
pub struct OpMCopyHandler;
impl OpcodeHandler for OpMCopyHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [dst_offset, src_offset, len] = *vm.current_call_frame.stack.pop()?;
        let (len, dst_offset) = size_offset_to_usize(len, dst_offset)?;
        let src_offset = u256_to_usize(src_offset).unwrap_or(usize::MAX);

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::mcopy(
                calculate_memory_size(src_offset.max(dst_offset), len)?,
                vm.current_call_frame.memory.len(),
                len,
            )?)?;

        vm.current_call_frame
            .memory
            .copy_within(src_offset, dst_offset, len)?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `MSIZE` opcode.
pub struct OpMSizeHandler;
impl OpcodeHandler for OpMSizeHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::MSIZE)?;

        vm.current_call_frame
            .stack
            .push(vm.current_call_frame.memory.len().into())?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `TLOAD` opcode.
pub struct OpTLoadHandler;
impl OpcodeHandler for OpTLoadHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::TLOAD)?;

        let key = vm.current_call_frame.stack.pop1()?;
        vm.current_call_frame
            .stack
            .push(vm.substate.get_transient(&vm.current_call_frame.to, &key))?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `TSTORE` opcode.
pub struct OpTStoreHandler;
impl OpcodeHandler for OpTStoreHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        if vm.current_call_frame.is_static {
            return Err(ExceptionalHalt::OpcodeNotAllowedInStaticContext.into());
        }

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::TSTORE)?;

        let [key, value] = *vm.current_call_frame.stack.pop()?;
        vm.substate
            .set_transient(&vm.current_call_frame.to, &key, value);

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `VOUCH` opcode (EIP-8565).
///
/// Pops `key`, then `value`, charges `VOUCH_GAS`, halts in a static context and sets
/// the vouch storage of the executing account, the one `TSTORE` writes to, at `key`
/// to `value`. A `value` of zero clears the vouch. It accesses no state: nothing is
/// warmed or refunded and nothing enters the block access list.
pub struct OpVouchHandler;
impl OpcodeHandler for OpVouchHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [key, value] = *vm.current_call_frame.stack.pop()?;
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::VOUCH)?;
        if vm.current_call_frame.is_static {
            return Err(ExceptionalHalt::OpcodeNotAllowedInStaticContext.into());
        }
        vm.substate.set_vouch(vm.current_call_frame.to, key, value);

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `SLOAD` opcode.
pub struct OpSLoadHandler;
impl OpcodeHandler for OpSLoadHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let storage_slot_key = *vm.current_call_frame.stack.top_mut()?;
        let address = vm.current_call_frame.to;
        let key = u256_to_h256(storage_slot_key);
        let tx_epoch = vm.tx_epoch;
        let fork = vm.env.config.fork;

        // Single-lookup fast path for BOTH resident and cold-in-block storage slots: avoids
        // repeating `current_accounts_state` HashMap probes across the miss -> fetch -> insert
        // path while preserving exact gas, BAL, validation_observer, and journal ordering.
        if let Some(account) = vm.db.current_accounts_state.get_mut(&address) {
            if let Some(entry) = account.storage.entries.get_mut(&key) {
                let was_warm_entry = entry.is_warm(tx_epoch);
                let pre_warmed = !was_warm_entry
                    && vm.substate.has_access_list_slots
                    && vm.substate.is_slot_accessed(&address, &key);
                let was_cold = !was_warm_entry && !pre_warmed;

                vm.current_call_frame
                    .increase_consumed_gas(gas_cost::sload(was_cold, fork)?)?;

                entry.sync_epoch(tx_epoch);
                entry.flags |= SLOT_FLAG_WARM;
                if was_cold && !vm.substate.checkpoints.is_empty() {
                    vm.substate
                        .journal
                        .push(crate::vm::SubstateJournalEntry::AccessedSlot(address, key));
                }
                let value = entry.current;
                if (entry.flags & SLOT_FLAG_READ_RECORDED) == 0
                    && !vm.db.reads_paused
                    && let Some(reads) = vm.db.tx_reads.as_mut()
                {
                    reads.slots.entry((address, key)).or_insert(value);
                    entry.flags |= SLOT_FLAG_READ_RECORDED;
                }

                // Record to BAL AFTER gas check passes per EIP-7928
                if let Some(recorder) = vm.db.bal_recorder.as_mut() {
                    recorder.record_storage_read(address, storage_slot_key);
                }

                // EIP-8141 mempool validation-trace: SLOAD restricted to the sender's storage.
                if vm.validation_observer.active {
                    vm.validation_check_sload(address, key);
                }

                *vm.current_call_frame.stack.top_mut()? = value;
                return Ok(OpcodeResult::Continue);
            }

            return Self::eval_cold_resident(
                account,
                &mut vm.current_call_frame,
                &mut vm.substate,
                &mut vm.validation_observer,
                &vm.db.store,
                &mut vm.db.parent_storage_meta,
                &mut vm.db.parent_storage_meta_store,
                &vm.db.initial_accounts_state,
                &vm.db.shared_base,
                #[cfg(feature = "rayon")]
                &vm.db.lazy_bal,
                &mut vm.db.storage_map_pool,
                &mut vm.db.tx_reads,
                vm.db.reads_paused,
                &mut vm.db.bal_recorder,
                address,
                storage_slot_key,
                key,
                tx_epoch,
                fork,
            );
        }

        // Cold-in-block DB miss: check access list for pre-warming, charge gas BEFORE
        // hitting the backing store or recording BAL/tx_reads, then populate a warm `SlotEntry`.
        let pre_warmed =
            vm.substate.has_access_list_slots && vm.substate.is_slot_accessed(&address, &key);
        let was_cold = !pre_warmed;

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::sload(was_cold, fork)?)?;

        // Record to BAL AFTER gas check passes per EIP-7928
        vm.record_storage_slot_to_bal(address, storage_slot_key);

        // EIP-8141 mempool validation-trace: SLOAD restricted to the sender's storage.
        if vm.validation_observer.active {
            vm.validation_check_sload(address, key);
        }

        let site = Some((
            vm.current_call_frame.bytecode.hash,
            vm.current_call_frame.pc.saturating_sub(1),
        ));
        let value = vm
            .db
            .fetch_and_insert_warm_slot(address, key, tx_epoch, None, site)?;
        if was_cold && !vm.substate.checkpoints.is_empty() {
            vm.substate
                .journal
                .push(crate::vm::SubstateJournalEntry::AccessedSlot(address, key));
        }
        *vm.current_call_frame.stack.top_mut()? = value;

        Ok(OpcodeResult::Continue)
    }
}

impl OpSLoadHandler {
    /// Out-of-line cold-in-block `SLOAD` path for an already-resident account, keeping the
    /// `#[inline(always)]` warm path tiny while still avoiding any repeat `current_accounts_state`
    /// lookup.
    #[cold]
    #[inline(never)]
    #[expect(
        clippy::too_many_arguments,
        reason = "disjoint field borrow helper keeping OpSLoadHandler::eval warm path tiny"
    )]
    fn eval_cold_resident(
        account: &mut LevmAccount,
        call_frame: &mut crate::call_frame::CallFrame,
        substate: &mut crate::vm::Substate,
        validation_observer: &mut crate::validation_observer::ValidationObserver,
        store: &std::sync::Arc<dyn crate::db::Database>,
        parent_storage_meta: &mut SeededHashMap<Address, crate::db::StorageRootHint>,
        parent_storage_meta_store: &mut Option<std::sync::Weak<dyn crate::db::Database>>,
        initial_accounts_state: &crate::db::gen_db::CacheDB,
        shared_base: &Option<std::sync::Arc<crate::db::gen_db::CacheDB>>,
        #[cfg(feature = "rayon")] lazy_bal: &Option<crate::db::gen_db::LazyBalCursor>,
        storage_map_pool: &mut crate::db::gen_db::StorageMapPool,
        tx_reads: &mut Option<crate::db::gen_db::TxReads>,
        reads_paused: bool,
        bal_recorder: &mut Option<ethrex_common::types::block_access_list::BlockAccessListRecorder>,
        address: Address,
        storage_slot_key: U256,
        key: H256,
        tx_epoch: u32,
        fork: Fork,
    ) -> Result<OpcodeResult, VMError> {
        let pre_warmed =
            substate.has_access_list_slots && substate.is_slot_accessed(&address, &key);
        let was_cold = !pre_warmed;

        call_frame.increase_consumed_gas(gas_cost::sload(was_cold, fork)?)?;

        // Record to BAL AFTER gas check passes per EIP-7928
        if let Some(recorder) = bal_recorder.as_mut() {
            recorder.record_storage_read(address, storage_slot_key);
        }

        // EIP-8141 mempool validation-trace: SLOAD restricted to the sender's storage.
        if validation_observer.active {
            validation_observer.check_sload(address, key);
        }

        let site = Some((call_frame.bytecode.hash, call_frame.pc.saturating_sub(1)));
        let (value, _) =
            crate::db::gen_db::GeneralizedDatabase::fetch_and_insert_cold_slot_into_entries(
                &account.status,
                &mut account.storage.entries,
                address,
                key,
                tx_epoch,
                None,
                site,
                store,
                parent_storage_meta,
                parent_storage_meta_store,
                initial_accounts_state,
                shared_base,
                #[cfg(feature = "rayon")]
                lazy_bal,
                storage_map_pool,
                tx_reads,
                reads_paused,
            )?;
        if was_cold && !substate.checkpoints.is_empty() {
            substate
                .journal
                .push(crate::vm::SubstateJournalEntry::AccessedSlot(address, key));
        }
        *call_frame.stack.top_mut()? = value;
        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `SSTORE` opcode.
pub struct OpSStoreHandler;
impl OpcodeHandler for OpSStoreHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        if vm.current_call_frame.is_static {
            return Err(ExceptionalHalt::OpcodeNotAllowedInStaticContext.into());
        }

        let fork = vm.env.config.fork;

        // EIP-2200. Pre-Amsterdam, COLD_STORAGE_ACCESS (2100) never exceeds the
        // 2300 stipend, so gating on the flat stipend alone is sufficient.
        if fork < Fork::Amsterdam && vm.current_call_frame.gas_remaining <= SSTORE_STIPEND {
            return Err(ExceptionalHalt::OutOfGas.into());
        }

        let [storage_slot_key, value] = *vm.current_call_frame.stack.pop()?;
        let to = vm.current_call_frame.to;
        let key = u256_to_h256(storage_slot_key);
        let tx_epoch = vm.tx_epoch;

        if fork >= Fork::Amsterdam {
            // EIP-8038 prices the cold storage access independently of the 2300
            // stipend, so the flat pre-Amsterdam gate above no longer suffices
            // as the EIP-2200 sentry. Peek warmth WITHOUT
            // marking the slot accessed, gate on
            // `max(access_cost, SSTORE_STIPEND + 1)` per EELS `check_gas`
            // (amsterdam/vm/instructions/storage.py::sstore), and only mark the
            // slot accessed / record the BAL read once this gate passes.
            let is_cold = !vm.is_storage_slot_accessed(&to, &key);
            let access_cost = if is_cold {
                gas_cost::cold_storage_access_cost(fork)
            } else {
                SSTORE_DEFAULT_DYNAMIC
            };
            let sstore_stipend_floor = u64::try_from(SSTORE_STIPEND)
                .map_err(|_| InternalError::TypeConversion)?
                .checked_add(1)
                .ok_or(InternalError::Overflow)?;
            vm.current_call_frame
                .check_gas(access_cost.max(sstore_stipend_floor))?;
        }

        // Single-lookup fast path for resident storage slots, with an out-of-line cold-slot
        // helper for resident accounts so warm SSTORE stays tiny (`get_mut` only, zero
        // `ensure_storage_map` / `HashMap::entry` overhead) while cold SSTORE still avoids
        // repeat `current_accounts_state` lookups.
        if !vm.validation_observer.active
            && let Some(account) = vm.db.current_accounts_state.get_mut(&to)
        {
            let LevmAccount {
                info,
                storage,
                has_storage,
                status,
                exists,
            } = account;
            if let Some(entry) = storage.entries.get_mut(&key) {
                let current_value = entry.current;
                let was_warm_entry = entry.is_warm(tx_epoch);
                let pre_warmed = !was_warm_entry
                    && vm.substate.has_access_list_slots
                    && vm.substate.is_slot_accessed(&to, &key);
                let storage_slot_was_cold = !was_warm_entry && !pre_warmed;

                entry.sync_epoch(tx_epoch);
                if (entry.flags & SLOT_FLAG_WARM) == 0 {
                    entry.flags |= SLOT_FLAG_WARM;
                    if storage_slot_was_cold && !vm.substate.checkpoints.is_empty() {
                        vm.substate
                            .journal
                            .push(crate::vm::SubstateJournalEntry::AccessedSlot(to, key));
                    }
                }
                let original_value = if (entry.flags & SLOT_FLAG_HAS_ORIGINAL) != 0 {
                    vm.substate
                        .tx_originals
                        .get(
                            usize::try_from(entry.original_idx)
                                .map_err(|_| InternalError::Slicing)?,
                        )
                        .copied()
                        .ok_or(InternalError::Slicing)?
                } else {
                    entry.original_idx = vm.substate.record_tx_original(current_value)?;
                    entry.flags |= SLOT_FLAG_HAS_ORIGINAL;
                    if !vm.substate.checkpoints.is_empty() {
                        vm.substate
                            .journal
                            .push(crate::vm::SubstateJournalEntry::SlotOriginal(to, key));
                    }
                    current_value
                };
                if (entry.flags & SLOT_FLAG_READ_RECORDED) == 0
                    && !vm.db.reads_paused
                    && let Some(reads) = vm.db.tx_reads.as_mut()
                {
                    reads.slots.entry((to, key)).or_insert(current_value);
                    entry.flags |= SLOT_FLAG_READ_RECORDED;
                }

                if let Some(recorder) = vm.db.bal_recorder.as_mut() {
                    recorder.record_storage_read(to, storage_slot_key);
                }

                let needs_state_gas = fork >= Fork::Amsterdam
                    && value != current_value
                    && current_value == original_value
                    && original_value.is_zero()
                    && !value.is_zero();

                vm.current_call_frame
                    .increase_consumed_gas(gas_cost::sstore(
                        original_value,
                        current_value,
                        value,
                        storage_slot_was_cold,
                        fork,
                    )?)?;

                let is_zero_to_n_to_zero_amsterdam = fork >= Fork::Amsterdam
                    && value != current_value
                    && current_value != original_value
                    && value == original_value
                    && original_value.is_zero();

                if !needs_state_gas && !is_zero_to_n_to_zero_amsterdam {
                    if value != current_value {
                        let (remove_slot_cost, restore_empty_slot_cost, restore_slot_cost): (
                            i64,
                            i64,
                            i64,
                        ) = if fork >= Fork::Amsterdam {
                            (STORAGE_CLEAR_REFUND_AMSTERDAM, 10000, 10000)
                        } else {
                            (4800, 19900, 2800)
                        };

                        let mut delta = 0i64;
                        #[expect(
                            clippy::arithmetic_side_effects,
                            reason = "delta additions are bounded by known constants"
                        )]
                        if current_value == original_value {
                            if !original_value.is_zero() && value.is_zero() {
                                delta += remove_slot_cost;
                            }
                        } else {
                            if !original_value.is_zero() {
                                if current_value.is_zero() {
                                    delta -= remove_slot_cost;
                                } else if value.is_zero() {
                                    delta += remove_slot_cost;
                                }
                            }

                            if value == original_value {
                                if original_value.is_zero() {
                                    delta += restore_empty_slot_cost;
                                } else {
                                    delta += restore_slot_cost;
                                }
                            }
                        }

                        match vm.substate.refunded_gas.checked_add_signed(delta) {
                            Some(refunded_gas) => vm.substate.refunded_gas = refunded_gas,
                            None if delta < 0 => return Err(InternalError::Underflow.into()),
                            None => return Err(InternalError::Overflow.into()),
                        }

                        vm.state_journal.record_slot_with_entry(
                            to,
                            key,
                            current_value,
                            &mut entry.journal_epoch,
                        );
                        if let Some(recorder) = vm.db.bal_recorder.as_mut() {
                            recorder.capture_pre_storage(to, storage_slot_key, current_value);
                            recorder.record_storage_write(to, storage_slot_key, value);
                        }
                        if let Some(touched) = vm.db.tx_touched.as_mut() {
                            if touched.slots.last() != Some(&(to, key)) {
                                touched.slots.push((to, key));
                            }
                            if touched.accounts.last() != Some(&to) {
                                touched.accounts.push(to);
                            }
                        }
                        if let Some(tracker) = &mut vm.db.accessed_accounts {
                            tracker.insert(to);
                        }
                        if !vm.db.reads_paused
                            && let Some(reads) = vm.db.tx_reads.as_mut()
                        {
                            reads.accounts.entry(to).or_insert_with(|| AccountSnapshot {
                                info: info.clone(),
                                status: status.clone(),
                                has_storage: *has_storage,
                                exists: *exists,
                            });
                        }
                        if *status == AccountStatus::Unmodified {
                            vm.db.dirty_accounts.push(to);
                        }
                        vm.state_journal.record_account_parts(
                            to,
                            info,
                            status,
                            *has_storage,
                            *exists,
                        );
                        if *status == AccountStatus::Unmodified {
                            *status = AccountStatus::Modified;
                        } else if *status == AccountStatus::Destroyed {
                            *status = AccountStatus::DestroyedModified;
                        }
                        *exists = true;
                        if (entry.flags & SLOT_FLAG_DIRTY) == 0 {
                            entry.flags |= SLOT_FLAG_DIRTY;
                            storage.dirty_slots.push((key, current_value));
                            vm.db.pending_dirty_slots = vm.db.pending_dirty_slots.saturating_add(1);
                        }
                        entry.current = value;
                    }
                    return Ok(OpcodeResult::Continue);
                }

                // Amsterdam state-gas creation or 0->N->0 refund: release the account borrow and
                // run the state-gas / refund / storage update steps (gas & BAL read already done).
                if needs_state_gas {
                    vm.increase_state_gas(vm.state_gas_storage_set)?;
                    // EIP-8141: record which frame paid, so a later frame clearing this
                    // slot refills the payer rather than itself.
                    if let Some(ctx) = vm.frame_tx_context.as_mut() {
                        let owner = ctx.current_frame_index;
                        ctx.record_charge_owner((to, key), owner);
                    }
                }
                if value != current_value {
                    let (remove_slot_cost, restore_empty_slot_cost, restore_slot_cost): (
                        i64,
                        i64,
                        i64,
                    ) = (STORAGE_CLEAR_REFUND_AMSTERDAM, 10000, 10000);
                    let mut delta = 0i64;
                    #[expect(
                        clippy::arithmetic_side_effects,
                        reason = "delta additions are bounded by known constants"
                    )]
                    if current_value == original_value {
                        if !original_value.is_zero() && value.is_zero() {
                            delta += remove_slot_cost;
                        }
                    } else {
                        if !original_value.is_zero() {
                            if current_value.is_zero() {
                                delta -= remove_slot_cost;
                            } else if value.is_zero() {
                                delta += remove_slot_cost;
                            }
                        }
                        if value == original_value {
                            if original_value.is_zero() {
                                delta += restore_empty_slot_cost;
                            } else {
                                delta += restore_slot_cost;
                            }
                        }
                    }
                    match vm.substate.refunded_gas.checked_add_signed(delta) {
                        Some(refunded_gas) => vm.substate.refunded_gas = refunded_gas,
                        None if delta < 0 => return Err(InternalError::Underflow.into()),
                        None => return Err(InternalError::Overflow.into()),
                    }
                }
                if is_zero_to_n_to_zero_amsterdam {
                    // Inside a frame transaction the refill belongs to whichever frame
                    // paid the creation charge (EIP-8141 `gas_used.state`).
                    let owner = vm
                        .frame_tx_context
                        .as_mut()
                        .and_then(|ctx| ctx.take_charge_owner((to, key)));
                    match owner {
                        Some(owner) => {
                            vm.credit_frame_state_gas_refill(owner, vm.state_gas_storage_set)?
                        }
                        None => vm.credit_state_gas_refund(vm.state_gas_storage_set)?,
                    }
                }
                if value != current_value {
                    vm.update_account_storage(to, key, storage_slot_key, value, current_value)?;
                }
                return Ok(OpcodeResult::Continue);
            }

            if let Some(current_value) = Self::eval_cold_resident(
                account,
                &mut vm.current_call_frame,
                &mut vm.substate,
                &mut vm.state_journal,
                &vm.db.store,
                &mut vm.db.parent_storage_meta,
                &mut vm.db.parent_storage_meta_store,
                &vm.db.initial_accounts_state,
                &vm.db.shared_base,
                #[cfg(feature = "rayon")]
                &vm.db.lazy_bal,
                &mut vm.db.storage_map_pool,
                &mut vm.db.tx_reads,
                vm.db.reads_paused,
                &mut vm.db.bal_recorder,
                &mut vm.db.tx_touched,
                &mut vm.db.accessed_accounts,
                &mut vm.db.dirty_accounts,
                &mut vm.db.pending_dirty_slots,
                to,
                storage_slot_key,
                key,
                value,
                tx_epoch,
                fork,
            )? {
                // Amsterdam state-gas creation (0 -> nonzero): regular gas and BAL read already
                // done; charge state gas and apply the storage update with the account borrow free.
                vm.increase_state_gas(vm.state_gas_storage_set)?;
                // EIP-8141: record which frame paid, so a later frame clearing this
                // slot refills the payer rather than itself.
                if let Some(ctx) = vm.frame_tx_context.as_mut() {
                    let owner = ctx.current_frame_index;
                    ctx.record_charge_owner((to, key), owner);
                }
                vm.update_account_storage(to, key, storage_slot_key, value, current_value)?;
            }
            return Ok(OpcodeResult::Continue);
        }

        let (current_value, original_value, storage_slot_was_cold) =
            vm.access_storage_slot_for_sstore(to, key)?;

        // Record storage read to BAL AFTER the stipend/access-cost gate passes,
        // BEFORE the main gas check. Per EIP-7928: if SSTORE passes that gate
        // but fails the main gas charge, the slot MUST appear as a read
        // because the implicit SLOAD has already happened.
        vm.record_storage_slot_to_bal(to, storage_slot_key);

        // EIP-8141 mempool validation-trace: SSTORE allowed only inside the
        // deploy frame and only against the sender's own storage.
        if vm.validation_observer.active {
            vm.validation_check_sstore(to, key);
        }

        // EIP-8037 (Amsterdam+): check if state gas is needed for new storage slot (0 -> nonzero),
        // but charge it AFTER regular gas per EELS ordering (ethereum/EIPs#11421).
        // Regular gas OOG must not consume state gas that would inflate the parent's reservoir.
        let needs_state_gas = fork >= Fork::Amsterdam
            && value != current_value
            && current_value == original_value
            && original_value.is_zero()
            && !value.is_zero();

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::sstore(
                original_value,
                current_value,
                value,
                storage_slot_was_cold,
                fork,
            )?)?;

        if needs_state_gas {
            vm.increase_state_gas(vm.state_gas_storage_set)?;
            // EIP-8141: record which frame paid, so a later frame clearing this
            // slot refills the payer rather than itself.
            if let Some(ctx) = vm.frame_tx_context.as_mut() {
                let owner = ctx.current_frame_index;
                ctx.record_charge_owner((to, key), owner);
            }
        }
        // EIP-8037 (Amsterdam+) 0→N→0: the slot was created in this tx (original == 0),
        // dirtied to N (current_value != 0), and now being reset to 0 (value == original == 0).
        // The creation state gas is refunded via clamp-and-spill, not the regular refund counter.
        let is_zero_to_n_to_zero_amsterdam = fork >= Fork::Amsterdam
            && value != current_value
            && current_value != original_value
            && value == original_value
            && original_value.is_zero();

        if value != current_value {
            // Net refund deltas accumulated across a tx's SSTOREs, matching EELS
            // (execution-specs amsterdam/vm/instructions/storage.py::sstore): +clear-refund on a
            // first-time clear, -clear-refund when that clear is reversed, and +STORAGE_WRITE when
            // a slot is restored to its original value (access is charged separately). EIP-8037
            // state gas is handled via the reservoir, not these regular deltas.
            let (remove_slot_cost, restore_empty_slot_cost, restore_slot_cost): (i64, i64, i64) =
                if fork >= Fork::Amsterdam {
                    // Amsterdam: both restore deltas are the full STORAGE_WRITE.
                    (STORAGE_CLEAR_REFUND_AMSTERDAM, 10000, 10000)
                } else {
                    // EIP-2929
                    (4800, 19900, 2800)
                };

            // The operations on `delta` cannot overflow.
            let mut delta = 0i64;
            #[expect(
                clippy::arithmetic_side_effects,
                reason = "delta additions are bounded by known constants"
            )]
            if current_value == original_value {
                if !original_value.is_zero() && value.is_zero() {
                    delta += remove_slot_cost;
                }
            } else {
                if !original_value.is_zero() {
                    if current_value.is_zero() {
                        delta -= remove_slot_cost;
                    } else if value.is_zero() {
                        delta += remove_slot_cost;
                    }
                }

                if value == original_value {
                    if original_value.is_zero() {
                        delta += restore_empty_slot_cost;
                    } else {
                        delta += restore_slot_cost;
                    }
                }
            }

            // Update refunded gas after checking for overflow or underflow.
            match vm.substate.refunded_gas.checked_add_signed(delta) {
                Some(refunded_gas) => vm.substate.refunded_gas = refunded_gas,
                None if delta < 0 => return Err(InternalError::Underflow.into()),
                None => return Err(InternalError::Overflow.into()),
            }
        }

        // EIP-8037: credit the state gas refund via clamp-and-spill (after regular gas processing).
        if is_zero_to_n_to_zero_amsterdam {
            // Inside a frame transaction the refill belongs to whichever frame paid
            // the creation charge, which may be an earlier one whose receipt is
            // already recorded (EIP-8141 `gas_used.state`).
            let owner = vm
                .frame_tx_context
                .as_mut()
                .and_then(|ctx| ctx.take_charge_owner((to, key)));
            match owner {
                Some(owner) => vm.credit_frame_state_gas_refill(owner, vm.state_gas_storage_set)?,
                None => vm.credit_state_gas_refund(vm.state_gas_storage_set)?,
            }
        }

        if value != current_value {
            vm.update_account_storage(to, key, storage_slot_key, value, current_value)?;
        }

        Ok(OpcodeResult::Continue)
    }
}

impl OpSStoreHandler {
    /// Out-of-line cold-in-block `SSTORE` path for an already-resident account, keeping the
    /// `#[inline(always)]` warm path tiny while still avoiding any repeat `current_accounts_state`
    /// lookup. Returns `Ok(Some(current_value))` only when Amsterdam state-gas creation
    /// (`0 -> nonzero`) requires `vm.increase_state_gas` + `vm.update_account_storage` after
    /// releasing the account borrow.
    #[cold]
    #[inline(never)]
    #[expect(
        clippy::too_many_arguments,
        reason = "disjoint field borrow helper keeping OpSStoreHandler::eval warm path tiny"
    )]
    fn eval_cold_resident(
        account: &mut LevmAccount,
        call_frame: &mut crate::call_frame::CallFrame,
        substate: &mut crate::vm::Substate,
        state_journal: &mut crate::call_frame::StateJournal,
        store: &std::sync::Arc<dyn crate::db::Database>,
        parent_storage_meta: &mut SeededHashMap<Address, crate::db::StorageRootHint>,
        parent_storage_meta_store: &mut Option<std::sync::Weak<dyn crate::db::Database>>,
        initial_accounts_state: &crate::db::gen_db::CacheDB,
        shared_base: &Option<std::sync::Arc<crate::db::gen_db::CacheDB>>,
        #[cfg(feature = "rayon")] lazy_bal: &Option<crate::db::gen_db::LazyBalCursor>,
        storage_map_pool: &mut crate::db::gen_db::StorageMapPool,
        tx_reads: &mut Option<crate::db::gen_db::TxReads>,
        reads_paused: bool,
        bal_recorder: &mut Option<ethrex_common::types::block_access_list::BlockAccessListRecorder>,
        tx_touched: &mut Option<crate::db::gen_db::TxTouched>,
        accessed_accounts: &mut Option<SeededHashSet<Address>>,
        dirty_accounts: &mut Vec<Address>,
        pending_dirty_slots: &mut usize,
        to: Address,
        storage_slot_key: U256,
        key: H256,
        value: U256,
        tx_epoch: u32,
        fork: Fork,
    ) -> Result<Option<U256>, VMError> {
        let LevmAccount {
            info,
            storage,
            has_storage,
            status,
            exists,
        } = account;
        let pre_warmed = substate.has_access_list_slots && substate.is_slot_accessed(&to, &key);
        let storage_slot_was_cold = !pre_warmed;

        let (current_value, entry) =
            crate::db::gen_db::GeneralizedDatabase::fetch_and_insert_cold_slot_into_entries(
                status,
                &mut storage.entries,
                to,
                key,
                tx_epoch,
                Some(&mut substate.tx_originals),
                None,
                store,
                parent_storage_meta,
                parent_storage_meta_store,
                initial_accounts_state,
                shared_base,
                #[cfg(feature = "rayon")]
                lazy_bal,
                storage_map_pool,
                tx_reads,
                reads_paused,
            )?;
        if !substate.checkpoints.is_empty() {
            if storage_slot_was_cold {
                substate
                    .journal
                    .push(crate::vm::SubstateJournalEntry::AccessedSlot(to, key));
            }
            substate
                .journal
                .push(crate::vm::SubstateJournalEntry::SlotOriginal(to, key));
        }

        if let Some(recorder) = bal_recorder.as_mut() {
            recorder.record_storage_read(to, storage_slot_key);
        }

        let needs_state_gas =
            fork >= Fork::Amsterdam && current_value.is_zero() && !value.is_zero();

        call_frame.increase_consumed_gas(gas_cost::sstore(
            current_value,
            current_value,
            value,
            storage_slot_was_cold,
            fork,
        )?)?;

        if needs_state_gas {
            return Ok(Some(current_value));
        }

        if value != current_value {
            if !current_value.is_zero() && value.is_zero() {
                let remove_slot_cost: i64 = if fork >= Fork::Amsterdam {
                    STORAGE_CLEAR_REFUND_AMSTERDAM
                } else {
                    4800
                };
                substate.refunded_gas = substate
                    .refunded_gas
                    .checked_add_signed(remove_slot_cost)
                    .ok_or(InternalError::Overflow)?;
            }

            state_journal.record_slot_with_entry(to, key, current_value, &mut entry.journal_epoch);
            if let Some(recorder) = bal_recorder.as_mut() {
                recorder.capture_pre_storage(to, storage_slot_key, current_value);
                recorder.record_storage_write(to, storage_slot_key, value);
            }
            if let Some(touched) = tx_touched.as_mut() {
                if touched.slots.last() != Some(&(to, key)) {
                    touched.slots.push((to, key));
                }
                if touched.accounts.last() != Some(&to) {
                    touched.accounts.push(to);
                }
            }
            if let Some(tracker) = accessed_accounts {
                tracker.insert(to);
            }
            if !reads_paused && let Some(reads) = tx_reads.as_mut() {
                reads.accounts.entry(to).or_insert_with(|| AccountSnapshot {
                    info: info.clone(),
                    status: status.clone(),
                    has_storage: *has_storage,
                    exists: *exists,
                });
            }
            if *status == AccountStatus::Unmodified {
                dirty_accounts.push(to);
            }
            state_journal.record_account_parts(to, info, status, *has_storage, *exists);
            if *status == AccountStatus::Unmodified {
                *status = AccountStatus::Modified;
            } else if *status == AccountStatus::Destroyed {
                *status = AccountStatus::DestroyedModified;
            }
            *exists = true;
            if (entry.flags & SLOT_FLAG_DIRTY) == 0 {
                entry.flags |= SLOT_FLAG_DIRTY;
                storage.dirty_slots.push((key, current_value));
                *pending_dirty_slots = pending_dirty_slots.saturating_add(1);
            }
            entry.current = value;
        }
        Ok(None)
    }
}

/// Implementation for the `JUMPDEST` opcode.
pub struct OpJumpDestHandler;
impl OpcodeHandler for OpJumpDestHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::JUMPDEST)?;

        Ok(OpcodeResult::Continue)
    }
}

/// Polls `vm.cancel_atomic` / `vm.cancel_check` before charging gas or popping jump operands,
/// rewinding `pc` to the `JUMP`/`JUMPI` opcode on both cancellation and panic unwind and
/// refreshing `Memory::cached_base` on the general callback path so resuming or inspecting the VM
/// sees an exact pre-jump checkpoint matching `run_dispatch_fast` and `run_dispatch_tco`.
#[cold]
#[inline(never)]
fn poll_jump_cancel(vm: &mut VM<'_>) -> Result<(), VMError> {
    if vm.cancel_check.is_none()
        && let Some(atomic) = vm.cancel_atomic
    {
        if atomic.poll_with_progress() {
            vm.current_call_frame.pc = vm.current_call_frame.pc.saturating_sub(1);
            vm.opcode_tracer.rollback_last_step();
            return Err(VMError::from(crate::errors::InternalError::Custom(
                "execution cancelled".to_string(),
            )));
        }
        return Ok(());
    }

    struct JumpCancelGuard<'a> {
        call_frame: &'a mut crate::call_frame::CallFrame,
        opcode_tracer: &'a mut crate::opcode_tracer::LevmOpcodeTracer,
        completed: bool,
    }
    impl Drop for JumpCancelGuard<'_> {
        #[inline]
        fn drop(&mut self) {
            self.call_frame.memory.refresh_cached_base_no_alloc();
            if !self.completed {
                self.call_frame.pc = self.call_frame.pc.saturating_sub(1);
                self.opcode_tracer.rollback_last_step();
            }
        }
    }
    let cancel_atomic = vm.cancel_atomic;
    let cancel_check = vm.cancel_check;
    let mut guard = JumpCancelGuard {
        call_frame: &mut vm.current_call_frame,
        opcode_tracer: &mut vm.opcode_tracer,
        completed: false,
    };
    let cancelled = cancel_atomic.is_some_and(|a| a.poll_with_progress())
        || cancel_check.is_some_and(|check| check());
    if cancelled {
        let _ = guard.call_frame.memory.refresh_cached_base();
        return Err(VMError::from(crate::errors::InternalError::Custom(
            "execution cancelled".to_string(),
        )));
    }
    guard.call_frame.memory.refresh_cached_base()?;
    guard.completed = true;
    Ok(())
}

/// Implementation for the `JUMP` opcode.
pub struct OpJumpHandler;
impl OpcodeHandler for OpJumpHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        if vm.cancel_check.is_some() || vm.cancel_atomic.is_some() {
            if vm.current_call_frame.check_gas(gas_cost::JUMP).is_err() {
                vm.current_call_frame
                    .increase_consumed_gas(gas_cost::JUMP)?;
            }
            if vm.current_call_frame.stack.peek::<1>().is_err() {
                vm.current_call_frame
                    .increase_consumed_gas(gas_cost::JUMP)?;
                return Err(ExceptionalHalt::StackUnderflow.into());
            }
            poll_jump_cancel(vm)?;
        }

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::JUMP)?;

        let target = vm.current_call_frame.stack.pop1()?;
        jump(vm, target.try_into().unwrap_or(usize::MAX), gas_cost::JUMP)?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `JUMPI` opcode.
pub struct OpJumpIHandler;
impl OpcodeHandler for OpJumpIHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        if vm.cancel_check.is_some() || vm.cancel_atomic.is_some() {
            if vm.current_call_frame.check_gas(gas_cost::JUMPI).is_err() {
                vm.current_call_frame
                    .increase_consumed_gas(gas_cost::JUMPI)?;
            }
            let Ok(&[_target, condition]) = vm.current_call_frame.stack.peek::<2>() else {
                vm.current_call_frame
                    .increase_consumed_gas(gas_cost::JUMPI)?;
                return Err(ExceptionalHalt::StackUnderflow.into());
            };
            if !condition.is_zero() {
                poll_jump_cancel(vm)?;
            }
        }

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::JUMPI)?;

        let [target, condition] = *vm.current_call_frame.stack.pop()?;
        if !condition.is_zero() {
            jump(vm, target.try_into().unwrap_or(usize::MAX), gas_cost::JUMPI)?;
        }

        Ok(OpcodeResult::Continue)
    }
}

/// Validate and take a jump. Fuses the destination JUMPDEST (advances PC past
/// it and charges its 1 gas inline) to save a dispatch cycle on the hot path.
///
/// When the tracer is active we keep the fusion for performance and *synthesize*
/// a JUMPDEST entry in the trace log: `parent_gas_cost` is recorded as the
/// override for the parent JUMP/JUMPI step (so its `gasCost` doesn't absorb the
/// JUMPDEST charge), and the JUMPDEST step is pushed directly via
/// `synthesize_step` after the gas is charged — including when that charge is
/// what runs the frame out of gas, so the trace keeps the step an unfused
/// dispatch would have logged.
#[inline(always)]
fn jump(vm: &mut VM<'_>, target: usize, parent_gas_cost: u64) -> Result<(), VMError> {
    // Check target address validity: the target has to be a JUMPDEST that is not part
    // of a literal (aka. a PUSH immediate). Both are answered by the bitmap, which only
    // has bits set for JUMPDESTs reached by the opcode walk.
    if vm.current_call_frame.bytecode.is_valid_jumpdest(target) {
        if vm.opcode_tracer.active {
            // Override the parent JUMP/JUMPI's gasCost so the dispatch loop
            // doesn't roll the upcoming JUMPDEST charge into it.
            vm.opcode_tracer.last_opcode_gas_cost = Some(parent_gas_cost);

            // Capture the synthetic JUMPDEST step's state BEFORE charging its gas.
            let synth = build_jumpdest_step(vm, target);

            // Fuse: charge JUMPDEST + advance PC past it.
            vm.current_call_frame.pc = target.wrapping_add(1);
            if let Err(err) = vm
                .current_call_frame
                .increase_consumed_gas(gas_cost::JUMPDEST)
            {
                // The JUMPDEST charge emptied the frame. An unfused dispatch
                // reaches JUMPDEST as its own step and logs it carrying the
                // fault, so bailing out here would silently drop the frame's
                // last opcode from the trace. The fault is the JUMPDEST's, not
                // the JUMP's: close the parent step out clean, then hand the
                // pending finalize to the JUMPDEST so the dispatch loop's
                // post-step hook patches the error onto it.
                let refund = vm.substate.refunded_gas;
                vm.opcode_tracer
                    .finalize_step(parent_gas_cost, refund, None);
                if vm.opcode_tracer.synthesize_faulting_step(synth) {
                    vm.opcode_tracer.last_opcode_gas_cost = Some(gas_cost::JUMPDEST);
                }
                return Err(err.into());
            }

            vm.opcode_tracer.synthesize_step(synth);
        } else {
            // Hot path: fuse JUMP/JUMPI + JUMPDEST without any trace bookkeeping.
            vm.current_call_frame.pc = target.wrapping_add(1);
            vm.current_call_frame
                .increase_consumed_gas(gas_cost::JUMPDEST)?;
        }
        Ok(())
    } else {
        // Target address is invalid.
        Err(ExceptionalHalt::InvalidJump.into())
    }
}

/// Builds a synthetic JUMPDEST trace entry. Captures gas/stack/memory/return-data
/// state at the moment of the call (i.e. *before* the JUMPDEST gas has been
/// charged) and hands them to the shared [`opcode_tracer::build_step`] so the
/// cfg-driven conditionals (disable_stack, enable_memory, enable_return_data)
/// live in exactly one place.
#[expect(
    clippy::as_conversions,
    reason = "pc/depth/mem_size bounded; fit in target types"
)]
fn build_jumpdest_step(vm: &VM<'_>, target: usize) -> ethrex_common::tracing::OpcodeStep {
    use crate::opcode_tracer::build_step;
    use bytes::Bytes;

    let cfg = &vm.opcode_tracer.cfg;
    let gas = vm.current_call_frame.gas_remaining.max(0) as u64;
    let depth = (vm.call_frames.len() as u32).saturating_add(1);
    let refund = vm.substate.refunded_gas;
    let mem_size = vm.current_call_frame.memory.len() as u64;

    let stack_view = if cfg.disable_stack {
        Vec::new()
    } else {
        vm.collect_stack_for_trace()
    };
    let mem_view = if cfg.enable_memory {
        vm.collect_memory_for_trace()
    } else {
        Vec::new()
    };
    let return_data = if cfg.enable_return_data {
        vm.current_call_frame.sub_return_data.clone().into_bytes()
    } else {
        Bytes::new()
    };

    build_step(
        cfg,
        target as u64,
        Opcode::JUMPDEST as u8,
        gas,
        gas_cost::JUMPDEST,
        depth,
        refund,
        &stack_view,
        &mem_view,
        mem_size,
        &return_data,
        None,
    )
}
