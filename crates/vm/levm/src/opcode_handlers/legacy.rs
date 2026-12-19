//! Opcode handlers for the forks before the Merge.
//!
//! Only the opcode tables of those forks hold these handlers (see
//! `VM::build_opcode_table`), so nothing here runs, or costs anything, for a block from
//! the Merge on. Each handler implements the rules of every fork whose table holds it,
//! and branches on the fork where they differ.

use crate::{
    errors::{ExceptionalHalt, InternalError, OpcodeResult, VMError},
    gas_cost::{self, COLD_ADDRESS_ACCESS_COST, SELFDESTRUCT_REFUND, SSTORE_STIPEND},
    memory::{self, calculate_memory_size},
    opcode_handlers::{OpcodeHandler, arithmetic::wrapping_pow},
    utils::{size_offset_to_usize, u256_to_usize, word_to_address},
    vm::VM,
};
use ethrex_common::{H256, U256, tracing::CallType, types::Fork};

/// `SLOAD` before EIP-150 (Tangerine Whistle).
const SLOAD_FRONTIER: u64 = 50;
/// `SLOAD` from EIP-150 to EIP-1884 (Istanbul).
const SLOAD_TANGERINE: u64 = 200;
/// `SLOAD` from EIP-1884 to EIP-2929 (Berlin).
const SLOAD_ISTANBUL: u64 = 800;
/// `BALANCE` before EIP-150.
const BALANCE_FRONTIER: u64 = 20;
/// `BALANCE` from EIP-150 to EIP-1884.
const BALANCE_TANGERINE: u64 = 400;
/// `BALANCE` from EIP-1884 to EIP-2929.
const BALANCE_ISTANBUL: u64 = 700;
/// `EXTCODESIZE` and `EXTCODECOPY` before EIP-150.
const EXTCODE_FRONTIER: u64 = 20;
/// `EXTCODESIZE` and `EXTCODECOPY` from EIP-150 to EIP-2929.
const EXTCODE_TANGERINE: u64 = 700;
/// `EXTCODEHASH` from EIP-1052 (Constantinople) to EIP-1884.
const EXTCODEHASH_CONSTANTINOPLE: u64 = 400;
/// `EXTCODEHASH` from EIP-1884 to EIP-2929.
const EXTCODEHASH_ISTANBUL: u64 = 700;
/// The `EXPONENT` byte cost before EIP-160 (Spurious Dragon).
const EXP_BYTE_FRONTIER: u64 = 10;
/// The `EXPONENT` byte cost from EIP-160 on.
const EXP_BYTE_SPURIOUS_DRAGON: u64 = 50;
/// The `CALL` family's base cost before EIP-150.
const CALL_FRONTIER: u64 = 40;
/// The `CALL` family's base cost from EIP-150 to EIP-2929.
const CALL_TANGERINE: u64 = 700;
/// The extra cost of a value transfer by `CALL` or `CALLCODE`.
const CALL_VALUE: u64 = 9000;
/// The gas a value-carrying call adds for the callee on top of what it forwards.
const CALL_STIPEND: u64 = 2300;
/// What a `CALL` or `SELFDESTRUCT` that brings an account into existence pays.
const NEW_ACCOUNT: u64 = 25000;
/// `SELFDESTRUCT` from EIP-150 on (free before).
const SELFDESTRUCT_TANGERINE: u64 = 5000;
/// Writing a non-zero value to an empty slot.
const SSTORE_SET: u64 = 20000;
/// Any other write.
const SSTORE_UPDATE: u64 = 5000;
/// The refund for clearing a slot, until EIP-3529 (London) cut it.
const SSTORE_CLEAR_REFUND: i64 = 15000;
/// What EIP-1283 (Constantinople) charges for a write that changes nothing new.
const SSTORE_NOOP_CONSTANTINOPLE: u64 = 200;
/// What EIP-2200 (Istanbul) charges for a write that changes nothing new.
const SSTORE_NOOP_ISTANBUL: u64 = 800;
/// EIP-2929 (Berlin): a warm read, and the cold surcharge of a first access.
const WARM_STORAGE_READ: u64 = 100;
const COLD_STORAGE_READ: u64 = 2100;

/// `DIFFICULTY`: before the Merge, opcode `0x44` reads the block's difficulty.
pub struct OpDifficultyHandler;
impl OpcodeHandler for OpDifficultyHandler {
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::PREVRANDAO)?;
        if let Some(reads) = vm.db.tx_reads.as_mut() {
            reads.env.used_prevrandao = true;
        }
        vm.current_call_frame.stack.push(vm.env.difficulty)?;
        Ok(OpcodeResult::Continue)
    }
}

/// What `SLOAD` costs on `fork`, a fork before Berlin.
pub(crate) fn sload_legacy_cost(fork: Fork) -> u64 {
    if fork < Fork::Tangerine {
        SLOAD_FRONTIER
    } else if fork < Fork::Istanbul {
        SLOAD_TANGERINE
    } else {
        SLOAD_ISTANBUL
    }
}

/// `SLOAD` before Berlin, at a flat price.
pub struct OpSLoadLegacyHandler;
impl OpcodeHandler for OpSLoadLegacyHandler {
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let cost = sload_legacy_cost(vm.env.config.fork);
        let slot = *vm.current_call_frame.stack.top_mut()?;
        vm.current_call_frame.increase_consumed_gas(cost)?;
        let key = H256::from(slot.to_big_endian());
        let value = vm.get_storage_value(vm.current_call_frame.to, key)?;
        *vm.current_call_frame.stack.top_mut()? = value;
        Ok(OpcodeResult::Continue)
    }
}

/// `SSTORE` before London, under each fork's metering: a flat set or update price
/// with a clearing refund until Byzantium and again in Petersburg (EIP-1716 dropped
/// EIP-1283), net metering in Constantinople (EIP-1283) and from Istanbul (EIP-2200,
/// with its stipend guard), and Berlin's access-list version of it (EIP-2929), all
/// with the 15000 clearing refund that London (EIP-3529) cut.
pub struct OpSStoreLegacyHandler;
impl OpcodeHandler for OpSStoreLegacyHandler {
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        if vm.current_call_frame.is_static {
            return Err(ExceptionalHalt::OpcodeNotAllowedInStaticContext.into());
        }
        let fork = vm.env.config.fork;
        if fork >= Fork::Istanbul && vm.current_call_frame.gas_remaining <= SSTORE_STIPEND {
            return Err(ExceptionalHalt::OutOfGas.into());
        }

        let [slot, value] = *vm.current_call_frame.stack.pop()?;
        sstore_legacy_operands(vm, slot, value)?;
        Ok(OpcodeResult::Continue)
    }
}

/// `SSTORE` before London, once its operands are off the stack and the static-context check
/// and the stipend guard passed: the write of `value` to `slot` of the frame's account, with
/// its gas and refund.
pub(crate) fn sstore_legacy_operands(
    vm: &mut VM<'_>,
    slot: U256,
    value: U256,
) -> Result<(), VMError> {
    let to = vm.current_call_frame.to;
    let key = H256::from(slot.to_big_endian());
    let accessed = vm.access_storage_slot_for_sstore(to, key)?;
    sstore_legacy_accessed(vm, key, slot, value, accessed)
}

/// The rest of [`sstore_legacy_operands`] once slot `key` (`slot` as a word) of the frame's
/// account is marked accessed and its original value recorded, given its current and original
/// values and whether it was cold: the gas, refund and write of `value`. Compiled code calls it
/// directly once it checked the gas is there and marked the slot itself (see
/// `crate::jit_bridge`).
#[inline]
pub(crate) fn sstore_legacy_accessed(
    vm: &mut VM<'_>,
    key: H256,
    slot: U256,
    value: U256,
    (current_value, original_value, slot_was_cold): (U256, U256, bool),
) -> Result<(), VMError> {
    let fork = vm.env.config.fork;
    let to = vm.current_call_frame.to;
    let (cost, refund) =
        legacy_sstore_cost(fork, original_value, current_value, value, slot_was_cold);
    vm.current_call_frame.increase_consumed_gas(cost)?;

    match vm.substate.refunded_gas.checked_add_signed(refund) {
        Some(refunded_gas) => vm.substate.refunded_gas = refunded_gas,
        None if refund < 0 => return Err(InternalError::Underflow.into()),
        None => return Err(InternalError::Overflow.into()),
    }

    if value != current_value {
        vm.update_account_storage(to, key, slot, value, current_value)?;
    }
    Ok(())
}

/// The gas and the refund change of an `SSTORE` before London.
pub(crate) fn legacy_sstore_cost(
    fork: Fork,
    original: U256,
    current: U256,
    new: U256,
    slot_was_cold: bool,
) -> (u64, i64) {
    if fork < Fork::Constantinople || fork == Fork::Petersburg {
        let cost = if current.is_zero() && !new.is_zero() {
            SSTORE_SET
        } else {
            SSTORE_UPDATE
        };
        let refund = if !current.is_zero() && new.is_zero() {
            SSTORE_CLEAR_REFUND
        } else {
            0
        };
        return (cost, refund);
    }

    // Net metering: what a write costs, and the update price that a restore refunds.
    let (noop, update, cold) = match fork {
        Fork::Constantinople => (SSTORE_NOOP_CONSTANTINOPLE, SSTORE_UPDATE, 0),
        Fork::Istanbul | Fork::MuirGlacier => (SSTORE_NOOP_ISTANBUL, SSTORE_UPDATE, 0),
        _ => (
            WARM_STORAGE_READ,
            SSTORE_UPDATE - COLD_STORAGE_READ,
            if slot_was_cold { COLD_STORAGE_READ } else { 0 },
        ),
    };
    let write = if original == current && current != new {
        if original.is_zero() {
            SSTORE_SET
        } else {
            update
        }
    } else {
        noop
    };
    // All of these are small constants, so the sums cannot overflow.
    let cost = cold.saturating_add(write);

    let mut refund = 0i64;
    if current != new {
        if !original.is_zero() && !current.is_zero() && new.is_zero() {
            refund = refund.saturating_add(SSTORE_CLEAR_REFUND);
        }
        if !original.is_zero() && current.is_zero() {
            refund = refund.saturating_sub(SSTORE_CLEAR_REFUND);
        }
        if original == new {
            let restored = if original.is_zero() {
                SSTORE_SET
            } else {
                update
            };
            refund =
                refund.saturating_add(i64::try_from(restored.saturating_sub(noop)).unwrap_or(0));
        }
    }
    (cost, refund)
}

/// What `BALANCE` costs on `fork`, a fork before Berlin.
pub(crate) fn balance_legacy_cost(fork: Fork) -> u64 {
    if fork < Fork::Tangerine {
        BALANCE_FRONTIER
    } else if fork < Fork::Istanbul {
        BALANCE_TANGERINE
    } else {
        BALANCE_ISTANBUL
    }
}

/// `BALANCE` before Berlin, at a flat price.
pub struct OpBalanceLegacyHandler;
impl OpcodeHandler for OpBalanceLegacyHandler {
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let cost = balance_legacy_cost(vm.env.config.fork);
        let address = word_to_address(vm.current_call_frame.stack.pop1()?);
        vm.current_call_frame.increase_consumed_gas(cost)?;
        vm.db.observe_balance(address);
        let balance = vm.db.get_account(address)?.info.balance;
        vm.current_call_frame.stack.push(balance)?;
        Ok(OpcodeResult::Continue)
    }
}

/// What `EXTCODESIZE`, and `EXTCODECOPY` before its copy and memory costs, cost on `fork`, a
/// fork before Berlin.
pub(crate) fn extcode_cost(fork: Fork) -> u64 {
    if fork < Fork::Tangerine {
        EXTCODE_FRONTIER
    } else {
        EXTCODE_TANGERINE
    }
}

/// `EXTCODESIZE` before Berlin, at a flat price.
pub struct OpExtCodeSizeLegacyHandler;
impl OpcodeHandler for OpExtCodeSizeLegacyHandler {
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let address = word_to_address(vm.current_call_frame.stack.pop1()?);
        vm.current_call_frame
            .increase_consumed_gas(extcode_cost(vm.env.config.fork))?;
        let length = vm.db.get_code_length(address)?;
        vm.current_call_frame.stack.push(U256::from(length))?;
        Ok(OpcodeResult::Continue)
    }
}

/// `EXTCODECOPY` before Berlin, at a flat price plus the copy and memory costs.
pub struct OpExtCodeCopyLegacyHandler;
impl OpcodeHandler for OpExtCodeCopyLegacyHandler {
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [address, dst_offset, src_offset, len] = *vm.current_call_frame.stack.pop()?;
        let address = word_to_address(address);
        let (len, dst_offset) = size_offset_to_usize(len, dst_offset)?;
        let src_offset = u256_to_usize(src_offset).unwrap_or(usize::MAX);

        let cost = gas_cost::copy_behavior(
            calculate_memory_size(dst_offset, len)?,
            vm.current_call_frame.memory.len(),
            len,
            gas_cost::EXTCODECOPY_DYNAMIC_BASE,
            extcode_cost(vm.env.config.fork),
        )?;
        vm.current_call_frame.increase_consumed_gas(cost)?;

        let code = vm.db.get_account_code(address)?;
        if len > 0 {
            let data = code.dispatch_buf().get(src_offset..).unwrap_or_default();
            let data = data.get(..len).unwrap_or(data);
            vm.current_call_frame.memory.store_data(dst_offset, data)?;
            if data.len() < len {
                let written = dst_offset
                    .checked_add(data.len())
                    .ok_or(InternalError::Overflow)?;
                let rest = len
                    .checked_sub(data.len())
                    .ok_or(InternalError::Underflow)?;
                vm.current_call_frame.memory.store_zeros(written, rest)?;
            }
        }
        Ok(OpcodeResult::Continue)
    }
}

/// What `EXTCODEHASH` costs on `fork`, a fork from Constantinople to before Berlin.
pub(crate) fn extcodehash_legacy_cost(fork: Fork) -> u64 {
    if fork < Fork::Istanbul {
        EXTCODEHASH_CONSTANTINOPLE
    } else {
        EXTCODEHASH_ISTANBUL
    }
}

/// `EXTCODEHASH` from Constantinople (EIP-1052) to Berlin, at a flat price.
pub struct OpExtCodeHashLegacyHandler;
impl OpcodeHandler for OpExtCodeHashLegacyHandler {
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let cost = extcodehash_legacy_cost(vm.env.config.fork);
        let address = word_to_address(vm.current_call_frame.stack.pop1()?);
        vm.current_call_frame.increase_consumed_gas(cost)?;
        let account = vm.db.get_account(address)?;
        // An empty account hashes to zero, like one that does not exist.
        let hash = if account.is_empty() {
            U256::zero()
        } else {
            U256::from_big_endian(account.info.code_hash.as_bytes())
        };
        vm.current_call_frame.stack.push(hash)?;
        Ok(OpcodeResult::Continue)
    }
}

/// `EXP` before Byzantium: each exponent byte costs 10 until EIP-160 (Spurious
/// Dragon) raised it to 50.
pub struct OpExpLegacyHandler;
impl OpcodeHandler for OpExpLegacyHandler {
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [base, exponent] = *vm.current_call_frame.stack.pop()?;
        let byte_cost = if vm.env.config.fork < Fork::SpuriousDragon {
            EXP_BYTE_FRONTIER
        } else {
            EXP_BYTE_SPURIOUS_DRAGON
        };
        let exponent_bytes = u64::try_from(exponent.bits().div_ceil(8))
            .map_err(|_| ExceptionalHalt::VeryLargeNumber)?;
        let cost = byte_cost
            .checked_mul(exponent_bytes)
            .and_then(|cost| cost.checked_add(gas_cost::EXP_STATIC))
            .ok_or(ExceptionalHalt::OutOfGas)?;
        vm.current_call_frame.increase_consumed_gas(cost)?;
        vm.current_call_frame
            .stack
            .push(wrapping_pow(base, exponent))?;
        Ok(OpcodeResult::Continue)
    }
}

/// `SELFDESTRUCT` before the Merge: free until EIP-150, then 5000 plus 25000 when it
/// brings the beneficiary into existence (from EIP-161, when it sends a balance to a
/// dead account), plus Berlin's cold access, and until London (EIP-3529) a 24000
/// refund the first time an account destroys itself in a transaction. It always
/// reaches the beneficiary, even when it moves nothing.
pub struct OpSelfDestructLegacyHandler;
impl OpcodeHandler for OpSelfDestructLegacyHandler {
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        if vm.current_call_frame.is_static {
            return Err(ExceptionalHalt::OpcodeNotAllowedInStaticContext.into());
        }
        let fork = vm.env.config.fork;
        let beneficiary = word_to_address(vm.current_call_frame.stack.pop1()?);
        let to = vm.current_call_frame.to;
        vm.db.observe_balance(to);
        let balance = vm.db.get_account(to)?.info.balance;

        if fork >= Fork::Tangerine {
            let mut cost = SELFDESTRUCT_TANGERINE;
            let is_cold = fork >= Fork::Berlin && vm.substate.add_accessed_address(beneficiary);
            if is_cold {
                cost = cost.saturating_add(COLD_ADDRESS_ACCESS_COST);
            }
            let beneficiary_account = vm.db.get_account(beneficiary)?;
            let creates_account = if fork < Fork::SpuriousDragon {
                !beneficiary_account.exists
            } else {
                beneficiary_account.is_empty() && !balance.is_zero()
            };
            if creates_account {
                cost = cost.saturating_add(NEW_ACCOUNT);
            }
            if let Err(err) = vm.current_call_frame.increase_consumed_gas(cost) {
                if is_cold {
                    vm.db.observe_cold_check(beneficiary);
                }
                return Err(err.into());
            }
        }

        if fork < Fork::London && !vm.substate.is_selfdestruct(&to) {
            vm.substate.refunded_gas = vm
                .substate
                .refunded_gas
                .checked_add(SELFDESTRUCT_REFUND)
                .ok_or(InternalError::Overflow)?;
        }

        // Credit the beneficiary first, then zero the balance, so a contract that names
        // itself burns its ether.
        vm.transfer(to, beneficiary, balance)?;
        vm.get_account_mut(to)?.info.balance = U256::zero();
        vm.substate.add_selfdestruct(to);
        // traceTransfers: the balance moves to the beneficiary.
        vm.add_eth_transfer_logs(to, beneficiary, balance);

        vm.tracer.enter(
            CallType::SELFDESTRUCT,
            to,
            beneficiary,
            balance,
            0,
            &Default::default(),
        )?;
        vm.tracer.exit_early(0, None)?;

        Ok(OpcodeResult::Halt)
    }
}

/// The `CALL` family before Berlin.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LegacyCall {
    Call,
    CallCode,
    DelegateCall,
    StaticCall,
}

pub struct OpCallLegacyHandler;
impl OpcodeHandler for OpCallLegacyHandler {
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        legacy_call(vm, LegacyCall::Call)
    }
}

pub struct OpCallCodeLegacyHandler;
impl OpcodeHandler for OpCallCodeLegacyHandler {
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        legacy_call(vm, LegacyCall::CallCode)
    }
}

pub struct OpDelegateCallLegacyHandler;
impl OpcodeHandler for OpDelegateCallLegacyHandler {
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        legacy_call(vm, LegacyCall::DelegateCall)
    }
}

pub struct OpStaticCallLegacyHandler;
impl OpcodeHandler for OpStaticCallLegacyHandler {
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        legacy_call(vm, LegacyCall::StaticCall)
    }
}

/// A message call before Berlin. Until EIP-150 the caller pays the gas it asks for,
/// all of it; from EIP-150 it forwards at most all but a 64th of what is left. A `CALL`
/// pays 25000 to bring its target into existence: always before EIP-161, and from it
/// only when it sends value to a dead account.
fn legacy_call(vm: &mut VM<'_>, kind: LegacyCall) -> Result<OpcodeResult, VMError> {
    let fork = vm.env.config.fork;
    let (gas, target, value, args_offset, args_len, return_offset, return_len) = match kind {
        LegacyCall::Call | LegacyCall::CallCode => {
            let [
                gas,
                target,
                value,
                args_offset,
                args_len,
                return_offset,
                return_len,
            ] = *vm.current_call_frame.stack.pop()?;
            (
                gas,
                target,
                value,
                args_offset,
                args_len,
                return_offset,
                return_len,
            )
        }
        LegacyCall::DelegateCall | LegacyCall::StaticCall => {
            let [
                gas,
                target,
                args_offset,
                args_len,
                return_offset,
                return_len,
            ] = *vm.current_call_frame.stack.pop()?;
            let value = if kind == LegacyCall::DelegateCall {
                vm.current_call_frame.msg_value
            } else {
                U256::zero()
            };
            (
                gas,
                target,
                value,
                args_offset,
                args_len,
                return_offset,
                return_len,
            )
        }
    };
    let target = word_to_address(target);
    let (args_len, args_offset) = size_offset_to_usize(args_len, args_offset)?;
    let (return_len, return_offset) = size_offset_to_usize(return_len, return_offset)?;

    if kind == LegacyCall::Call && vm.current_call_frame.is_static && !value.is_zero() {
        return Err(ExceptionalHalt::OpcodeNotAllowedInStaticContext.into());
    }

    let new_memory_size = calculate_memory_size(args_offset, args_len)?
        .max(calculate_memory_size(return_offset, return_len)?);
    let memory_cost = memory::expansion_cost(new_memory_size, vm.current_call_frame.memory.len())?;

    let moves_value = matches!(kind, LegacyCall::Call | LegacyCall::CallCode) && !value.is_zero();
    let new_account_cost = if kind == LegacyCall::Call {
        let account = vm.db.get_account(target)?;
        let creates_account = if fork < Fork::SpuriousDragon {
            !account.exists
        } else {
            moves_value && account.is_empty()
        };
        if creates_account { NEW_ACCOUNT } else { 0 }
    } else {
        0
    };
    let base_cost = if fork < Fork::Tangerine {
        CALL_FRONTIER
    } else {
        CALL_TANGERINE
    };
    // Small constants: the sum cannot overflow.
    let extra_cost = base_cost
        .saturating_add(new_account_cost)
        .saturating_add(if moves_value { CALL_VALUE } else { 0 });

    let forwarded = if fork < Fork::Tangerine {
        u64::try_from(gas).map_err(|_| ExceptionalHalt::OutOfGas)?
    } else {
        let gas_left = u64::try_from(vm.current_call_frame.gas_remaining).unwrap_or(0);
        let available = gas_left
            .checked_sub(extra_cost)
            .and_then(|left| left.checked_sub(memory_cost))
            .ok_or(ExceptionalHalt::OutOfGas)?;
        let cap = available.saturating_sub(available / 64);
        if gas > U256::from(cap) {
            cap
        } else {
            gas.low_u64()
        }
    };
    let cost = extra_cost
        .checked_add(forwarded)
        .and_then(|cost| cost.checked_add(memory_cost))
        .ok_or(ExceptionalHalt::OutOfGas)?;
    vm.current_call_frame.increase_consumed_gas(cost)?;
    if vm.opcode_tracer.active {
        vm.opcode_tracer.last_opcode_gas_cost = Some(cost);
    }
    let gas_limit = forwarded
        .checked_add(if moves_value { CALL_STIPEND } else { 0 })
        .ok_or(ExceptionalHalt::OutOfGas)?;

    let code = {
        let account = vm.db.get_account(target)?;
        if account.has_code() {
            let code_hash = account.info.code_hash;
            Some(vm.db.get_code(code_hash)?.clone())
        } else {
            None
        }
    };
    vm.current_call_frame.memory.refresh_cached_base()?;
    let data = vm
        .current_call_frame
        .memory
        .resize_and_calldata_view_after_refresh(new_memory_size, args_offset, args_len)?;

    let current = vm.current_call_frame.to;
    let (call_type, msg_sender, to, should_transfer_value, is_static, callcode_target) = match kind
    {
        LegacyCall::Call => (
            CallType::CALL,
            current,
            target,
            true,
            vm.current_call_frame.is_static,
            None,
        ),
        LegacyCall::CallCode => (
            CallType::CALLCODE,
            current,
            current,
            true,
            vm.current_call_frame.is_static,
            Some(target),
        ),
        LegacyCall::DelegateCall => (
            CallType::DELEGATECALL,
            vm.current_call_frame.msg_sender,
            current,
            false,
            vm.current_call_frame.is_static,
            None,
        ),
        LegacyCall::StaticCall => (CallType::STATICCALL, current, target, true, true, None),
    };
    vm.tracer
        .enter(call_type, current, target, value, gas_limit, &data)?;

    vm.generic_call(
        gas_limit,
        value,
        msg_sender,
        to,
        target,
        should_transfer_value,
        is_static,
        data,
        return_offset,
        return_len,
        code,
        false,
        false,
        callcode_target,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZERO: U256 = U256::zero();

    fn one() -> U256 {
        U256::one()
    }

    #[test]
    fn frontier_sstore_charges_by_the_current_value() {
        assert_eq!(
            legacy_sstore_cost(Fork::Frontier, ZERO, ZERO, one(), true),
            (20000, 0)
        );
        assert_eq!(
            legacy_sstore_cost(Fork::Byzantium, one(), one(), ZERO, true),
            (5000, 15000)
        );
        // Petersburg went back to these rules.
        assert_eq!(
            legacy_sstore_cost(Fork::Petersburg, one(), one(), one(), false),
            (5000, 0)
        );
    }

    #[test]
    fn net_metering_refunds_a_restored_slot() {
        let two = U256::from(2u64);
        // EIP-1283: a dirty slot written back to its original value.
        assert_eq!(
            legacy_sstore_cost(Fork::Constantinople, one(), two, one(), false),
            (200, 4800)
        );
        // EIP-2200 raises the dirty-write price to 800.
        assert_eq!(
            legacy_sstore_cost(Fork::Istanbul, ZERO, one(), ZERO, false),
            (800, 19200)
        );
        // Berlin: a cold first write, then a warm restore.
        assert_eq!(
            legacy_sstore_cost(Fork::Berlin, one(), one(), two, true),
            (2100 + 2900, 0)
        );
        assert_eq!(
            legacy_sstore_cost(Fork::Berlin, one(), two, one(), false),
            (100, 2800)
        );
        // Clearing a slot refunds 15000 until London.
        assert_eq!(
            legacy_sstore_cost(Fork::Berlin, one(), one(), ZERO, false),
            (2900, 15000)
        );
    }
}
