//! # Keccak256 operations
//!
//! Includes the following opcodes:
//!   - `KECCAK256`

use crate::{
    errors::{OpcodeResult, VMError},
    gas_cost,
    memory::calculate_memory_size,
    opcode_handlers::OpcodeHandler,
    utils::size_offset_to_usize,
    vm::VM,
};
use ethrex_common::{U256, utils::u256_from_big_endian_const};

/// `keccak256("")` as a `U256`. Returned directly for zero-length input so we
/// skip the permutation entirely; the result is a well-known constant
/// (matches what other clients do).
const EMPTY_KECCAK_U256: U256 = U256([
    0x7bfad8045d85a470,
    0xe500b653ca82273b,
    0x927e7db2dcc703c0,
    0xc5d2460186f7233c,
]);

pub struct OpKeccak256Handler;
impl OpcodeHandler for OpKeccak256Handler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let (offset, len_val) = {
            let (&offset, len_slot) = vm.current_call_frame.stack.pop1_and_top_mut()?;
            (offset, *len_slot)
        };
        let (len, offset) = size_offset_to_usize(len_val, offset)?;

        if len == 0 {
            vm.current_call_frame
                .increase_consumed_gas(gas_cost::KECCAK25_STATIC)?;
            *vm.current_call_frame.stack.top_mut()? = EMPTY_KECCAK_U256;
            return Ok(OpcodeResult::Continue);
        }

        let mem_len = vm.current_call_frame.memory.len();
        let hash = if let Some(end) = offset.checked_add(len)
            && end <= mem_len
        {
            // Fast path: range is already inside allocated memory (no expansion cost or resize).
            let words = u64::try_from(len.div_ceil(32))
                .map_err(|_| crate::errors::ExceptionalHalt::OutOfGas)?;
            let gas = gas_cost::KECCAK25_STATIC
                .checked_add(
                    words
                        .checked_mul(gas_cost::KECCAK25_DYNAMIC_BASE)
                        .ok_or(crate::errors::ExceptionalHalt::OutOfGas)?,
                )
                .ok_or(crate::errors::ExceptionalHalt::OutOfGas)?;
            vm.current_call_frame.increase_consumed_gas(gas)?;
            let crypto = vm.crypto;
            let digest = vm
                .current_call_frame
                .memory
                .with_range(offset, len, |bytes| crypto.keccak256(bytes))?;
            u256_from_big_endian_const(digest)
        } else {
            vm.current_call_frame
                .increase_consumed_gas(gas_cost::keccak256(
                    calculate_memory_size(offset, len)?,
                    mem_len,
                    len,
                )?)?;
            let crypto = vm.crypto;
            let digest = vm
                .current_call_frame
                .memory
                .with_range(offset, len, |bytes| crypto.keccak256(bytes))?;
            u256_from_big_endian_const(digest)
        };
        *vm.current_call_frame.stack.top_mut()? = hash;

        Ok(OpcodeResult::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::{constants::EMPTY_KECCAK_HASH, utils::u256_from_big_endian};
    use ethrex_crypto::{Crypto, NativeCrypto};

    #[test]
    fn empty_keccak_const_matches_hash() {
        let expected = u256_from_big_endian(&NativeCrypto.keccak256(&[]));
        assert_eq!(EMPTY_KECCAK_U256, expected);
    }

    #[test]
    fn empty_keccak_const_matches_common_constant() {
        // Guards against drift between this const and `EMPTY_KECCAK_HASH`
        // in `ethrex_common::constants`.
        assert_eq!(
            EMPTY_KECCAK_U256,
            u256_from_big_endian(EMPTY_KECCAK_HASH.as_bytes())
        );
    }
}
