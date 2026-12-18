//! # System operations
//!
//! Includes the following opcodes:
//!   - `CALL`
//!   - `CALLCODE`
//!   - `DELEGATECALL`
//!   - `STATICCALL`
//!   - `RETURN`
//!   - `CREATE`
//!   - `CREATE2`
//!   - `SELFDESTRUCT`
//!   - `REVERT`

use crate::{
    call_frame::CallFrame,
    constants::{AMSTERDAM_INIT_CODE_MAX_SIZE, FAIL, INIT_CODE_MAX_SIZE, SUCCESS},
    db::{Database, gen_db::GeneralizedDatabase},
    errors::{ContextResult, ExceptionalHalt, InternalError, OpcodeResult, TxResult, VMError},
    gas_cost,
    memory::{self, CallData, ReturnData, calculate_memory_size},
    opcode_handlers::OpcodeHandler,
    precompiles,
    utils::{address_to_word, word_to_address, *},
    vm::{FrameTxContext, Substate, VM},
};
use bytes::Bytes;
use ethrex_common::seeded_hash::SeededHashMap;
use ethrex_common::{Address, H256, U256, evm::calculate_create_address, types::Fork};
use ethrex_common::{
    tracing::CallType,
    types::{Code, InitcodeBuffer, block_access_list::BlockAccessListRecorder},
};
use std::mem;

/// Implementation for the `SETSELFDELEGATE` opcode (EIP-7851).
///
/// Records `0xef0101 || delegate` as the pending code of the executing account and
/// ends the frame, as `RETURN` with no data would, pushing nothing. The pending
/// code is written when the top-level frame ends without reverting or halting, or,
/// for an account being created, deposited when its creation completes. The
/// executing account's own code, not the code it runs, must be a delegation
/// indicator, unless the account is being created, and `delegate` must not be
/// zero. The instruction costs the access, plus, for an existing account, the
/// write when the new indicator differs from the account's pending one, or from
/// its code if none is pending: the creation of an account charges the 23 bytes
/// as a code deposit instead. `delegate` is not accessed.
pub struct OpSetSelfDelegateHandler;
impl OpcodeHandler for OpSetSelfDelegateHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        if vm.current_call_frame.is_static {
            return Err(ExceptionalHalt::OpcodeNotAllowedInStaticContext.into());
        }
        let [delegate] = *vm.current_call_frame.stack.pop()?;
        let delegate = word_to_address(delegate);

        let authority = vm.current_call_frame.to;
        let being_created = vm.current_call_frame.is_creating_authority;
        let fork = vm.env.config.fork;
        let code = vm.db.get_account_code(authority)?.code();
        if !being_created && !code_has_delegation(code, fork)? {
            return Err(ExceptionalHalt::SelfDelegateWithoutDelegation.into());
        }
        if delegate.is_zero() {
            return Err(ExceptionalHalt::SelfDelegateToZeroAddress.into());
        }

        // Every failure above halts and consumes the frame's gas, so the access is
        // charged once, with the write.
        let unchanged = being_created
            || match vm.substate.pending_delegate(authority) {
                Some(pending) => pending == delegate,
                None => {
                    code.strip_prefix(&ethrex_common::types::ECDSA_DISABLED_DELEGATION_PREFIX[..])
                        == Some(delegate.as_bytes())
                }
            };
        let gas_cost = if unchanged {
            gas_cost::SETSELFDELEGATE_ACCESS_GAS
        } else {
            gas_cost::SETSELFDELEGATE_ACCESS_GAS + gas_cost::SETSELFDELEGATE_WRITE_GAS
        };
        vm.current_call_frame.increase_consumed_gas(gas_cost)?;

        vm.substate.add_pending_delegation(authority, delegate);
        vm.current_call_frame.output = ReturnData::default();
        Ok(OpcodeResult::Halt)
    }
}

type PeekCodeRef<'db> = (Option<&'db Code>, Option<(Address, u64)>);

/// Fast inline check for whether a bytecode slice could be a delegation indicator: EIP-7702's
/// `0xef0100 || 20-byte address` or, from Hegota, EIP-7851's `0xef0101 || 20-byte address`
/// (always exactly 23 bytes). 99.9%+ of contract code has `len != 23`, turning the hot-path
/// check into a single integer comparison; the cold path applies the exact, fork-aware check.
#[inline(always)]
fn code_might_be_delegation(bytes: &[u8]) -> bool {
    const DELEGATION_LEN: usize = 23;
    bytes.len() == DELEGATION_LEN && bytes.starts_with(&[0xef, 0x01])
}

/// Cold path for EIP-7702 delegation indicator parsing (returns `(None, Some((auth, cost)))`
/// without cloning the 23-byte delegation indicator).
#[cold]
#[inline(never)]
fn peek_delegation_cold<'db>(
    code: &'db Code,
    substate: &Substate,
    address: Address,
    fork: Fork,
) -> Result<PeekCodeRef<'db>, VMError> {
    if !crate::utils::follows_delegation(&address, fork) || !code_has_delegation(code.code(), fork)?
    {
        return Ok(((!code.is_empty()).then_some(code), None));
    }
    let auth_address = get_authorized_address_from_code(code.code())?;
    let access_cost = if substate.is_address_accessed(&auth_address) {
        gas_cost::WARM_ADDRESS_ACCESS_COST
    } else {
        gas_cost::cold_account_access_cost(fork)
    };
    Ok((None, Some((auth_address, access_cost))))
}

/// Cold path for uncached CALL target code loading from `store` into `db.codes`.
#[cold]
#[inline(never)]
fn peek_code_vacant_cold<'db>(
    entry: std::collections::hash_map::VacantEntry<'db, H256, Code>,
    store: &dyn Database,
    substate: &Substate,
    address: Address,
    fork: Fork,
) -> Result<PeekCodeRef<'db>, VMError> {
    let code = store.get_account_code(*entry.key())?;
    let code_ref = entry.insert(code);
    if !code_might_be_delegation(code_ref.code()) {
        return Ok(((!code_ref.is_empty()).then_some(code_ref), None));
    }
    peek_delegation_cold(code_ref, substate, address, fork)
}

/// Peeks a CALL-family target's code by borrowing only `db.codes` (zero `Code::clone()`, single
/// hash probe).
///
/// The common case (cached, non-delegated contract code) resolves inline via a single
/// `codes.entry` occupied hit + 1-instruction length check (`len != 23`); store misses and
/// EIP-7702 delegations branch to shared `#[cold] #[inline(never)]` slow paths in `.text.unlikely`.
#[inline(always)]
fn peek_code_ref_split<'db>(
    codes: &'db mut SeededHashMap<H256, Code>,
    store: &dyn Database,
    substate: &Substate,
    address: Address,
    fork: Fork,
    code_hash: Option<H256>,
) -> Result<PeekCodeRef<'db>, VMError> {
    let Some(code_hash) = code_hash else {
        return Ok((None, None));
    };
    match codes.entry(code_hash) {
        std::collections::hash_map::Entry::Occupied(entry) => {
            let code = entry.into_mut();
            if !code_might_be_delegation(code.code()) {
                return Ok(((!code.is_empty()).then_some(code), None));
            }
            peek_delegation_cold(code, substate, address, fork)
        }
        std::collections::hash_map::Entry::Vacant(entry) => {
            peek_code_vacant_cold(entry, store, substate, address, fork)
        }
    }
}

/// Cold EIP-7702 delegation target resolution shared by all four CALL-family handlers so the
/// delegation check, account load, and delegate code load live once in `.text.unlikely`.
/// Returns `Some(code_hash)` (already loaded into `db.codes`) when the delegate has non-empty
/// bytecode, releasing `&mut db` so the caller keeps only a disjoint borrow of `db.codes`.
#[cold]
#[inline(never)]
fn resolve_call_delegation_split(
    db: &mut GeneralizedDatabase,
    current_call_frame: &CallFrame,
    substate: &mut Substate,
    static_cost: u64,
    auth_address: Address,
    access_cost: u64,
    fork: Fork,
) -> Result<Option<H256>, VMError> {
    let total_cost = static_cost
        .checked_add(access_cost)
        .ok_or(ExceptionalHalt::OutOfGas)?;
    if let Err(err) = current_call_frame.check_gas(total_cost) {
        db.observe_cold_check(auth_address);
        return Err(err.into());
    }
    substate.add_accessed_address(auth_address);
    let auth_code_hash = {
        let auth_acc = db.get_account(auth_address)?;
        auth_acc.has_code().then_some(auth_acc.info.code_hash)
    };
    match auth_code_hash {
        Some(ch) => {
            let code = GeneralizedDatabase::get_code_split(&mut db.codes, db.store.as_ref(), ch)?;
            // From Hegota a delegation to a protocol verifier (EIP-8141) executes nothing
            // (see `delegated_code`); its code is still read, as the access the delegation
            // pays for.
            if fork >= Fork::Hegota && ethrex_common::types::is_protocol_verifier(&auth_address) {
                return Ok(None);
            }
            Ok((!code.is_empty()).then_some(ch))
        }
        None => Ok(None),
    }
}

/// Cold Amsterdam+ BAL touch recorder shared by all four CALL-family handlers. Callers gate on
/// `vm.db.bal_recorder.is_some()` so pre-Amsterdam blocks pay a single predicted-not-taken branch.
#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "out-of-line disjoint-borrow helper for CALL-family handlers"
)]
fn record_bal_call_touch_split(
    bal_recorder: Option<&mut BlockAccessListRecorder>,
    gas_remaining: i64,
    target: Address,
    code_address: Address,
    is_delegation_7702: bool,
    eip7702_gas_consumed: u64,
    basic_cost: u64,
    create_cost: u64,
) {
    let Some(recorder) = bal_recorder else {
        return;
    };
    if gas_remaining >= i64::try_from(basic_cost).unwrap_or(i64::MAX) {
        recorder.record_touched_address(target);

        if is_delegation_7702 {
            let delegation_check = basic_cost
                .saturating_add(create_cost)
                .saturating_add(eip7702_gas_consumed);
            if gas_remaining >= i64::try_from(delegation_check).unwrap_or(i64::MAX) {
                recorder.record_touched_address(code_address);
            }
        }
    }
}

pub struct OpCallHandler;
impl OpcodeHandler for OpCallHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [
            gas,
            callee,
            value,
            args_offset,
            args_len,
            return_offset,
            return_len,
        ] = *vm.current_call_frame.stack.pop()?;
        let callee = word_to_address(callee);
        let (args_len, args_offset) = size_offset_to_usize(args_len, args_offset)?;
        let (return_len, return_offset) = size_offset_to_usize(return_len, return_offset)?;

        // Validations.
        if vm.current_call_frame.is_static && !value.is_zero() {
            return Err(ExceptionalHalt::OpcodeNotAllowedInStaticContext.into());
        }

        let value_cost = if !value.is_zero() {
            gas_cost::call_positive_value_cost(vm.env.config.fork)
        } else {
            0
        };
        let (new_memory_size, address_was_cold, static_cost) = vm.check_call_static_gas(
            args_offset,
            args_len,
            return_offset,
            return_len,
            callee,
            value_cost,
        )?;

        if address_was_cold {
            vm.substate.add_accessed_address(callee);
        }
        // Fetch `callee` once and reuse it for both the positive-value emptiness check and
        // EIP-7702 delegation detection. Zero-value CALLs skip the emptiness check (matching
        // EELS' gating of `is_account_alive` on `value != 0`), while still loading `callee`
        // to inspect its code for delegation.
        let (address_is_empty, callee_code_hash) = {
            let account = vm.db.get_account(callee)?;
            let is_empty = if value.is_zero() {
                false
            } else {
                account.is_empty()
            };
            (
                is_empty,
                account.has_code().then_some(account.info.code_hash),
            )
        };
        let fork = vm.env.config.fork;

        // Detect a 7702 delegation without cloning `Code` or reading the delegate account:
        // per EELS the delegate access cost is gas-checked first, so an OOG must not leak
        // the delegate read into execution witnesses (EIP-8025).
        let (mut target_code_ref, delegation) = peek_code_ref_split(
            &mut vm.db.codes,
            vm.db.store.as_ref(),
            &vm.substate,
            callee,
            fork,
            callee_code_hash,
        )?;
        let is_delegation_7702 = delegation.is_some();
        let (eip7702_gas_consumed, code_address) = match delegation {
            Some((auth_address, access_cost)) => (access_cost, auth_address),
            None => (0, callee),
        };

        // EIP-8141 mempool validation-trace (cold path): release `&Code` before `&mut vm`.
        if vm.validation_observer.active {
            let had_target_code = target_code_ref.is_some();
            target_code_ref = None;
            vm.validation_check_call_target(callee, is_delegation_7702)?;
            if had_target_code && let Some(ch) = callee_code_hash {
                target_code_ref = vm.db.codes.get(&ch);
            }
        }

        let create_cost = if address_is_empty {
            gas_cost::CALL_TO_EMPTY_ACCOUNT
        } else {
            0
        };

        // BAL touches the target before the delegation gas check, so a failed
        // delegate-access check still leaves the target recorded.
        if vm.db.bal_recorder.is_some() {
            record_bal_call_touch_split(
                vm.db.bal_recorder.as_mut(),
                vm.current_call_frame.gas_remaining,
                callee,
                code_address,
                is_delegation_7702,
                eip7702_gas_consumed,
                static_cost,
                create_cost,
            );
        }

        // `create_cost` is EIP-8037 state gas (charged via `increase_state_gas`
        // below) and must not appear in the regular-gas check.
        let mut bytecode_ref: Option<&Code> = if let Some((auth_address, access_cost)) = delegation
        {
            let delegate_hash = resolve_call_delegation_split(
                vm.db,
                &vm.current_call_frame,
                &mut vm.substate,
                static_cost,
                auth_address,
                access_cost,
                vm.env.config.fork,
            )?;
            delegate_hash.and_then(|ch| vm.db.codes.get(&ch))
        } else {
            target_code_ref
        };

        // Compute gas_left after eip7702 consumption (without modifying gas_remaining yet).
        #[expect(clippy::as_conversions, reason = "safe")]
        let gas_left = (vm.current_call_frame.gas_remaining as u64)
            .checked_sub(eip7702_gas_consumed)
            .ok_or(ExceptionalHalt::OutOfGas)?;

        // EIP-8037 (Amsterdam+): account for state gas spill in child gas computation,
        // but charge state gas AFTER regular gas per EIPs#11421.
        // Regular gas OOG must not consume state gas that would inflate the parent's
        // reservoir on frame failure.
        let needs_state_gas = fork >= Fork::Amsterdam && address_is_empty;
        let gas_left = if needs_state_gas {
            let state_gas_new_account = vm.state_gas_new_account;
            let from_reservoir = vm.state_gas_reservoir.min(state_gas_new_account);
            // Safe: from_reservoir = min(reservoir, state_gas_new_account) <= state_gas_new_account
            #[expect(
                clippy::arithmetic_side_effects,
                reason = "from_reservoir <= state_gas_new_account"
            )]
            let spill = state_gas_new_account - from_reservoir;
            gas_left
                .checked_sub(spill)
                .ok_or(ExceptionalHalt::OutOfGas)?
        } else {
            gas_left
        };

        let value_to_empty_account =
            if address_is_empty && !value.is_zero() && fork < Fork::Amsterdam {
                gas_cost::CALL_TO_EMPTY_ACCOUNT
            } else {
                0
            };
        let (gas_cost, gas_limit) = gas_cost::call_from_static_cost(
            static_cost,
            value_to_empty_account,
            value.is_zero(),
            gas,
            gas_left,
            gas_cost::CALL_POSITIVE_VALUE_STIPEND,
        )?;

        // Refresh memory pointer and verify full host `Vec` capacity (including `current_base`)
        // AFTER all EVM gas checks (static gas, cold witness observation, EIP-7702 delegation
        // surcharge, call-to-empty-account gas) so 32-bit and 64-bit hosts agree on every EVM OOG,
        // while aborting cleanly before mutating gas/state-gas/tracer state on a leaked host
        // borrow or host capacity overflow.
        let new_memory_size = vm
            .current_call_frame
            .memory
            .check_host_capacity(new_memory_size)?;
        vm.current_call_frame.memory.refresh_cached_base()?;

        // Charge regular gas first (before state gas, per EIPs#11421).
        vm.current_call_frame.increase_consumed_gas(
            gas_cost
                .checked_add(eip7702_gas_consumed)
                .ok_or(ExceptionalHalt::OutOfGas)?,
        )?;

        // Then charge state gas for new account creation. An empty account has no code, so
        // `bytecode_ref` is always `None` when `needs_state_gas` is true.
        if needs_state_gas {
            debug_assert!(bytecode_ref.is_none());
            bytecode_ref = None;
            vm.increase_state_gas(vm.state_gas_new_account)?;
        }

        // Struct-log: record the geth-compatible CALL gasCost.
        // Geth's gasCost for CALL family = intrinsic_overhead + callGasTemp (forwarded gas
        // WITHOUT stipend). LEVM's `gas_cost` already equals `call_gas_costs + gas_forwarded`,
        // i.e. `intrinsic + callGasTemp`. Stipend is added later inside the child frame, after
        // the tracer fires, so it is NOT part of the reported gasCost.
        if vm.opcode_tracer.active {
            let geth_cost = gas_cost.saturating_add(eip7702_gas_consumed);
            vm.opcode_tracer.last_opcode_gas_cost = Some(geth_cost);
        }

        // Resize memory and build calldata view in one pass (skips borrow when already sized).
        let data = vm
            .current_call_frame
            .memory
            .resize_and_calldata_view_after_refresh(new_memory_size, args_offset, args_len)?;

        // Trace CALL operation.
        vm.tracer.enter(
            CallType::CALL,
            vm.current_call_frame.to,
            callee,
            value,
            gas_limit,
            &data,
        )?;

        // Defer `Code::clone()` past all gas/capacity/depth/precompile/OutOfFund checks with
        // zero extra `db.codes` hash probes.
        let is_precompile = !is_delegation_7702
            && precompiles::is_precompile_with_moves(
                &code_address,
                fork,
                vm.vm_type,
                vm.db.precompile_moves.as_deref(),
            );
        let bytecode = if bytecode_ref.is_none()
            || vm.current_call_frame.depth >= 1024
            || is_precompile
            || (!value.is_zero()
                && vm
                    .db
                    .current_accounts_state
                    .get(&vm.current_call_frame.to)
                    .is_some_and(|acc| acc.info.balance < value))
        {
            None
        } else {
            bytecode_ref.cloned()
        };

        // Generic call.
        vm.generic_call_inner(
            gas_limit,
            value,
            vm.current_call_frame.to,
            callee,
            code_address,
            true,
            vm.current_call_frame.is_static,
            data,
            return_offset,
            return_len,
            bytecode,
            is_precompile,
            is_delegation_7702,
            needs_state_gas,
            None,
            false,
        )
    }
}

pub struct OpCallCodeHandler;
impl OpcodeHandler for OpCallCodeHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [
            gas,
            address,
            value,
            args_offset,
            args_len,
            return_offset,
            return_len,
        ] = *vm.current_call_frame.stack.pop()?;
        let address = word_to_address(address);
        let (args_len, args_offset) = size_offset_to_usize(args_len, args_offset)?;
        let (return_len, return_offset) = size_offset_to_usize(return_len, return_offset)?;

        let value_cost = if !value.is_zero() {
            gas_cost::call_positive_value_cost(vm.env.config.fork)
        } else {
            0
        };
        let (new_memory_size, address_was_cold, static_cost) = vm.check_call_static_gas(
            args_offset,
            args_len,
            return_offset,
            return_len,
            address,
            value_cost,
        )?;

        if address_was_cold {
            vm.substate.add_accessed_address(address);
        }
        let target_code_hash = {
            let account = vm.db.get_account(address)?;
            account.has_code().then_some(account.info.code_hash)
        };
        let fork = vm.env.config.fork;
        // Detect a 7702 delegation without cloning `Code` or reading the delegate account:
        // per EELS the delegate access cost is gas-checked first, so an OOG must not leak
        // the delegate read into execution witnesses (EIP-8025).
        let (mut target_code_ref, delegation) = peek_code_ref_split(
            &mut vm.db.codes,
            vm.db.store.as_ref(),
            &vm.substate,
            address,
            fork,
            target_code_hash,
        )?;
        let is_delegation_7702 = delegation.is_some();
        let (eip7702_gas_consumed, code_address) = match delegation {
            Some((auth_address, access_cost)) => (access_cost, auth_address),
            None => (0, address),
        };

        // EIP-8141 mempool validation-trace: CALLCODE target check (CALLCODE
        // itself is banned in non-deploy prefix frames; this also guards the
        // deploy-frame case).
        if vm.validation_observer.active {
            let had_target_code = target_code_ref.is_some();
            target_code_ref = None;
            vm.validation_check_call_target(address, is_delegation_7702)?;
            if had_target_code && let Some(ch) = target_code_hash {
                target_code_ref = vm.db.codes.get(&ch);
            }
        }

        // BAL touches the target before the delegation gas check.
        if vm.db.bal_recorder.is_some() {
            record_bal_call_touch_split(
                vm.db.bal_recorder.as_mut(),
                vm.current_call_frame.gas_remaining,
                address,
                code_address,
                is_delegation_7702,
                eip7702_gas_consumed,
                static_cost,
                0,
            );
        }

        let bytecode_ref: Option<&Code> = if let Some((auth_address, access_cost)) = delegation {
            let delegate_hash = resolve_call_delegation_split(
                vm.db,
                &vm.current_call_frame,
                &mut vm.substate,
                static_cost,
                auth_address,
                access_cost,
                vm.env.config.fork,
            )?;
            delegate_hash.and_then(|ch| vm.db.codes.get(&ch))
        } else {
            target_code_ref
        };

        #[expect(clippy::as_conversions, reason = "safe")]
        let gas_left = (vm.current_call_frame.gas_remaining as u64)
            .checked_sub(eip7702_gas_consumed)
            .ok_or(ExceptionalHalt::OutOfGas)?;
        let (gas_cost, gas_limit) = gas_cost::call_from_static_cost(
            static_cost,
            0,
            value.is_zero(),
            gas,
            gas_left,
            gas_cost::CALLCODE_POSITIVE_VALUE_STIPEND,
        )?;
        let new_memory_size = vm
            .current_call_frame
            .memory
            .check_host_capacity(new_memory_size)?;
        vm.current_call_frame.memory.refresh_cached_base()?;
        vm.current_call_frame.increase_consumed_gas(
            gas_cost
                .checked_add(eip7702_gas_consumed)
                .ok_or(ExceptionalHalt::OutOfGas)?,
        )?;

        // Struct-log: geth-compatible CALLCODE gasCost (intrinsic + forwarded, no stipend).
        if vm.opcode_tracer.active {
            let geth_cost = gas_cost.saturating_add(eip7702_gas_consumed);
            vm.opcode_tracer.last_opcode_gas_cost = Some(geth_cost);
        }

        // Resize memory and build calldata view in one pass (skips borrow when already sized).
        let data = vm
            .current_call_frame
            .memory
            .resize_and_calldata_view_after_refresh(new_memory_size, args_offset, args_len)?;

        // Trace CALL operation.
        vm.tracer.enter(
            CallType::CALLCODE,
            vm.current_call_frame.to,
            code_address,
            value,
            gas_limit,
            &data,
        )?;

        let is_precompile = !is_delegation_7702
            && precompiles::is_precompile_with_moves(
                &code_address,
                fork,
                vm.vm_type,
                vm.db.precompile_moves.as_deref(),
            );
        let bytecode = if bytecode_ref.is_none()
            || vm.current_call_frame.depth >= 1024
            || is_precompile
            || (!value.is_zero()
                && vm
                    .db
                    .current_accounts_state
                    .get(&vm.current_call_frame.to)
                    .is_some_and(|acc| acc.info.balance < value))
        {
            None
        } else {
            bytecode_ref.cloned()
        };

        // Generic call.
        vm.generic_call_inner(
            gas_limit,
            value,
            vm.current_call_frame.to,
            vm.current_call_frame.to,
            code_address,
            true,
            vm.current_call_frame.is_static,
            data,
            return_offset,
            return_len,
            bytecode,
            is_precompile,
            is_delegation_7702,
            false,
            Some(address),
            true,
        )
    }
}

pub struct OpDelegateCallHandler;
impl OpcodeHandler for OpDelegateCallHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [
            gas,
            address,
            args_offset,
            args_len,
            return_offset,
            return_len,
        ] = *vm.current_call_frame.stack.pop()?;
        let address = word_to_address(address);
        let (args_len, args_offset) = size_offset_to_usize(args_len, args_offset)?;
        let (return_len, return_offset) = size_offset_to_usize(return_len, return_offset)?;

        let (new_memory_size, address_was_cold, static_cost) =
            vm.check_call_static_gas(args_offset, args_len, return_offset, return_len, address, 0)?;

        if address_was_cold {
            vm.substate.add_accessed_address(address);
        }
        let target_code_hash = {
            let account = vm.db.get_account(address)?;
            account.has_code().then_some(account.info.code_hash)
        };
        let fork = vm.env.config.fork;
        // Detect a 7702 delegation without cloning `Code` or reading the delegate account:
        // per EELS the delegate access cost is gas-checked first, so an OOG must not leak
        // the delegate read into execution witnesses (EIP-8025).
        let (mut target_code_ref, delegation) = peek_code_ref_split(
            &mut vm.db.codes,
            vm.db.store.as_ref(),
            &vm.substate,
            address,
            fork,
            target_code_hash,
        )?;
        let is_delegation_7702 = delegation.is_some();
        let (eip7702_gas_consumed, code_address) = match delegation {
            Some((auth_address, access_cost)) => (access_cost, auth_address),
            None => (0, address),
        };

        // EIP-8141 mempool validation-trace: the call target must be an existing
        // account or precompile and not EIP-7702-delegated (sender exempt).
        if vm.validation_observer.active {
            let had_target_code = target_code_ref.is_some();
            target_code_ref = None;
            vm.validation_check_call_target(address, is_delegation_7702)?;
            if had_target_code && let Some(ch) = target_code_hash {
                target_code_ref = vm.db.codes.get(&ch);
            }
        }

        // BAL touches the target before the delegation gas check.
        if vm.db.bal_recorder.is_some() {
            record_bal_call_touch_split(
                vm.db.bal_recorder.as_mut(),
                vm.current_call_frame.gas_remaining,
                address,
                code_address,
                is_delegation_7702,
                eip7702_gas_consumed,
                static_cost,
                0,
            );
        }

        let bytecode_ref: Option<&Code> = if let Some((auth_address, access_cost)) = delegation {
            let delegate_hash = resolve_call_delegation_split(
                vm.db,
                &vm.current_call_frame,
                &mut vm.substate,
                static_cost,
                auth_address,
                access_cost,
                vm.env.config.fork,
            )?;
            delegate_hash.and_then(|ch| vm.db.codes.get(&ch))
        } else {
            target_code_ref
        };

        #[expect(clippy::as_conversions, reason = "safe")]
        let gas_left = (vm.current_call_frame.gas_remaining as u64)
            .checked_sub(eip7702_gas_consumed)
            .ok_or(ExceptionalHalt::OutOfGas)?;
        let (gas_cost, gas_limit) =
            gas_cost::call_from_static_cost(static_cost, 0, true, gas, gas_left, 0)?;
        let new_memory_size = vm
            .current_call_frame
            .memory
            .check_host_capacity(new_memory_size)?;
        vm.current_call_frame.memory.refresh_cached_base()?;
        vm.current_call_frame.increase_consumed_gas(
            gas_cost
                .checked_add(eip7702_gas_consumed)
                .ok_or(ExceptionalHalt::OutOfGas)?,
        )?;

        // Struct-log: geth-compatible DELEGATECALL gasCost (intrinsic + forwarded).
        if vm.opcode_tracer.active {
            let geth_cost = gas_cost.saturating_add(eip7702_gas_consumed);
            vm.opcode_tracer.last_opcode_gas_cost = Some(geth_cost);
        }

        // Resize memory and build calldata view in one pass (skips borrow when already sized).
        let data = vm
            .current_call_frame
            .memory
            .resize_and_calldata_view_after_refresh(new_memory_size, args_offset, args_len)?;

        // Trace CALL operation.
        // In this trace the `from` is the current contract, we don't want the `from` to be,
        // for example, the EOA that sent the transaction.
        vm.tracer.enter(
            CallType::DELEGATECALL,
            vm.current_call_frame.to,
            code_address,
            vm.current_call_frame.msg_value,
            gas_limit,
            &data,
        )?;

        let is_precompile = !is_delegation_7702
            && precompiles::is_precompile_with_moves(
                &code_address,
                fork,
                vm.vm_type,
                vm.db.precompile_moves.as_deref(),
            );
        let skip_code_clone = vm.current_call_frame.depth >= 1024 || is_precompile;
        let bytecode = if skip_code_clone {
            None
        } else {
            bytecode_ref.cloned()
        };

        // Generic call.
        vm.generic_call_inner(
            gas_limit,
            vm.current_call_frame.msg_value,
            vm.current_call_frame.msg_sender,
            vm.current_call_frame.to,
            code_address,
            false,
            vm.current_call_frame.is_static,
            data,
            return_offset,
            return_len,
            bytecode,
            is_precompile,
            is_delegation_7702,
            false,
            None,
            true,
        )
    }
}

pub struct OpStaticCallHandler;
impl OpcodeHandler for OpStaticCallHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [
            gas,
            address,
            args_offset,
            args_len,
            return_offset,
            return_len,
        ] = *vm.current_call_frame.stack.pop()?;
        let address = word_to_address(address);
        let (args_len, args_offset) = size_offset_to_usize(args_len, args_offset)?;
        let (return_len, return_offset) = size_offset_to_usize(return_len, return_offset)?;

        let (new_memory_size, address_was_cold, static_cost) =
            vm.check_call_static_gas(args_offset, args_len, return_offset, return_len, address, 0)?;

        if address_was_cold {
            vm.substate.add_accessed_address(address);
        }
        let target_code_hash = {
            let account = vm.db.get_account(address)?;
            account.has_code().then_some(account.info.code_hash)
        };
        let fork = vm.env.config.fork;
        // Detect a 7702 delegation without cloning `Code` or reading the delegate account:
        // per EELS the delegate access cost is gas-checked first, so an OOG must not leak
        // the delegate read into execution witnesses (EIP-8025).
        let (mut target_code_ref, delegation) = peek_code_ref_split(
            &mut vm.db.codes,
            vm.db.store.as_ref(),
            &vm.substate,
            address,
            fork,
            target_code_hash,
        )?;
        let is_delegation_7702 = delegation.is_some();
        let (eip7702_gas_consumed, code_address) = match delegation {
            Some((auth_address, access_cost)) => (access_cost, auth_address),
            None => (0, address),
        };

        // EIP-8141 mempool validation-trace: the call target must be an existing
        // account or precompile and not EIP-7702-delegated (sender exempt).
        if vm.validation_observer.active {
            let had_target_code = target_code_ref.is_some();
            target_code_ref = None;
            vm.validation_check_call_target(address, is_delegation_7702)?;
            if had_target_code && let Some(ch) = target_code_hash {
                target_code_ref = vm.db.codes.get(&ch);
            }
        }

        // BAL touches the target before the delegation gas check.
        if vm.db.bal_recorder.is_some() {
            record_bal_call_touch_split(
                vm.db.bal_recorder.as_mut(),
                vm.current_call_frame.gas_remaining,
                address,
                code_address,
                is_delegation_7702,
                eip7702_gas_consumed,
                static_cost,
                0,
            );
        }

        let bytecode_ref: Option<&Code> = if let Some((auth_address, access_cost)) = delegation {
            let delegate_hash = resolve_call_delegation_split(
                vm.db,
                &vm.current_call_frame,
                &mut vm.substate,
                static_cost,
                auth_address,
                access_cost,
                vm.env.config.fork,
            )?;
            delegate_hash.and_then(|ch| vm.db.codes.get(&ch))
        } else {
            target_code_ref
        };

        #[expect(clippy::as_conversions, reason = "safe")]
        let gas_left = (vm.current_call_frame.gas_remaining as u64)
            .checked_sub(eip7702_gas_consumed)
            .ok_or(ExceptionalHalt::OutOfGas)?;
        let (gas_cost, gas_limit) =
            gas_cost::call_from_static_cost(static_cost, 0, true, gas, gas_left, 0)?;
        let new_memory_size = vm
            .current_call_frame
            .memory
            .check_host_capacity(new_memory_size)?;
        vm.current_call_frame.memory.refresh_cached_base()?;
        vm.current_call_frame.increase_consumed_gas(
            gas_cost
                .checked_add(eip7702_gas_consumed)
                .ok_or(ExceptionalHalt::OutOfGas)?,
        )?;

        // Struct-log: geth-compatible STATICCALL gasCost (intrinsic + forwarded).
        if vm.opcode_tracer.active {
            let geth_cost = gas_cost.saturating_add(eip7702_gas_consumed);
            vm.opcode_tracer.last_opcode_gas_cost = Some(geth_cost);
        }

        // Resize memory and build calldata view in one pass (skips borrow when already sized).
        let data = vm
            .current_call_frame
            .memory
            .resize_and_calldata_view_after_refresh(new_memory_size, args_offset, args_len)?;

        // Trace CALL operation.
        vm.tracer.enter(
            CallType::STATICCALL,
            vm.current_call_frame.to,
            address,
            U256::zero(),
            gas_limit,
            &data,
        )?;

        let is_precompile = !is_delegation_7702
            && precompiles::is_precompile_with_moves(
                &address,
                fork,
                vm.vm_type,
                vm.db.precompile_moves.as_deref(),
            );
        let skip_code_clone = vm.current_call_frame.depth >= 1024 || is_precompile;
        let bytecode = if skip_code_clone {
            None
        } else {
            bytecode_ref.cloned()
        };

        // Generic call.
        vm.generic_call_inner(
            gas_limit,
            U256::zero(),
            vm.current_call_frame.to,
            address,
            address,
            false,
            true,
            data,
            return_offset,
            return_len,
            bytecode,
            is_precompile,
            is_delegation_7702,
            false,
            None,
            false,
        )
    }
}

pub struct OpReturnHandler;
impl OpcodeHandler for OpReturnHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [offset, len] = *vm.current_call_frame.stack.pop()?;
        let (len, offset) = size_offset_to_usize(len, offset)?;

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::exit_opcode(
                calculate_memory_size(offset, len)?,
                vm.current_call_frame.memory.len(),
            )?)?;

        if len != 0 {
            vm.current_call_frame.output =
                vm.current_call_frame
                    .memory
                    .with_range(offset, len, ReturnData::from_slice)?;
        }

        Ok(OpcodeResult::Halt)
    }
}

pub struct OpCreateHandler;
impl OpcodeHandler for OpCreateHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        // EIP-8037 (Amsterdam+): is_static check before stack pops and gas charging,
        // consistent with SSTORE, CALL, and SELFDESTRUCT.
        if vm.env.config.fork >= Fork::Amsterdam && vm.current_call_frame.is_static {
            return Err(ExceptionalHalt::OpcodeNotAllowedInStaticContext.into());
        }

        let [value_in_wei, code_offset, code_len] = *vm.current_call_frame.stack.pop()?;
        let (code_len, code_offset) = size_offset_to_usize(code_len, code_offset)?;

        let create_gas = gas_cost::create(
            calculate_memory_size(code_offset, code_len)?,
            vm.current_call_frame.memory.len(),
            code_len,
            vm.env.config.fork,
        )?;
        vm.current_call_frame.increase_consumed_gas(create_gas)?;

        // Struct-log: record the opcode-level gas before generic_create charges forwarded gas.
        if vm.opcode_tracer.active {
            vm.opcode_tracer.last_opcode_gas_cost = Some(create_gas);
        }

        // EIP-8141 mempool validation-trace: contract creation is a state write
        // permitted only inside the deploy frame.
        if vm.validation_observer.active {
            vm.validation_check_create();
        }

        vm.generic_create(value_in_wei, code_offset, code_len, None)
    }
}

pub struct OpCreate2Handler;
impl OpcodeHandler for OpCreate2Handler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        // EIP-8037 (Amsterdam+): is_static check before stack pops and gas charging,
        // consistent with SSTORE, CALL, and SELFDESTRUCT.
        if vm.env.config.fork >= Fork::Amsterdam && vm.current_call_frame.is_static {
            return Err(ExceptionalHalt::OpcodeNotAllowedInStaticContext.into());
        }

        let [value_in_wei, code_offset, code_len, salt] = *vm.current_call_frame.stack.pop()?;
        let (code_len, code_offset) = size_offset_to_usize(code_len, code_offset)?;

        let create2_gas = gas_cost::create_2(
            calculate_memory_size(code_offset, code_len)?,
            vm.current_call_frame.memory.len(),
            code_len,
            vm.env.config.fork,
        )?;
        vm.current_call_frame.increase_consumed_gas(create2_gas)?;

        // Struct-log: record the opcode-level gas before generic_create charges forwarded gas.
        if vm.opcode_tracer.active {
            vm.opcode_tracer.last_opcode_gas_cost = Some(create2_gas);
        }

        // EIP-8141 mempool validation-trace: contract creation is a state write
        // permitted only inside the deploy frame.
        if vm.validation_observer.active {
            vm.validation_check_create();
        }

        vm.generic_create(value_in_wei, code_offset, code_len, Some(salt))
    }
}

pub struct OpSelfDestructHandler;
impl OpcodeHandler for OpSelfDestructHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        // EIP-8141: in a frame transaction, at any call depth, SELFDESTRUCT reverts
        // the current call frame with empty return data before it reads the stack,
        // checks the static context or charges gas. Nothing is accessed,
        // transferred, deleted or logged, and the caller keeps the unused gas.
        if vm.frame_tx_context.is_some() {
            vm.current_call_frame.output = ReturnData::default();
            return Err(VMError::RevertOpcode);
        }
        if vm.current_call_frame.is_static {
            return Err(ExceptionalHalt::OpcodeNotAllowedInStaticContext.into());
        }

        let beneficiary = word_to_address(vm.current_call_frame.stack.pop1()?);
        let to = vm.current_call_frame.to;

        let target_account_is_cold = vm.substate.add_accessed_address(beneficiary);

        // EELS (Amsterdam) checks the base cost (SELFDESTRUCT + cold access)
        // BEFORE the beneficiary/self state reads: an OOG here must not leak
        // those reads into execution witnesses (EIP-8025).
        if vm.env.config.fork >= Fork::Amsterdam {
            let base_cost =
                gas_cost::selfdestruct_base(target_account_is_cold, vm.env.config.fork)?;
            // Phase 1: Check base cost is available (without charging)
            #[expect(clippy::as_conversions, reason = "base_cost fits in i64")]
            if vm.current_call_frame.gas_remaining < (base_cost as i64) {
                if target_account_is_cold {
                    vm.db.observe_cold_check(beneficiary);
                }
                return Err(ExceptionalHalt::OutOfGas.into());
            }
        }

        let target_account_is_empty = vm.db.get_account(beneficiary)?.is_empty();
        vm.db.observe_balance(to);
        let balance = vm.db.get_account(to)?.info.balance;

        // EIP-7928 (Amsterdam): Two-phase gas check for SELFDESTRUCT.
        // Base cost was checked above before state access; now record BAL
        // tracking, then charge the full cost including NEW_ACCOUNT. This
        // ensures the beneficiary is recorded in BAL even when the full
        // selfdestruct cost (with NEW_ACCOUNT) would cause OOG.
        if vm.env.config.fork >= Fork::Amsterdam {
            // State access: record BAL tracking between the two gas phases.
            // Only the touched addresses (and initial balance) are recorded
            // here; storage slots are NOT. Per EIP-7928 the BAL records a slot
            // read only on an actual `get_storage` access (spec state_tracker
            // `get_storage`), which ethrex already captures on SLOAD/SSTORE via
            // `record_storage_slot_to_bal`. Recording the whole warm access set
            // here would inject prewarmed-but-unread (EIP-2930) slots as reads,
            // diverging the block_access_list_hash from conformant clients.
            if let Some(recorder) = vm.db.bal_recorder.as_mut() {
                recorder.record_touched_address(beneficiary);
                recorder.record_touched_address(to);
                if balance > U256::zero() {
                    recorder.set_initial_balance(to, balance);
                }
            }

            // Phase 2: Charge the full cost (base only for Amsterdam+; NEW_ACCOUNT moved to state gas)
            vm.current_call_frame
                .increase_consumed_gas(gas_cost::selfdestruct(
                    target_account_is_cold,
                    target_account_is_empty,
                    balance,
                    vm.env.config.fork,
                )?)?;

            // EIP-8037 (Amsterdam+): charge state gas for new account creation via SELFDESTRUCT
            if target_account_is_empty && balance > U256::zero() {
                vm.increase_state_gas(vm.state_gas_new_account)?;
            }
        } else {
            vm.current_call_frame
                .increase_consumed_gas(gas_cost::selfdestruct(
                    target_account_is_cold,
                    target_account_is_empty,
                    balance,
                    vm.env.config.fork,
                )?)?;

            // Record beneficiary and destroyed account for BAL per EIP-7928.
            // Storage slots are intentionally not recorded here (see the
            // Amsterdam branch above): reads are captured on actual SLOAD/SSTORE
            // access, never from the warm access-list set.
            if let Some(recorder) = vm.db.bal_recorder.as_mut() {
                recorder.record_touched_address(beneficiary);
                recorder.record_touched_address(to);
                if balance > U256::zero() {
                    recorder.set_initial_balance(to, balance);
                }
            }
        }

        // [EIP-6780] - SELFDESTRUCT only in same transaction from CANCUN
        if vm.env.config.fork >= Fork::Cancun {
            // [EIP-8246] (Amsterdam+): a selfdestruct-to-self moves no ETH (balance is
            // preserved at finalization). Skip the self-transfer so it doesn't fire
            // spurious BAL balance events that overwrite the recorded initial balance.
            // For `to != beneficiary` the transfer still runs (balance moves out).
            if !(vm.env.config.fork >= Fork::Amsterdam && to == beneficiary) {
                vm.transfer(to, beneficiary, balance)?;
            }

            // Selfdestruct is executed in the same transaction as the contract was created
            if vm.substate.is_account_created(&to) {
                // [EIP-8246] (Amsterdam+): balance is NOT burned; nonce/code/storage are cleared
                // at finalization while balance is preserved. Pre-Amsterdam (EIP-6780): Ether is
                // burned when to == beneficiary.
                if vm.env.config.fork < Fork::Amsterdam {
                    vm.get_account_mut(to)?.info.balance = U256::zero();

                    // Record balance change to zero for destroyed account in BAL
                    if let Some(recorder) = vm.db.bal_recorder.as_mut() {
                        recorder.record_balance_change(to, U256::zero());
                    }
                }

                vm.substate.add_selfdestruct(to);
            }

            // EIP-7708 / traceTransfers: emit appropriate log for ETH movement.
            // EIP-8246 (Amsterdam+): no burn log for same-tx selfdestruct-to-self, since
            // the balance is preserved rather than burned, and no consensus log for
            // to == beneficiary (trace mode includes it).
            vm.add_eth_transfer_logs(to, beneficiary, balance);
        } else {
            vm.increase_account_balance(beneficiary, balance)?;
            vm.get_account_mut(to)?.info.balance = U256::zero();

            // Record balance change to zero for destroyed account in BAL
            if let Some(recorder) = vm.db.bal_recorder.as_mut() {
                recorder.record_balance_change(to, U256::zero());
            }

            vm.substate.add_selfdestruct(to);

            // traceTransfers: pre-Cancun selfdestructs move the balance too.
            vm.add_eth_transfer_logs(to, beneficiary, balance);
        }

        vm.tracer.enter(
            CallType::SELFDESTRUCT,
            vm.current_call_frame.to,
            beneficiary,
            balance,
            0,
            &Default::default(),
        )?;
        vm.tracer.exit_early(0, None)?;

        Ok(OpcodeResult::Halt)
    }
}

pub struct OpRevertHandler;
impl OpcodeHandler for OpRevertHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [offset, len] = *vm.current_call_frame.stack.pop()?;
        let (len, offset) = size_offset_to_usize(len, offset)?;

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::exit_opcode(
                calculate_memory_size(offset, len)?,
                vm.current_call_frame.memory.len(),
            )?)?;

        if len != 0 {
            vm.current_call_frame.output =
                vm.current_call_frame
                    .memory
                    .with_range(offset, len, ReturnData::from_slice)?;
        }

        Err(VMError::RevertOpcode)
    }
}

impl<'a> VM<'a> {
    /// Common behavior for CREATE and CREATE2 opcodes
    pub fn generic_create(
        &mut self,
        value: U256,
        code_offset_in_memory: usize,
        code_size_in_memory: usize,
        salt: Option<U256>,
    ) -> Result<OpcodeResult, VMError> {
        // The initcode is copied into a reused buffer, which moves into the child frame's code
        // when the CREATE starts one. On every other exit, an error included, it goes back to
        // the pool here: a buffer dropped instead is never reclaimed by a bump allocator.
        let mut initcode = self.initcode_pool.pop().unwrap_or_default();
        let result = self.create_with_initcode_buffer(
            &mut initcode,
            value,
            code_offset_in_memory,
            code_size_in_memory,
            salt,
        );
        self.pool_initcode(initcode);
        result
    }

    /// [`VM::generic_create`] with `initcode`, a buffer to copy the initcode into. It is taken,
    /// leaving an empty one with no allocation, only when the child frame starts.
    fn create_with_initcode_buffer(
        &mut self,
        initcode: &mut InitcodeBuffer,
        value: U256,
        code_offset_in_memory: usize,
        code_size_in_memory: usize,
        salt: Option<U256>,
    ) -> Result<OpcodeResult, VMError> {
        // [EIP-3860] / [EIP-7954] - Cant exceed init code max size
        let init_code_max = if self.env.config.fork >= Fork::Amsterdam {
            AMSTERDAM_INIT_CODE_MAX_SIZE
        } else {
            INIT_CODE_MAX_SIZE
        };
        if code_size_in_memory > init_code_max && self.env.config.fork >= Fork::Shanghai {
            return Err(ExceptionalHalt::OutOfGas.into());
        }

        let current_call_frame = &mut self.current_call_frame;

        // Pre-Amsterdam: is_static check happens here, before gas reservation
        if self.env.config.fork < Fork::Amsterdam && current_call_frame.is_static {
            return Err(ExceptionalHalt::OpcodeNotAllowedInStaticContext.into());
        }

        current_call_frame.sub_return_data = ReturnData::default();

        // Copy the initcode out of memory, once, into the reused buffer.
        self.current_call_frame.memory.with_range(
            code_offset_in_memory,
            code_size_in_memory,
            |code| initcode.set(code),
        )?;

        // Get account info of deployer
        let deployer = self.current_call_frame.to;
        self.db.observe_nonce(deployer);
        let (deployer_balance, deployer_nonce) = {
            let deployer_account = self.db.get_account(deployer)?;
            (deployer_account.info.balance, deployer_account.info.nonce)
        };
        if deployer_balance < value {
            self.db.observe_balance(deployer);
        } else if !value.is_zero() {
            self.db
                .observe_balance_at_least(deployer, deployer_balance, value);
        }

        // Calculate create address
        let new_address = match salt {
            Some(salt) => calculate_create2_address(deployer, initcode.initcode(), salt)?,
            None => calculate_create_address(deployer, deployer_nonce),
        };

        let call_type = match salt {
            Some(_) => CallType::CREATE2,
            None => CallType::CREATE,
        };

        let new_depth = self
            .current_call_frame
            .depth
            .checked_add(1)
            .ok_or(InternalError::Overflow)?;

        // Validations that push 0 (FAIL) to the stack. Per EELS `generic_create`
        // these run BEFORE the target address is accessed
        // (`accessed_addresses.add` / `is_account_alive`) and BEFORE the
        // NEW_ACCOUNT state-gas charge, so no account is touched and no gas is
        // reserved or charged on this early exit (EELS `push(0); return`).
        // 1. Sender doesn't have enough balance to send value.
        // 2. Depth limit has been reached
        // 3. Sender nonce is max.
        let checks = [
            (deployer_balance < value, "OutOfFund"),
            (new_depth > 1024, "MaxDepth"),
            (deployer_nonce == u64::MAX, "MaxNonce"),
        ];
        for (condition, reason) in checks {
            if condition {
                // Child gas preview for the tracer only; no gas is reserved on this
                // path (mirrors EELS `push(0); return`).
                let preview_gas = gas_cost::max_message_call_gas(&self.current_call_frame)?;
                if self.tracer.active {
                    self.tracer.enter(
                        call_type,
                        deployer,
                        new_address,
                        value,
                        preview_gas,
                        &Bytes::copy_from_slice(initcode.initcode()).into(),
                    )?;
                }
                self.current_call_frame.stack.push(FAIL)?;
                self.tracer.exit_early(0, Some(reason.to_string()))?;
                return Ok(OpcodeResult::Continue);
            }
        }

        // Add new contract to accessed addresses (after early checks pass, per reference)
        self.substate.add_accessed_address(new_address);

        // Record address touch for BAL (after early checks pass per EIP-7928 reference).
        // EELS records the target via `is_account_alive(contract_address)` in
        // `generic_create` BEFORE charging the NEW_ACCOUNT state gas, so the target
        // stays listed as accessed in the BAL even when the state-gas charge OOGs.
        if let Some(recorder) = self.db.bal_recorder.as_mut() {
            recorder.record_touched_address(new_address);
        }

        // EIP-8037 (#3002): read the create target BEFORE charging, mirroring EELS
        // `generic_create` `new_account_charged = not is_account_alive(contract_address)`
        // (evaluated just before `charge_state_gas`). Reading it here also records the
        // target access into `accessed_accounts` for the BAL pure-access checklist.
        // `is_account_alive` == exists && non-empty; a nonexistent target reads as an
        // empty account, so `!is_empty()` is exactly `is_account_alive`.
        let target_alive = !self.get_account_mut(new_address)?.is_empty();

        // EIP-8037 (Amsterdam+): charge the NEW_ACCOUNT state gas only when the
        // target leaf does not yet exist (`new_account_charged = !target_alive`).
        // Charging conditionally — rather than the previous charge-then-refund —
        // keeps `gas_left` untouched for an alive/colliding target, so the child-gas
        // split below matches EELS on a spilling reservoir (EELS never charges, hence
        // never spills, for an alive target). The charge follows the target read and
        // the BAL record, so an OOG here still leaves the target in the access set,
        // and — since it precedes the child-gas reservation below — its spill into
        // `gas_left` is reflected by `max_message_call_gas`.
        if self.env.config.fork >= Fork::Amsterdam && !target_alive {
            self.increase_state_gas(self.state_gas_new_account)?;
        }

        // Reserve gas for subcall (EELS `max_message_call_gas` after `charge_state_gas`).
        let gas_limit = gas_cost::max_message_call_gas(&self.current_call_frame)?;
        self.current_call_frame.increase_consumed_gas(gas_limit)?;

        // Log CREATE in tracer (success path) with the reserved child gas.
        if self.tracer.active {
            self.tracer.enter(
                call_type,
                deployer,
                new_address,
                value,
                gas_limit,
                &Bytes::copy_from_slice(initcode.initcode()).into(),
            )?;
        }

        // Increment sender nonce (irreversible change)
        self.increment_account_nonce(deployer)?;

        // Deployment will fail (consuming all gas) if the contract already exists.
        let new_account = self.get_account_mut(new_address)?;
        if new_account.create_would_collide() {
            // Per EELS: on collision, regular gas stays consumed (not returned).
            // The NEW_ACCOUNT state gas is refunded only if it was charged (target
            // not alive) — EELS `if new_account_charged: credit_state_gas_refund`.
            if self.env.config.fork >= Fork::Amsterdam && !target_alive {
                self.credit_state_gas_refund(self.state_gas_new_account)?;
            }
            self.current_call_frame.stack.push(FAIL)?;
            self.tracer
                .exit_early(gas_limit, Some("CreateAccExists".to_string()))?;
            return Ok(OpcodeResult::Continue);
        }

        // Create BAL checkpoint before entering create call for potential revert per EIP-7928
        let bal_checkpoint = self.db.bal_recorder.as_ref().map(|r| r.checkpoint());

        let mut stack = self.stack_pool.pop().unwrap_or_default();
        stack.clear();

        let next_memory = self.current_call_frame.memory.next_memory();

        let mut new_call_frame = CallFrame::new(
            deployer,
            new_address,
            new_address,
            Code::from_initcode_buffer(mem::take(initcode)),
            value,
            CallData::default(),
            false,
            gas_limit,
            new_depth,
            true,
            true,
            0,
            0,
            stack,
            next_memory,
        );
        // Store BAL checkpoint in the call frame's backup for restoration on revert
        new_call_frame.journal_checkpoint = self.state_journal.checkpoint(bal_checkpoint);
        // Snapshot AFTER the CREATE account state-gas charge has landed in
        // `vm.state_gas_used`, so the revert restore in `handle_return_create`
        // keeps the parent's pre-CREATE intrinsic without re-refunding it.
        new_call_frame.state_gas_used_at_entry = self.state_gas_used;
        new_call_frame.frame_context_checkpoint = self
            .frame_tx_context
            .as_ref()
            .map(FrameTxContext::checkpoint);
        // EIP-8037 (#3002): thread the pre-mutation target-alive flag to the
        // success arm of `handle_return_create`.
        new_call_frame.target_alive = target_alive;

        self.add_callframe(new_call_frame);

        // Changes that revert in case the Create fails.
        self.increment_account_nonce(new_address)?; // 0 -> 1
        self.transfer(deployer, new_address, value)?;

        self.substate.push_backup();
        self.substate.add_created_account(new_address); // Mostly for SELFDESTRUCT during initcode.

        // EIP-7708 / traceTransfers: emit transfer log for nonzero-value CREATE/CREATE2
        // Must be after push_backup() so the log reverts if the child context reverts
        self.add_eth_transfer_logs(deployer, new_address, value);

        Ok(OpcodeResult::Continue)
    }

    /// Static gas prelude for CALL/CALLCODE/DELEGATECALL/STATICCALL: compute
    /// `(new_memory_size, address_was_cold, static_cost)` and `check_gas` it
    /// before any state read, mirroring EELS' `# check static gas before state
    /// access`. `value_cost` is the per-opcode positive-value cost (0 when
    /// none).
    fn check_call_static_gas(
        &mut self,
        args_offset: usize,
        args_len: usize,
        return_offset: usize,
        return_len: usize,
        address: Address,
        value_cost: u64,
    ) -> Result<(u64, bool, u64), VMError> {
        // `size_offset_to_usize` already enforces the host-independent `<= u32::MAX` operand cap
        // (`VeryLargeNumber`) on both 32-bit and 64-bit hosts; compute rounded memory size and
        // expansion cost in host-independent `u64` and keep the target size in `u64` until after
        // all EVM gas checks (including EIP-7702 delegation surcharge and call-to-empty-account
        // gas) so 32-bit and 64-bit hosts agree on every OOG and cold witness observation when
        // `offset + len > u32::MAX`.
        let args_offset_u64 =
            u64::try_from(args_offset).map_err(|_| InternalError::TypeConversion)?;
        let args_len_u64 = u64::try_from(args_len).map_err(|_| InternalError::TypeConversion)?;
        let return_offset_u64 =
            u64::try_from(return_offset).map_err(|_| InternalError::TypeConversion)?;
        let return_len_u64 =
            u64::try_from(return_len).map_err(|_| InternalError::TypeConversion)?;
        let new_memory_size_u64 =
            memory::calculate_memory_size_u64(args_offset_u64, args_len_u64)?.max(
                memory::calculate_memory_size_u64(return_offset_u64, return_len_u64)?,
            );
        let address_was_cold = !self.substate.is_address_accessed(&address);
        let current_memory_size_u64 = u64::try_from(self.current_call_frame.memory.len())
            .map_err(|_| InternalError::TypeConversion)?;
        let memory_expansion_cost =
            memory::expansion_cost_u64(new_memory_size_u64, current_memory_size_u64)?;
        let access_gas_cost = if address_was_cold {
            gas_cost::cold_account_access_cost(self.env.config.fork)
        } else {
            gas_cost::WARM_ADDRESS_ACCESS_COST
        };
        let static_cost = memory_expansion_cost
            .checked_add(access_gas_cost)
            .ok_or(ExceptionalHalt::OutOfGas)?
            .checked_add(value_cost)
            .ok_or(ExceptionalHalt::OutOfGas)?;
        if let Err(err) = self.current_call_frame.check_gas(static_cost) {
            if address_was_cold {
                self.db.observe_cold_check(address);
            }
            return Err(err.into());
        }
        Ok((new_memory_size_u64, address_was_cold, static_cost))
    }

    /// This (should) be the only function where gas is used as a
    /// U256. This is because we have to use the values that are
    /// pushed to the stack.
    ///
    /// `callcode_target` is `Some` only when the caller is [`OpCallCodeHandler`], and
    /// carries the raw address CALLCODE was given. The call kind cannot be inferred from
    /// the other arguments: `to == msg_sender && code_address != to` also holds for a CALL
    /// to a 7702-delegated self, and fails to hold for a CALLCODE whose target delegates.
    /// Only the traceTransfers log reads it; see [`VM::add_call_eth_transfer_logs`].
    ///
    // Force inline, due to lot of arguments, inlining must be forced, and it is actually beneficial
    // because passing so much data is costly. Verified with samply.
    #[expect(
        clippy::too_many_arguments,
        reason = "inlined for performance, many args needed"
    )]
    #[inline(always)]
    pub fn generic_call(
        &mut self,
        gas_limit: u64,
        value: U256,
        msg_sender: Address,
        to: Address,
        code_address: Address,
        should_transfer_value: bool,
        is_static: bool,
        calldata: CallData,
        ret_offset: usize,
        ret_size: usize,
        bytecode: Option<Code>,
        is_delegation_7702: bool,
        new_account_charged: bool,
        callcode_target: Option<Address>,
    ) -> Result<OpcodeResult, VMError> {
        let is_precompile = !is_delegation_7702 && self.address_is_precompile(&code_address);
        self.generic_call_inner(
            gas_limit,
            value,
            msg_sender,
            to,
            code_address,
            should_transfer_value,
            is_static,
            calldata,
            ret_offset,
            ret_size,
            bytecode,
            is_precompile,
            is_delegation_7702,
            new_account_charged,
            callcode_target,
            false,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "inlined for performance, many args needed"
    )]
    #[inline(always)]
    fn generic_call_inner(
        &mut self,
        gas_limit: u64,
        value: U256,
        msg_sender: Address,
        to: Address,
        code_address: Address,
        should_transfer_value: bool,
        is_static: bool,
        calldata: CallData,
        ret_offset: usize,
        ret_size: usize,
        bytecode: Option<Code>,
        is_precompile: bool,
        is_delegation_7702: bool,
        new_account_charged: bool,
        callcode_target: Option<Address>,
        keeps_construction: bool,
    ) -> Result<OpcodeResult, VMError> {
        self.current_call_frame.sub_return_data.clear();

        // Validate sender has enough value
        if should_transfer_value && !value.is_zero() {
            let sender_balance = self.db.get_account(msg_sender)?.info.balance;
            if sender_balance < value {
                self.db.observe_balance(msg_sender);
                // EIP-8037: no account is created, refund the new-account state gas.
                self.refund_new_account_state_gas(new_account_charged)?;
                self.early_revert_message_call(gas_limit, "OutOfFund")?;
                return Ok(OpcodeResult::Continue);
            }
            self.db
                .observe_balance_at_least(msg_sender, sender_balance, value);
        }

        // Validate max depth has not been reached yet.
        let new_depth = self
            .current_call_frame
            .depth
            .checked_add(1)
            .ok_or(InternalError::Overflow)?;
        if new_depth > 1024 {
            self.refund_new_account_state_gas(new_account_charged)?;
            self.early_revert_message_call(gas_limit, "MaxDepth")?;
            return Ok(OpcodeResult::Continue);
        }

        // EIP-8141: a protocol verifier is claim-only. A message call to one halts in
        // the called context: the callee consumes the gas forwarded to it, nothing
        // is transferred, and the instruction pushes 0. A call to an account that
        // delegates to one is not a call to it, and executes nothing.
        if !is_delegation_7702
            && self.env.config.fork >= Fork::Hegota
            && ethrex_common::types::is_protocol_verifier(&code_address)
        {
            if let Some(recorder) = self.db.bal_recorder.as_mut() {
                recorder.record_touched_address(code_address);
            }
            self.refund_new_account_state_gas(new_account_charged)?;
            self.current_call_frame.stack.push(FAIL)?;
            return Ok(OpcodeResult::Continue);
        }

        if is_precompile {
            self.execute_precompile_call_inner(
                gas_limit,
                value,
                msg_sender,
                to,
                code_address,
                should_transfer_value,
                calldata,
                ret_offset,
                ret_size,
                new_account_charged,
                callcode_target,
            )?;
        } else if bytecode.as_ref().is_none_or(Code::is_empty)
            && ((!should_transfer_value && value.is_zero())
                || (should_transfer_value && code_address == to && callcode_target.is_none()))
            && !self.tracer.active
            && !self.opcode_tracer.active
            && !self.validation_observer.active
        {
            // Narrow frame elision: a call to empty non-precompile bytecode immediately executes
            // STOP with 0 gas used and empty return data, skipping CallFrame allocation, stack/
            // memory plumbing, journal/substate checkpoints, and interpreter re-entry.
            // Covers zero-value calls and direct positive-value ETH transfers (`CALL` to a
            // non-delegated empty EOA, where `sender_balance >= value` was already checked above).
            let returned_gas = i64::try_from(gas_limit).map_err(|_| InternalError::Overflow)?;
            let new_gas_remaining = self
                .current_call_frame
                .gas_remaining
                .checked_add(returned_gas)
                .ok_or(InternalError::Overflow)?;
            if self.current_call_frame.stack.len() >= crate::constants::STACK_LIMIT {
                return Err(ExceptionalHalt::StackOverflow.into());
            }
            if should_transfer_value && !value.is_zero() {
                self.elide_value_transfer_call(msg_sender, to, callcode_target, value)?;
            }
            self.current_call_frame.gas_remaining = new_gas_remaining;
            self.current_call_frame.stack.push(SUCCESS)?;
            if self.env.config.fork >= Fork::Amsterdam {
                self.repay_state_gas_spill()?;
            }
        } else {
            // Create BAL checkpoint before entering nested call for potential revert per EIP-7928.
            // Static calls outside EIP-8141 frame txs with no nonzero value transfer cannot mutate
            // state (only BAL reads/touches, which `restore` preserves anyway), so skip capturing
            // a BAL write checkpoint there.
            let has_value_transfer = should_transfer_value && !value.is_zero();
            let bal_checkpoint = if let Some(recorder) = self.db.bal_recorder.as_ref() {
                if is_static && self.frame_tx_context.is_none() && !has_value_transfer {
                    None
                } else {
                    Some(recorder.checkpoint())
                }
            } else {
                None
            };

            let mut stack = self.stack_pool.pop().unwrap_or_default();
            stack.clear();

            let next_memory = self.current_call_frame.memory.next_memory();

            let mut new_call_frame = CallFrame::new(
                msg_sender,
                to,
                code_address,
                bytecode.unwrap_or_default(),
                value,
                calldata,
                is_static,
                gas_limit,
                new_depth,
                should_transfer_value,
                false,
                ret_offset,
                ret_size,
                stack,
                next_memory,
            );
            // Store BAL checkpoint in the call frame's backup for restoration on revert
            new_call_frame.journal_checkpoint = self.state_journal.checkpoint(bal_checkpoint);
            new_call_frame.state_gas_used_at_entry = self.state_gas_used;
            new_call_frame.new_account_state_gas_charged = new_account_charged;
            new_call_frame.frame_context_checkpoint = self
                .frame_tx_context
                .as_ref()
                .map(FrameTxContext::checkpoint);
            // EIP-7851: `DELEGATECALL` and `CALLCODE` keep executing as the account
            // being created, so they keep its construction context.
            new_call_frame.is_creating_authority =
                keeps_construction && self.current_call_frame.is_creating_authority;

            self.add_callframe(new_call_frame);

            // Transfer value from caller to callee.
            if has_value_transfer {
                self.transfer(msg_sender, to, value)?;
            }

            self.substate.push_backup();

            // EIP-7708 / traceTransfers: emit transfer logs for a nonzero-value call.
            // Must be after push_backup() so they revert if the child context reverts.
            if has_value_transfer {
                self.add_call_eth_transfer_logs(msg_sender, to, callcode_target, value);
            }
        }

        Ok(OpcodeResult::Continue)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "outlined precompile cold path matching generic_call_inner args"
    )]
    #[cold]
    #[inline(never)]
    fn execute_precompile_call_inner(
        &mut self,
        gas_limit: u64,
        value: U256,
        msg_sender: Address,
        to: Address,
        code_address: Address,
        should_transfer_value: bool,
        calldata: CallData,
        ret_offset: usize,
        ret_size: usize,
        new_account_charged: bool,
        callcode_target: Option<Address>,
    ) -> Result<(), VMError> {
        // Record precompile address touch for BAL per EIP-7928
        if let Some(recorder) = self.db.bal_recorder.as_mut() {
            recorder.record_touched_address(code_address);
        }

        struct PrecompileCallUnwindGuard<'a, 'b> {
            vm: &'a mut VM<'b>,
            gas_limit: u64,
            saved_gas_remaining: i64,
            new_account_charged: bool,
            state_gas_refunded: bool,
            transfer_checkpoint: Option<crate::call_frame::StateJournalCheckpoint>,
            saved_logs_len: Option<usize>,
            saved_tracer_checkpoint: Option<crate::tracing::CallTracerCheckpoint>,
            tracer_exited: bool,
            aborted_err: Option<VMError>,
            completed: bool,
        }
        impl PrecompileCallUnwindGuard<'_, '_> {
            fn rollback_inner(&mut self) -> Result<(), VMError> {
                let rollback_res = if let Some(cp) = self.transfer_checkpoint.take() {
                    self.vm.state_journal.rollback(cp, self.vm.db)
                } else {
                    Ok(())
                };
                if let Some(logs_len) = self.saved_logs_len.take() {
                    self.vm.substate.truncate_logs(logs_len);
                }
                if let Some(tracer_cp) = self.saved_tracer_checkpoint.take() {
                    self.vm.tracer.rollback(tracer_cp);
                }
                // Only reset `gas_remaining` if `refund_new_account_state_gas` has not
                // already credited an Amsterdam state-gas spill refund back to it.
                if !self.state_gas_refunded {
                    self.vm.current_call_frame.gas_remaining = self.saved_gas_remaining;
                }
                self.vm
                    .current_call_frame
                    .memory
                    .refresh_cached_base_no_alloc();
                // Complete the aborted precompile CALL as a failed sub-call on BOTH panic
                // unwind and early `Err` return (e.g. active-borrow refresh failure or
                // settlement error) so inspecting or resuming the VM always sees a balanced
                // stack, state, gas, logs, and call tracer.
                self.vm.current_call_frame.sub_return_data.clear();
                let _ = self.vm.current_call_frame.stack.push(FAIL);
                let refund_res = if !self.state_gas_refunded {
                    self.vm
                        .refund_new_account_state_gas(self.new_account_charged)
                } else {
                    Ok(())
                };
                // Check `aborted_err` BEFORE `take()` so an unrelated outer panic unwind
                // cannot misclassify a normal `Err` return as `"precompile panic"`.
                let had_aborted_err = self.aborted_err.is_some();
                // Only exit a child call-tracer context (depth > 1) if `exit_context` has not
                // already completed; a direct `generic_call` caller that did not push a child
                // frame via `tracer.enter` must not have the root transaction trace finalized
                // as a child failure.
                if !self.tracer_exited && self.vm.tracer.active && self.vm.tracer.depth() > 1 {
                    let err = self.aborted_err.take().unwrap_or_else(|| {
                        VMError::from(InternalError::Custom("precompile panic".to_string()))
                    });
                    let aborted = ContextResult {
                        result: TxResult::Revert(err),
                        gas_used: self.gas_limit,
                        gas_spent: self.gas_limit,
                        output: ReturnData::default(),
                    };
                    let _ = self.vm.tracer.exit_context(&aborted, false);
                }
                if !had_aborted_err && std::thread::panicking() {
                    // On panic unwind `run_dispatch::trace_post_step` will not run, so consume
                    // `last_opcode_gas_cost` and finalize the CALL step here (never leaking the
                    // CALL override onto a subsequent resumed opcode). On non-panicking `Err`,
                    // `trace_post_step` runs immediately afterward with the real error string.
                    let cost = self
                        .vm
                        .opcode_tracer
                        .last_opcode_gas_cost
                        .take()
                        .unwrap_or(0);
                    self.vm.opcode_tracer.finalize_step(
                        cost,
                        self.vm.substate.refunded_gas,
                        Some("precompile panic"),
                    );
                }
                rollback_res.and(refund_res)
            }
        }
        impl Drop for PrecompileCallUnwindGuard<'_, '_> {
            fn drop(&mut self) {
                if !self.completed {
                    let _ = self.rollback_inner();
                }
            }
        }
        let mut gas_remaining = gas_limit;
        let saved_gas_remaining = self.current_call_frame.gas_remaining;
        let mut guard = PrecompileCallUnwindGuard {
            vm: self,
            gas_limit,
            saved_gas_remaining,
            new_account_charged,
            state_gas_refunded: false,
            transfer_checkpoint: None,
            saved_logs_len: None,
            saved_tracer_checkpoint: None,
            tracer_exited: false,
            aborted_err: None,
            completed: false,
        };

        let settle_res: Result<(), VMError> = (|| {
            // The precompile reads the arguments in place in the caller's memory.
            let input = guard.vm.ecrecover_input(code_address, &calldata)?;
            let ctx_result = guard.vm.execute_precompile_exclusive(
                code_address,
                calldata,
                gas_limit,
                &mut gas_remaining,
            )?;
            // EIP-8151: `ecrecover` rejects a signer whose account holds code, unless
            // the account vouches for the signature.
            let mut ctx_result = guard.vm.check_ecrecover_signer_code(
                code_address,
                input,
                ctx_result,
                gas_limit,
                &mut gas_remaining,
            )?;
            // Repair backing memory (and drop any unused tail appended past `current_base +
            // len` via a retained clone's `next_memory()`) in case a custom `Crypto` or
            // `StatelessValidator` callback mutated the shared buffer.
            guard.vm.current_call_frame.memory.refresh_cached_base()?;

            // Pre-validate all fallible arithmetic, stack capacity, and return-buffer host
            // capacity BEFORE mutating caller memory, stack, or balance state so the final
            // commit phase after `tracer.exit_context` cannot fail on capacity or bounds and
            // an aborted direct `generic_call` never leaves memory expanded.
            #[expect(clippy::as_conversions, reason = "remaining gas conversion")]
            let success_gas_remaining = if ctx_result.is_success() {
                let refund = gas_limit
                    .checked_sub(ctx_result.gas_used)
                    .ok_or(InternalError::Underflow)?;
                Some(
                    (guard.vm.current_call_frame.gas_remaining as u64)
                        .checked_add(refund)
                        .ok_or(InternalError::Overflow)? as i64,
                )
            } else {
                None
            };
            if guard.vm.current_call_frame.stack.len() >= crate::constants::STACK_LIMIT {
                return Err(ExceptionalHalt::StackOverflow.into());
            }
            let ret_copy_len = ctx_result.output.len().min(ret_size);
            if ret_copy_len > 0 {
                let ret_end = ret_offset
                    .checked_add(ret_copy_len)
                    .ok_or(ExceptionalHalt::OutOfBounds)?;
                let ret_end_u64 =
                    u64::try_from(ret_end).map_err(|_| InternalError::TypeConversion)?;
                let _ = guard
                    .vm
                    .current_call_frame
                    .memory
                    .check_host_capacity(ret_end_u64)?;
            }

            // Transfer value BEFORE pushing `SUCCESS` onto the stack or writing return bytes,
            // recording a journal checkpoint so any partial sender debit rolls back cleanly if
            // the transfer or a later fallible settlement step fails.
            let has_value_transfer = should_transfer_value && !value.is_zero();
            if has_value_transfer && ctx_result.is_success() {
                guard.transfer_checkpoint = Some(
                    guard
                        .vm
                        .state_journal
                        .checkpoint(guard.vm.db.bal_recorder.as_ref().map(|r| r.checkpoint())),
                );
                guard.vm.transfer(msg_sender, to, value)?;
                // Re-verify memory borrow/base pointer and return-buffer host capacity
                // AFTER `transfer` (which may invoke a DB callback) so `store_data` in
                // the final commit phase after `tracer.exit_context` has zero intervening
                // host callbacks.
                guard.vm.current_call_frame.memory.refresh_cached_base()?;
                if ret_copy_len > 0 {
                    let ret_end = ret_offset
                        .checked_add(ret_copy_len)
                        .ok_or(ExceptionalHalt::OutOfBounds)?;
                    let ret_end_u64 =
                        u64::try_from(ret_end).map_err(|_| InternalError::TypeConversion)?;
                    let _ = guard
                        .vm
                        .current_call_frame
                        .memory
                        .check_host_capacity(ret_end_u64)?;
                }
            }

            // EIP-8037: a failed precompile call transfers no value, so no account is
            // created — refund the new-account state gas (EELS `generic_call`
            // `credit_state_gas_refund(NEW_ACCOUNT)` on child error).
            if new_account_charged && !ctx_result.is_success() {
                guard.vm.refund_new_account_state_gas(true)?;
                guard.state_gas_refunded = true;
            }

            // EIP-7708 / traceTransfers: emit transfer logs before `tracer.exit_context`,
            // checkpointing substate logs + tracer so rollback undoes them if `exit_context`
            // fails.
            if has_value_transfer && ctx_result.is_success() {
                guard.saved_logs_len = Some(guard.vm.substate.total_logs_len());
                guard.saved_tracer_checkpoint = Some(guard.vm.tracer.checkpoint());
                guard
                    .vm
                    .add_call_eth_transfer_logs(msg_sender, to, callcode_target, value);
            }

            // Final fallible settlement step: exit the call tracer before writing return bytes
            // or pushing the result onto the caller's stack. Once this succeeds, clear
            // `saved_tracer_checkpoint` and mark `tracer_exited` so rollback can never apply
            // the popped child's checkpoint counts to its parent frame.
            guard.vm.tracer.exit_context(&ctx_result, false)?;
            guard.saved_tracer_checkpoint = None;
            guard.tracer_exited = true;

            // --- Infallible commit phase ---
            if ret_copy_len > 0 {
                let ret_slice = ctx_result
                    .output
                    .get(..ret_copy_len)
                    .ok_or(ExceptionalHalt::OutOfBounds)?;
                guard
                    .vm
                    .current_call_frame
                    .memory
                    .store_data(ret_offset, ret_slice)?;
            }
            // Only update `gas_remaining` on success; on failure, preserve any Amsterdam
            // state-gas spill credit applied by `refund_new_account_state_gas(true)` above.
            if let Some(updated_gas) = success_gas_remaining {
                guard.vm.current_call_frame.gas_remaining = updated_gas;
            }
            guard.vm.current_call_frame.sub_return_data = std::mem::take(&mut ctx_result.output);
            guard
                .vm
                .current_call_frame
                .stack
                .push(match &ctx_result.result {
                    TxResult::Success => SUCCESS,
                    TxResult::Revert(_) => FAIL,
                })?;
            Ok(())
        })();

        match settle_res {
            Ok(()) => {
                if let Some(cp) = guard.transfer_checkpoint.take() {
                    guard.vm.state_journal.commit_bal_checkpoint(cp);
                }
                guard.completed = true;
                Ok(())
            }
            Err(err) => {
                // Run rollback explicitly on ordinary `Err` returns so a failed transfer
                // rollback is propagated rather than silently discarded by `Drop`.
                guard.aborted_err = Some(err.clone());
                let rollback_res = guard.rollback_inner();
                guard.completed = true;
                rollback_res?;
                Err(err)
            }
        }
    }

    #[inline(never)]
    fn elide_value_transfer_call(
        &mut self,
        msg_sender: Address,
        to: Address,
        callcode_target: Option<Address>,
        value: U256,
    ) -> Result<(), VMError> {
        let transfer_cp = self
            .state_journal
            .checkpoint(self.db.bal_recorder.as_ref().map(|r| r.checkpoint()));
        if let Err(err) = self.transfer(msg_sender, to, value) {
            let _ = self.state_journal.rollback(transfer_cp, self.db);
            return Err(err.into());
        }
        self.state_journal.commit_bal_checkpoint(transfer_cp);
        self.add_call_eth_transfer_logs(msg_sender, to, callcode_target, value);
        Ok(())
    }

    /// Pop backup from stack and restore substate and cache if transaction reverted.
    ///
    /// `consume_backup` lets the caller move the frame's backup out (no clone) on the
    /// revert path when nothing reads it afterward; see [`VM::restore_cache_state_consuming`].
    /// The top-level call passes `true` for normal L1 execution and `false` when a
    /// `BackupHook` is installed (L2 / stateless), since that hook reads the backup in
    /// `finalize_execution` (gated on `VM::preserve_top_level_backup`).
    #[inline]
    pub fn handle_state_backup(
        &mut self,
        ctx_result: &ContextResult,
        consume_backup: bool,
    ) -> Result<(), VMError> {
        if ctx_result.is_success() {
            self.substate.commit_backup();
            if consume_backup {
                self.state_journal
                    .commit_bal_checkpoint(self.current_call_frame.journal_checkpoint);
            }
        } else {
            if self.substate.backup_depth() > 0 {
                self.revert_substate_backup();
            } else if let Some(saved_refund) = self.root_revert_refunded_gas {
                self.substate.refunded_gas = saved_refund;
                self.substate.clear_selfdestruct_set();
            }
            if consume_backup {
                self.restore_cache_state_consuming()?;
            } else {
                self.restore_cache_state()?;
            }
        }

        Ok(())
    }

    /// Handles case in which callframe was initiated by another callframe (with CALL or CREATE family opcodes)
    ///
    /// Returns the pc increment.
    pub fn handle_return(&mut self, ctx_result: &mut ContextResult) -> Result<(), VMError> {
        // The frame is popped immediately below and its backup is not read again on
        // the revert path, so move it out instead of cloning.
        self.handle_state_backup(ctx_result, true)?;
        let executed_call_frame = self.pop_call_frame()?;

        // Here happens the interaction between child (executed) and parent (caller) callframe.
        if executed_call_frame.is_create {
            self.handle_return_create(executed_call_frame, ctx_result)?;
        } else {
            self.handle_return_call(executed_call_frame, ctx_result)?;
        }

        Ok(())
    }

    #[expect(clippy::as_conversions, reason = "remaining gas conversion")]
    pub fn handle_return_call(
        &mut self,
        executed_call_frame: CallFrame,
        ctx_result: &mut ContextResult,
    ) -> Result<(), VMError> {
        let CallFrame {
            gas_limit,
            ret_offset,
            ret_size,
            memory: old_callframe_memory,
            frame_state_gas_spilled: child_frame_state_gas_spilled,
            stack,
            new_account_state_gas_charged,
            ..
        } = executed_call_frame;

        let parent_call_frame = &mut self.current_call_frame;

        // Return gas left from subcontext; always truncate the child tail on error exits so
        // stale child bytes cannot remain visible in the shared backing buffer.
        let Some(child_unused_gas) = gas_limit.checked_sub(ctx_result.gas_used) else {
            old_callframe_memory.truncate_to_base();
            return Err(InternalError::Underflow.into());
        };
        let Some(new_gas_remaining) = parent_call_frame
            .gas_remaining
            .checked_add(child_unused_gas as i64)
        else {
            old_callframe_memory.truncate_to_base();
            return Err(InternalError::Overflow.into());
        };
        parent_call_frame.gas_remaining = new_gas_remaining;

        // Truncate child memory tail and copy return data into parent memory in one borrow.
        let ret_copy_len = ctx_result.output.len().min(ret_size);
        let ret_slice = if ret_copy_len > 0 {
            ctx_result
                .output
                .get(..ret_copy_len)
                .ok_or(ExceptionalHalt::OutOfBounds)?
        } else {
            &[]
        };
        parent_call_frame.memory.restore_after_child_return(
            &old_callframe_memory,
            ret_offset,
            ret_slice,
        )?;

        parent_call_frame.sub_return_data = if self.tracer.active {
            ctx_result.output.clone()
        } else {
            std::mem::take(&mut ctx_result.output)
        };

        // What to do, depending on TxResult
        match &ctx_result.result {
            TxResult::Success => {
                self.current_call_frame.stack.push_u64(1)?;
                // With the flat `StateJournal`, child writes already sit on the journal tail
                // after the parent's checkpoint, so success commit is an O(1) no-op.
                // EIP-8037: on success, child's state_gas_used is already
                // accumulated into the VM-level field (signed sum handles refunds).
                // No pending flush needed — credits were applied inline.
                // Propagate the child's per-frame spill to the parent so a later
                // parent revert/halt refills it LIFO (EELS `incorporate_child_on_success`).
                self.current_call_frame.frame_state_gas_spilled = self
                    .current_call_frame
                    .frame_state_gas_spilled
                    .checked_add(child_frame_state_gas_spilled)
                    .ok_or(InternalError::Overflow)?;
                // EIP-8037 (execution-specs#3478): with the child's gas merged in, the
                // reservoir repays whatever spill is still outstanding in this frame —
                // EELS calls `repay_state_gas_spill` here, on the success arm only.
                if self.env.config.fork >= Fork::Amsterdam {
                    self.repay_state_gas_spill()?;
                }
            }
            TxResult::Revert(_) => {
                // EIP-8037: the child already self-refilled its execution state gas via
                // `refill_frame_state_gas` in `handle_opcode_error`. The parent-charged
                // new-account state gas (value transfer to an empty account) is separate
                // and refunded here on child failure, mirroring EELS `generic_call`
                // `credit_state_gas_refund(NEW_ACCOUNT)`.
                self.refund_new_account_state_gas(new_account_state_gas_charged)?;
                self.current_call_frame.stack.push_zero()?;
            }
        };

        self.tracer.exit_context(ctx_result, false)?;

        let mut stack = stack;
        stack.clear();
        self.stack_pool.push(stack);

        Ok(())
    }

    #[expect(clippy::as_conversions, reason = "remaining gas conversion")]
    pub fn handle_return_create(
        &mut self,
        executed_call_frame: CallFrame,
        ctx_result: &mut ContextResult,
    ) -> Result<(), VMError> {
        let CallFrame {
            gas_limit,
            to,
            memory: old_callframe_memory,
            frame_state_gas_spilled: child_frame_state_gas_spilled,
            target_alive,
            stack,
            bytecode,
            ..
        } = executed_call_frame;

        old_callframe_memory.truncate_to_base();

        // Return unused gas
        let unused_gas = gas_limit
            .checked_sub(ctx_result.gas_used)
            .ok_or(InternalError::Underflow)?;
        self.current_call_frame.gas_remaining = self
            .current_call_frame
            .gas_remaining
            .checked_add(unused_gas as i64)
            .ok_or(InternalError::Overflow)?;

        // What to do, depending on TxResult
        match &ctx_result.result {
            TxResult::Success => {
                self.current_call_frame.stack.push(address_to_word(to))?;
                // With the flat `StateJournal`, child writes already sit on the journal tail
                // after the parent's checkpoint, so success commit is an O(1) no-op.
                // EIP-8037: on success, child's state_gas_used is already
                // accumulated into the VM-level field (signed sum handles refunds).
                // No pending flush needed — credits were applied inline.
                // Propagate the child's per-frame spill to the parent so a later
                // parent revert/halt refills it LIFO (EELS `incorporate_child_on_success`).
                self.current_call_frame.frame_state_gas_spilled = self
                    .current_call_frame
                    .frame_state_gas_spilled
                    .checked_add(child_frame_state_gas_spilled)
                    .ok_or(InternalError::Overflow)?;
                // EIP-8037 (execution-specs#3478): with the child's gas merged in, the
                // reservoir repays whatever spill is still outstanding in this frame —
                // EELS calls `repay_state_gas_spill` here, on the success arm only.
                if self.env.config.fork >= Fork::Amsterdam {
                    self.repay_state_gas_spill()?;
                }
                // EIP-8037 (#3002): the parent charged the NEW_ACCOUNT state gas only
                // when the target was NOT alive (`new_account_charged = !target_alive`),
                // exactly as EELS `generic_create`. On child success EELS does not
                // refund it (`incorporate_child_on_success` keeps the charge — a new
                // account leaf was created), and when the target was alive nothing was
                // charged, so there is nothing to refund here in either case.
            }
            TxResult::Revert(err) => {
                // EIP-8037: the child already self-refilled its state gas via
                // `refill_frame_state_gas` in `handle_opcode_error`, so no parent-side
                // state-gas reabsorption is needed here.

                // EIP-8037: CREATE's account state gas was charged in the parent
                // before the child frame began ONLY when the target was not alive
                // (`new_account_charged = !target_alive`). On child error EELS refunds
                // it only in that case: `if new_account_charged: credit_state_gas_refund`.
                if self.env.config.fork >= Fork::Amsterdam && !target_alive {
                    self.credit_state_gas_refund(self.state_gas_new_account)?;
                }

                // Return data is only propagated on REVERT opcode, not on ExceptionalHalt.
                if err.is_revert_opcode() {
                    self.current_call_frame.sub_return_data = if self.tracer.active {
                        ctx_result.output.clone()
                    } else {
                        std::mem::take(&mut ctx_result.output)
                    };
                }

                self.current_call_frame.stack.push(FAIL)?;
            }
        };

        self.tracer.exit_context(ctx_result, false)?;

        let mut stack = stack;
        stack.clear();
        self.stack_pool.push(stack);
        self.recycle_initcode(bytecode);

        Ok(())
    }

    /// Returns a finished CREATE frame's initcode buffers to the pool, except those something
    /// still references.
    fn recycle_initcode(&mut self, code: Code) {
        self.pool_initcode(code.into_initcode_buffer());
    }

    /// Keeps `buffer` for the next CREATE, emptied, so no CREATE can build another one's
    /// initcode from the pool. A buffer holding no allocation is not worth keeping.
    fn pool_initcode(&mut self, mut buffer: InitcodeBuffer) {
        if buffer.is_allocated() {
            buffer.clear();
            self.initcode_pool.push(buffer);
        }
    }

    #[expect(clippy::as_conversions, reason = "remaining gas conversion")]
    fn early_revert_message_call(&mut self, gas_limit: u64, reason: &str) -> Result<(), VMError> {
        let callframe = &mut self.current_call_frame;

        // Return gas_limit to callframe.
        callframe.gas_remaining = callframe
            .gas_remaining
            .checked_add(gas_limit as i64)
            .ok_or(InternalError::Overflow)?;
        callframe.stack.push_zero()?; // It's the same as revert for CREATE

        if self.tracer.active {
            self.tracer.exit_early(0, Some(reason.to_owned()))?;
        }
        Ok(())
    }
}
