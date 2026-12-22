//! # Environment operations
//!
//! Includes the following opcodes:
//!   - `ADDRESS`
//!   - `BALANCE`
//!   - `ORIGIN`
//!   - `GASPRICE`
//!   - `CALLER`
//!   - `CALLVALUE`
//!   - `CALLDATALOAD`
//!   - `CALLDATASIZE`
//!   - `CALLDATACOPY`
//!   - `CODESIZE`
//!   - `CODECOPY`
//!   - `EXTCODESIZE`
//!   - `EXTCODECOPY`
//!   - `EXTCODEHASH`
//!   - `RETURNDATASIZE`
//!   - `RETURNDATACOPY`

use crate::{
    errors::{ExceptionalHalt, OpcodeResult, VMError},
    gas_cost::{self},
    memory::calculate_memory_size,
    opcode_handlers::OpcodeHandler,
    utils::{address_to_word, size_offset_to_usize, u256_to_usize, word_to_address},
    vm::VM,
};
use ethrex_common::{U256, utils::u256_from_big_endian_const};

/// Implementation for the `ADDRESS` opcode.
pub struct OpAddressHandler;
impl OpcodeHandler for OpAddressHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::ADDRESS)?;

        vm.current_call_frame
            .stack
            .push(address_to_word(vm.current_call_frame.to))?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `BALANCE` opcode.
pub struct OpBalanceHandler;
impl OpcodeHandler for OpBalanceHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let address = word_to_address(vm.current_call_frame.stack.pop1()?);
        let is_cold = vm.substate.add_accessed_address(address);
        if let Err(err) = vm
            .current_call_frame
            .increase_consumed_gas(gas_cost::balance(is_cold, vm.env.config.fork)?)
        {
            if is_cold {
                vm.db.observe_cold_check(address);
            }
            return Err(err.into());
        }

        // State access AFTER gas check passes
        vm.db.observe_balance(address);
        let account_balance = vm.db.get_account(address)?.info.balance;

        // Record address touch for BAL (after gas check passes)
        if let Some(recorder) = vm.db.bal_recorder.as_mut() {
            recorder.record_touched_address(address);
        }

        vm.current_call_frame.stack.push(account_balance)?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `ORIGIN` opcode.
pub struct OpOriginHandler;
impl OpcodeHandler for OpOriginHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::ORIGIN)?;

        vm.current_call_frame
            .stack
            .push(address_to_word(vm.env.origin))?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `GASPRICE` opcode.
pub struct OpGasPriceHandler;
impl OpcodeHandler for OpGasPriceHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::GASPRICE)?;

        vm.current_call_frame.stack.push(vm.env.gas_price)?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `CALLER` opcode.
pub struct OpCallerHandler;
impl OpcodeHandler for OpCallerHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::CALLER)?;

        vm.current_call_frame
            .stack
            .push(address_to_word(vm.current_call_frame.msg_sender))?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `CALLVALUE` opcode.
pub struct OpCallValueHandler;
impl OpcodeHandler for OpCallValueHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::CALLVALUE)?;

        vm.current_call_frame
            .stack
            .push(vm.current_call_frame.msg_value)?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `CALLDATALOAD` opcode.
pub struct OpCallDataLoadHandler;
impl OpcodeHandler for OpCallDataLoadHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::CALLDATALOAD)?;

        let slot = vm.current_call_frame.stack.top_mut()?;
        let value = match usize::try_from(*slot) {
            Ok(offset) => vm.current_call_frame.calldata.load_word(offset)?,
            Err(_) => U256::zero(),
        };
        *slot = value;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `CALLDATASIZE` opcode.
pub struct OpCallDataSizeHandler;
impl OpcodeHandler for OpCallDataSizeHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::CALLDATASIZE)?;

        vm.current_call_frame
            .stack
            .push(U256::from(vm.current_call_frame.calldata.len()))?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `CALLDATACOPY` opcode.
pub struct OpCallDataCopyHandler;
impl OpcodeHandler for OpCallDataCopyHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [dst_offset, src_offset, len] = *vm.current_call_frame.stack.pop()?;
        let (len, dst_offset) = size_offset_to_usize(len, dst_offset)?;
        let src_offset = u256_to_usize(src_offset).unwrap_or(usize::MAX);

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::calldatacopy(
                calculate_memory_size(dst_offset, len)?,
                vm.current_call_frame.memory.len(),
                len,
            )?)?;

        let call_frame = &mut vm.current_call_frame;
        call_frame
            .memory
            .store_calldata(dst_offset, &call_frame.calldata, src_offset, len)?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `CODESIZE` opcode.
pub struct OpCodeSizeHandler;
impl OpcodeHandler for OpCodeSizeHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::CODESIZE)?;

        vm.current_call_frame
            .stack
            .push(vm.current_call_frame.bytecode.len().into())?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `CODECOPY` opcode.
pub struct OpCodeCopyHandler;
impl OpcodeHandler for OpCodeCopyHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [dst_offset, src_offset, len] = *vm.current_call_frame.stack.pop()?;
        let (len, dst_offset) = size_offset_to_usize(len, dst_offset)?;
        let src_offset = u256_to_usize(src_offset).unwrap_or(usize::MAX);

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::codecopy(
                calculate_memory_size(dst_offset, len)?,
                vm.current_call_frame.memory.len(),
                len,
            )?)?;

        if len > 0 {
            let data = vm
                .current_call_frame
                .bytecode
                .dispatch_buf()
                .get(src_offset..)
                .unwrap_or_default();
            let data = data.get(..len).unwrap_or(data);

            vm.current_call_frame.memory.store_data(dst_offset, data)?;
            if data.len() < len {
                #[expect(
                    clippy::arithmetic_side_effects,
                    reason = "data.len() < len guard ensures no underflow"
                )]
                vm.current_call_frame
                    .memory
                    .store_zeros(dst_offset + data.len(), len - data.len())?;
            }
        }

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `EXTCODESIZE` opcode.
pub struct OpExtCodeSizeHandler;
impl OpcodeHandler for OpExtCodeSizeHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let address = word_to_address(vm.current_call_frame.stack.pop1()?);
        let is_cold = vm.substate.add_accessed_address(address);
        if let Err(err) = vm
            .current_call_frame
            .increase_consumed_gas(gas_cost::extcodesize(is_cold, vm.env.config.fork)?)
        {
            if is_cold {
                vm.db.observe_cold_check(address);
            }
            return Err(err.into());
        }

        // EIP-8141 mempool validation-trace: EXTCODESIZE target must exist and
        // not be EIP-7702-delegated (sender exempt).
        if vm.validation_observer.active {
            vm.validation_check_extcode_target(address)?;
        }

        // State access AFTER gas check passes (using optimized code length lookup)
        let account_code_length = vm.db.get_code_length(address)?.into();

        // Record address touch for BAL (after gas check passes)
        if let Some(recorder) = vm.db.bal_recorder.as_mut() {
            recorder.record_touched_address(address);
        }

        vm.current_call_frame.stack.push(account_code_length)?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `EXTCODECOPY` opcode.
pub struct OpExtCodeCopyHandler;
impl OpcodeHandler for OpExtCodeCopyHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [address, dst_offset, src_offset, len] = *vm.current_call_frame.stack.pop()?;
        let address = word_to_address(address);
        let (len, dst_offset) = size_offset_to_usize(len, dst_offset)?;
        let src_offset = u256_to_usize(src_offset).unwrap_or(usize::MAX);

        let is_cold = vm.substate.add_accessed_address(address);
        if let Err(err) = vm
            .current_call_frame
            .increase_consumed_gas(gas_cost::extcodecopy(
                len,
                calculate_memory_size(dst_offset, len)?,
                vm.current_call_frame.memory.len(),
                is_cold,
                vm.env.config.fork,
            )?)
        {
            if is_cold {
                vm.db.observe_cold_check(address);
            }
            return Err(err.into());
        }

        // Record address touch for BAL (after gas check passes)
        if let Some(recorder) = vm.db.bal_recorder.as_mut() {
            recorder.record_touched_address(address);
        }

        // EIP-8141 mempool validation-trace: EXTCODECOPY target must exist and
        // not be EIP-7702-delegated (sender exempt).
        if vm.validation_observer.active {
            vm.validation_check_extcode_target(address)?;
        }

        // EELS reads the account's code unconditionally (even for size=0), so
        // fetch the code — not just the account — to keep the read observable
        // for execution witnesses (EIP-8025) and parallel-BAL access tracking.
        let code = vm.db.get_account_code(address)?;

        if len > 0 {
            let data = code.dispatch_buf().get(src_offset..).unwrap_or_default();
            let data = data.get(..len).unwrap_or(data);

            vm.current_call_frame.memory.store_data(dst_offset, data)?;
            if data.len() < len {
                #[expect(
                    clippy::arithmetic_side_effects,
                    reason = "data.len() < len guard ensures no underflow"
                )]
                vm.current_call_frame
                    .memory
                    .store_zeros(dst_offset + data.len(), len - data.len())?;
            }
        }

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `EXTCODEHASH` opcode.
pub struct OpExtCodeHashHandler;
impl OpcodeHandler for OpExtCodeHashHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let address = word_to_address(vm.current_call_frame.stack.pop1()?);
        let is_cold = vm.substate.add_accessed_address(address);
        if let Err(err) = vm
            .current_call_frame
            .increase_consumed_gas(gas_cost::extcodehash(is_cold, vm.env.config.fork)?)
        {
            if is_cold {
                vm.db.observe_cold_check(address);
            }
            return Err(err.into());
        }

        // EIP-8141 mempool validation-trace: EXTCODEHASH target must exist and
        // not be EIP-7702-delegated (sender exempt).
        if vm.validation_observer.active {
            vm.validation_check_extcode_target(address)?;
        }

        let account = vm.db.get_account(address)?;
        let account_is_empty = account.is_empty();
        let account_code_hash = account.info.code_hash.0;

        // Record address touch for BAL (after gas check passes)
        if let Some(recorder) = vm.db.bal_recorder.as_mut() {
            recorder.record_touched_address(address);
        }

        if account_is_empty {
            vm.current_call_frame.stack.push_zero()?;
        } else {
            vm.current_call_frame
                .stack
                .push(u256_from_big_endian_const(account_code_hash))?;
        }

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `RETURNDATASIZE` opcode.
pub struct OpReturnDataSizeHandler;
impl OpcodeHandler for OpReturnDataSizeHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::RETURNDATASIZE)?;

        vm.current_call_frame
            .stack
            .push(vm.current_call_frame.sub_return_data.len().into())?;

        Ok(OpcodeResult::Continue)
    }
}

/// Implementation for the `RETURNDATACOPY` opcode.
pub struct OpReturnDataCopyHandler;
impl OpcodeHandler for OpReturnDataCopyHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [dst_offset, src_offset, len] = *vm.current_call_frame.stack.pop()?;
        let (len, dst_offset) = size_offset_to_usize(len, dst_offset)?;
        let src_offset = u256_to_usize(src_offset)?;

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::returndatacopy(
                calculate_memory_size(dst_offset, len)?,
                vm.current_call_frame.memory.len(),
                len,
            )?)?;

        if !return_data_slice_in_bounds(
            src_offset,
            len,
            vm.current_call_frame.sub_return_data.len(),
        ) {
            return Err(ExceptionalHalt::OutOfBounds.into());
        }

        if len > 0 {
            let data = vm
                .current_call_frame
                .sub_return_data
                .get(src_offset..)
                .unwrap_or_default();
            let data = data.get(..len).unwrap_or(data);

            vm.current_call_frame.memory.store_data(dst_offset, data)?;
            if data.len() < len {
                #[expect(
                    clippy::arithmetic_side_effects,
                    reason = "data.len() < len guard ensures no underflow"
                )]
                vm.current_call_frame
                    .memory
                    .store_zeros(dst_offset + data.len(), len - data.len())?;
            }
        }

        Ok(OpcodeResult::Continue)
    }
}

/// Whether the `len` bytes of return data starting at `src_offset` lie within the
/// `return_data_len` bytes of return data. Memory expansion bounds `dst_offset + len`, not
/// `src_offset + len`: with both up to `u32::MAX`, the sum overflows a 32-bit `usize`, so
/// an overflow is out of bounds too.
#[inline]
pub(crate) fn return_data_slice_in_bounds(
    src_offset: usize,
    len: usize,
    return_data_len: usize,
) -> bool {
    src_offset
        .checked_add(len)
        .is_some_and(|end| end <= return_data_len)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::as_conversions)]

    use super::return_data_slice_in_bounds;
    use crate::{
        Environment,
        db::{Database, gen_db::GeneralizedDatabase},
        errors::{DatabaseError, ExceptionalHalt, TxResult, VMError},
        tracing::LevmCallTracer,
        vm::{VM, VMType},
    };
    use bytes::Bytes;
    use ethrex_common::{
        Address, H256, U256,
        types::{
            AccountState, ChainConfig, Code, CodeMetadata, EIP1559Transaction, Fork, Transaction,
            TxKind,
        },
    };
    use std::sync::Arc;

    const SENDER: u64 = 0x1001;
    const TARGET: u64 = 0x2002;

    struct OneContractDb {
        code: Code,
    }

    impl Database for OneContractDb {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            if address == Address::from_low_u64_be(SENDER) {
                return Ok(AccountState {
                    balance: U256::from(10u64).pow(U256::from(18)),
                    ..Default::default()
                });
            }
            if address == Address::from_low_u64_be(TARGET) {
                return Ok(AccountState {
                    nonce: 1,
                    code_hash: self.code.hash,
                    ..Default::default()
                });
            }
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
            if code_hash == self.code.hash {
                return Ok(self.code.clone());
            }
            Ok(Code::default())
        }
        fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
            let length = if code_hash == self.code.hash {
                self.code.len() as u64
            } else {
                0
            };
            Ok(CodeMetadata { length })
        }
    }

    /// Runs `bytecode` as the code of the called account and returns the outcome.
    fn run(bytecode: &[u8]) -> TxResult {
        let gas_limit = 100_000;
        let mut db = GeneralizedDatabase::new(Arc::new(OneContractDb {
            code: Code::from_bytecode(
                Bytes::copy_from_slice(bytecode),
                ethrex_crypto::native_crypto(),
            ),
        }));
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            max_fee_per_gas: U256::from(1u64),
            gas_limit,
            to: TxKind::Call(Address::from_low_u64_be(TARGET)),
            ..Default::default()
        });
        let mut env = Environment {
            origin: Address::from_low_u64_be(SENDER),
            gas_limit,
            block_gas_limit: 30_000_000,
            chain_id: U256::from(1),
            base_fee_per_gas: U256::from(1),
            tx_max_fee_per_gas: Some(U256::from(1)),
            gas_price: U256::from(1),
            ..Default::default()
        };
        env.config.fork = Fork::Prague;
        let mut vm = VM::new(
            env,
            &mut db,
            &tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .expect("the transaction is valid");
        vm.execute().expect("the transaction executes").result
    }

    /// `execution-specs` (`vm/instructions/environment.py`, `returndatacopy`) checks
    /// `Uint(return_data_start_position) + Uint(size) > ulen(evm.return_data)` in
    /// arbitrary precision. The largest offset the interpreter accepts, `u32::MAX`,
    /// plus a one-byte copy overflows a 32-bit `usize` (as in 32-bit zkVM guests),
    /// so the bound must hold without wrapping on every target.
    #[test]
    fn returndatacopy_past_return_data_at_max_offset_halts_out_of_bounds() {
        // PUSH1 1 (size), PUSH4 0xffffffff (offset in return data), PUSH0 (memory offset),
        // RETURNDATACOPY, STOP. The return data is empty: no call was made.
        let bytecode = [0x60, 0x01, 0x63, 0xff, 0xff, 0xff, 0xff, 0x5f, 0x3e, 0x00];

        assert_eq!(
            run(&bytecode),
            TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::OutOfBounds))
        );
    }

    /// The opcode test above cannot overflow a 64-bit `usize`, because the interpreter
    /// caps both operands at `u32::MAX`. The bound itself takes `usize` arguments, so
    /// this checks on every host that `usize::MAX + 1` does not wrap to 0 and pass, even
    /// against non-empty return data.
    #[test]
    fn returndatacopy_bounds_check_rejects_usize_overflow() {
        assert!(!return_data_slice_in_bounds(usize::MAX, 1, 32));
        assert!(!return_data_slice_in_bounds(usize::MAX, 1, 0));
        assert!(return_data_slice_in_bounds(0, 32, 32));
        assert!(!return_data_slice_in_bounds(1, 32, 32));
        assert!(return_data_slice_in_bounds(32, 0, 32));
    }
}
