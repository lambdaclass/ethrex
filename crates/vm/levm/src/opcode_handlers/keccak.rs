//! # Keccak operations
//!
//! Includes the following opcodes:
//!   - `KECCAK256` (`0x20`)
//!   - `KECCAKF1600` (`0x21`)

use crate::{
    errors::{OpcodeResult, VMError},
    gas_cost,
    hash_memo::keccak64,
    memory::expansion_cost_u64,
    opcode_handlers::OpcodeHandler,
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

/// Native Keccak-256 of `bytes`, routing 64-byte inputs (Solidity mapping keys) through this
/// thread's recent-hash memo. Called only when `crypto.is_native_keccak256()` is true so custom
/// providers neither get suppressed by earlier native hashes nor pollute later native VMs.
#[inline(always)]
fn keccak_native(bytes: &[u8]) -> [u8; 32] {
    match <&[u8; 64]>::try_from(bytes) {
        Ok(input) => keccak64(input, |input| ethrex_crypto::keccak::keccak_hash(input)).0,
        Err(_) => ethrex_crypto::keccak::keccak_hash(bytes),
    }
}

/// Size in bytes of the Keccak-f[1600] state (`25 * 8 = 200`).
const KECCAKF1600_STATE_LEN: usize = 200;

/// Explicitly decodes a 200-byte EVM memory slice into 25 little-endian 64-bit lanes
/// (`A[x][y] = lanes[x + 5 * y]`) without alignment or host-endianness assumptions.
#[inline(always)]
pub(crate) fn decode_keccak_state(bytes: &[u8; KECCAKF1600_STATE_LEN]) -> [u64; 25] {
    let mut lanes = [0u64; 25];
    let (chunks, _) = bytes.as_chunks::<8>();
    for (lane, chunk) in lanes.iter_mut().zip(chunks) {
        *lane = u64::from_le_bytes(*chunk);
    }
    lanes
}

/// Explicitly encodes 25 little-endian 64-bit lanes back into a 200-byte array.
#[inline(always)]
pub(crate) fn encode_keccak_state(lanes: &[u64; 25]) -> [u8; KECCAKF1600_STATE_LEN] {
    let mut bytes = [0u8; KECCAKF1600_STATE_LEN];
    let (chunks, _) = bytes.as_chunks_mut::<8>();
    for (chunk, lane) in chunks.iter_mut().zip(lanes) {
        *chunk = lane.to_le_bytes();
    }
    bytes
}

/// Rolls back speculative memory expansion, PC advancement, uncommitted trace entries, and
/// (when external `Memory` clones exist) any live-frame bytes mutated through a retained alias
/// if a custom `Crypto` provider panics or a post-callback memory refresh/write fails.
struct KeccakUnwindGuard<'a> {
    call_frame: &'a mut crate::call_frame::CallFrame,
    opcode_tracer: &'a mut crate::opcode_tracer::LevmOpcodeTracer,
    restore_len: Option<usize>,
    restore_live_bytes: Option<(usize, Vec<u8>)>,
    completed: bool,
}

impl Drop for KeccakUnwindGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        if !self.completed {
            if let Some(old_len) = self.restore_len {
                self.call_frame.memory.len = old_len;
            }
            if let Some((base, ref saved)) = self.restore_live_bytes
                && let Ok(mut buf) = self.call_frame.memory.buffer.try_borrow_mut()
            {
                let end = base.saturating_add(saved.len());
                if let Some(dst) = buf.get_mut(base..end) {
                    dst.copy_from_slice(saved);
                }
            }
            self.call_frame.pc = self.call_frame.pc.saturating_sub(1);
            self.opcode_tracer.rollback_last_step();
        }
        // Truncates backing buffer back to `current_base + memory.len` (stripping any
        // rolled-back growth or callback-appended tail past `old_len`) and refreshes
        // `cached_base` without allocating.
        self.call_frame.memory.refresh_cached_base_no_alloc();
    }
}

pub struct OpKeccak256Handler;
impl OpcodeHandler for OpKeccak256Handler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        // Peek operands without popping yet so custom-provider panics leave an exact, retryable
        // pre-instruction checkpoint (matching `OpMulModHandler`).
        let &[offset_val, len_val] = vm.current_call_frame.stack.peek::<2>()?;
        if len_val.is_zero() {
            vm.current_call_frame
                .increase_consumed_gas(gas_cost::KECCAK25_STATIC)?;
            let _ = vm.current_call_frame.stack.pop::<1>()?;
            *vm.current_call_frame.stack.top_mut()? = EMPTY_KECCAK_U256;
            return Ok(OpcodeResult::Continue);
        }

        // Enforce the same 32-bit operand limit as `u256_to_usize` / `size_offset_to_usize`
        // (returning `VeryLargeNumber` before charging gas on both 32-bit and 64-bit hosts),
        // then compute `offset + len` and gas in host-independent `u64` BEFORE narrowing to
        // `usize` so `offset = 0xffff_ffff, len = 1` hits `OutOfGas` on both architectures.
        let len_u32 =
            u32::try_from(len_val).map_err(|_| crate::errors::ExceptionalHalt::VeryLargeNumber)?;
        let offset_u32 = u32::try_from(offset_val)
            .map_err(|_| crate::errors::ExceptionalHalt::VeryLargeNumber)?;
        let len_u64 = u64::from(len_u32);
        let offset_u64 = u64::from(offset_u32);
        let end_u64 = offset_u64.saturating_add(len_u64);
        let mem_len = vm.current_call_frame.memory.len();
        let mem_len_u64 =
            u64::try_from(mem_len).map_err(|_| crate::errors::InternalError::TypeConversion)?;
        let words = len_u64.div_ceil(32);
        let dynamic_word_gas = words
            .checked_mul(gas_cost::KECCAK25_DYNAMIC_BASE)
            .ok_or(crate::errors::ExceptionalHalt::OutOfGas)?;
        let (gas, new_mem_size_u64) = if end_u64 <= mem_len_u64 {
            // Fast path: range is already inside allocated memory (no expansion cost or resize).
            let gas = gas_cost::KECCAK25_STATIC
                .checked_add(dynamic_word_gas)
                .ok_or(crate::errors::ExceptionalHalt::OutOfGas)?;
            (gas, mem_len_u64)
        } else {
            let new_mem_size_u64 = end_u64
                .checked_next_multiple_of(32)
                .ok_or(crate::errors::ExceptionalHalt::OutOfBounds)?;
            let mem_exp = expansion_cost_u64(new_mem_size_u64, mem_len_u64)?;
            let gas = gas_cost::KECCAK25_STATIC
                .checked_add(dynamic_word_gas)
                .and_then(|g| g.checked_add(mem_exp))
                .ok_or(crate::errors::ExceptionalHalt::OutOfGas)?;
            (gas, new_mem_size_u64)
        };

        // Check gas BEFORE host-capacity / `usize` conversion in identical order for BOTH native
        // and custom providers so struct-log gas accounting never diverges across architectures.
        if vm.current_call_frame.check_gas(gas).is_err() {
            let _ = vm.current_call_frame.increase_consumed_gas(gas);
            return Err(crate::errors::ExceptionalHalt::OutOfGas.into());
        }
        let host_cap_err = || {
            VMError::from(crate::errors::InternalError::Custom(
                "EVM memory size exceeds host capacity".to_owned(),
            ))
        };
        let len = usize::try_from(len_u64).map_err(|_| host_cap_err())?;
        let offset = usize::try_from(offset_u64).map_err(|_| host_cap_err())?;
        let end = usize::try_from(end_u64).map_err(|_| host_cap_err())?;
        if end > mem_len {
            let max_vec_len = usize::try_from(isize::MAX).unwrap_or(usize::MAX / 2);
            let new_mem_size = usize::try_from(new_mem_size_u64).map_err(|_| host_cap_err())?;
            let target_len = mem_len.max(new_mem_size);
            if target_len > max_vec_len.saturating_sub(vm.current_call_frame.memory.current_base())
            {
                return Err(host_cap_err());
            }
        }

        // Check native provider identity via the process-wide native singleton pointers
        // (callback-free, non-overridable, and unforgeable in safe Rust).
        let crypto = vm.crypto;
        if crypto.is_native_keccak256() {
            vm.current_call_frame.increase_consumed_gas(gas)?;
            let digest = vm
                .current_call_frame
                .memory
                .with_range(offset, len, keccak_native)?;
            let _ = vm.current_call_frame.stack.pop::<1>()?;
            *vm.current_call_frame.stack.top_mut()? = u256_from_big_endian_const(digest);
            return Ok(OpcodeResult::Continue);
        }

        // Custom `Crypto` provider: defer gas and stack commit until after `Crypto::keccak256`
        // returns so catching a panic leaves an exact, retryable pre-instruction checkpoint
        // (including rolling back any uncommitted `opcode_tracer` pre-step entry).

        // When `has_external_memory_clones()` proves no external `Rc`/`Weak` clone of
        // `Memory::buffer` exists (covers all zkVM guest providers and normal execution), hash
        // directly from `Memory` with zero scratch allocation. Only when a custom provider runs
        // alongside an externally retained `Memory` clone do we snapshot into a stack buffer
        // (`len <= 128`) or pooled `vm.substate.keccak_scratch`.
        let borrow_err = || {
            VMError::from(crate::errors::InternalError::Custom(
                "memory buffer is currently borrowed".to_owned(),
            ))
        };
        let digest = if !vm.has_external_memory_clones() {
            vm.current_call_frame.memory.resize(end)?;
            let true_offset = offset
                .checked_add(vm.current_call_frame.memory.current_base())
                .ok_or(crate::errors::ExceptionalHalt::OutOfBounds)?;
            let true_end = true_offset
                .checked_add(len)
                .ok_or(crate::errors::ExceptionalHalt::OutOfBounds)?;
            let mut guard = KeccakUnwindGuard {
                call_frame: &mut vm.current_call_frame,
                opcode_tracer: &mut vm.opcode_tracer,
                restore_len: Some(mem_len),
                restore_live_bytes: None,
                completed: false,
            };
            let out = {
                let buf = guard
                    .call_frame
                    .memory
                    .buffer
                    .try_borrow()
                    .map_err(|_| borrow_err())?;
                let range = buf
                    .get(true_offset..true_end)
                    .ok_or(crate::errors::ExceptionalHalt::OutOfBounds)?;
                crypto.keccak256(range)
            };
            guard.completed = true;
            out
        } else {
            let copy_resized =
                |memory: &crate::memory::Memory, dst: &mut [u8]| -> Result<(), VMError> {
                    let start = memory
                        .current_base()
                        .checked_add(offset)
                        .ok_or(crate::errors::ExceptionalHalt::OutOfBounds)?;
                    let slice_end = start
                        .checked_add(dst.len())
                        .ok_or(crate::errors::ExceptionalHalt::OutOfBounds)?;
                    let buf = memory.buffer.try_borrow().map_err(|_| borrow_err())?;
                    let src = buf
                        .get(start..slice_end)
                        .ok_or(crate::errors::ExceptionalHalt::OutOfBounds)?;
                    dst.copy_from_slice(src);
                    Ok(())
                };
            const STACK_BUF_LEN: usize = 128;
            if len <= STACK_BUF_LEN {
                // Expand memory BEFORE invoking the provider (matching canonical order) so a
                // callback calling `next_memory()` on a retained clone starts past `end` and
                // cannot write into this frame's pending expansion range. `KeccakUnwindGuard`
                // rolls back `memory.len` and truncates the backing tail if the callback panics
                // or refresh fails.
                vm.current_call_frame.memory.resize(end)?;
                let mut guard = KeccakUnwindGuard {
                    call_frame: &mut vm.current_call_frame,
                    opcode_tracer: &mut vm.opcode_tracer,
                    restore_len: Some(mem_len),
                    restore_live_bytes: None,
                    completed: false,
                };
                let mut stack_buf = [0u8; STACK_BUF_LEN];
                if let Some(dst) = stack_buf.get_mut(..len) {
                    copy_resized(&guard.call_frame.memory, dst)?;
                }
                let input = stack_buf.get(..len).unwrap_or(&[]);
                let out = crypto.keccak256(input);
                // Keep rollback armed through refresh so a refresh failure rewinds `pc`, rolls
                // back memory growth, and drops any uncommitted trace step.
                guard.call_frame.memory.refresh_cached_base()?;
                guard.completed = true;
                out
            } else {
                struct ScratchRestore<'a> {
                    slot: &'a mut Vec<u8>,
                    buf: Vec<u8>,
                }
                impl Drop for ScratchRestore<'_> {
                    #[inline]
                    fn drop(&mut self) {
                        *self.slot = core::mem::take(&mut self.buf);
                    }
                }
                let scratch_slot = vm
                    .substate
                    .keccak_scratch
                    .get_mut()
                    .unwrap_or_else(|e| e.into_inner());
                let mut scratch = ScratchRestore {
                    buf: core::mem::take(scratch_slot),
                    slot: scratch_slot,
                };
                scratch.buf.clear();
                if len > scratch.buf.capacity() && scratch.buf.try_reserve(len).is_err() {
                    scratch.buf.reserve_exact(len);
                }
                scratch.buf.resize(len, 0);
                vm.current_call_frame.memory.resize(end)?;
                let mut guard = KeccakUnwindGuard {
                    call_frame: &mut vm.current_call_frame,
                    opcode_tracer: &mut vm.opcode_tracer,
                    restore_len: Some(mem_len),
                    restore_live_bytes: None,
                    completed: false,
                };
                copy_resized(&guard.call_frame.memory, &mut scratch.buf)?;
                let out = crypto.keccak256(&scratch.buf);
                guard.call_frame.memory.refresh_cached_base()?;
                guard.completed = true;
                out
            }
        };

        vm.current_call_frame.increase_consumed_gas(gas)?;
        let _ = vm.current_call_frame.stack.pop::<1>()?;
        *vm.current_call_frame.stack.top_mut()? = u256_from_big_endian_const(digest);

        Ok(OpcodeResult::Continue)
    }
}

pub struct OpKeccakF1600Handler;
impl OpcodeHandler for OpKeccakF1600Handler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        // Peek operand without popping so stack underflow is checked first and custom-provider
        // panics leave an exact, retryable pre-instruction checkpoint.
        let &[offset_val] = vm.current_call_frame.stack.peek::<1>()?;

        let mem_len = vm.current_call_frame.memory.len();
        let mem_len_u64 =
            u64::try_from(mem_len).map_err(|_| crate::errors::InternalError::TypeConversion)?;
        let (offset_u64, end_u64, gas) = gas_cost::keccakf1600(offset_val, mem_len_u64)?;

        // Check gas BEFORE host-capacity `usize` conversion or any memory mutation so OOG
        // never expands or modifies memory and never diverges across 32-bit / 64-bit hosts.
        if vm.current_call_frame.check_gas(gas).is_err() {
            let _ = vm.current_call_frame.increase_consumed_gas(gas);
            return Err(crate::errors::ExceptionalHalt::OutOfGas.into());
        }

        let host_cap_err = || {
            VMError::from(crate::errors::InternalError::Custom(
                "EVM memory size exceeds host capacity".to_owned(),
            ))
        };
        let offset = usize::try_from(offset_u64).map_err(|_| host_cap_err())?;
        let end = usize::try_from(end_u64).map_err(|_| host_cap_err())?;
        if end > mem_len {
            let new_mem_size_u64 = end_u64
                .checked_next_multiple_of(32)
                .ok_or(crate::errors::ExceptionalHalt::OutOfGas)?;
            let max_vec_len = usize::try_from(isize::MAX).unwrap_or(usize::MAX / 2);
            let new_mem_size = usize::try_from(new_mem_size_u64).map_err(|_| host_cap_err())?;
            let target_len = mem_len.max(new_mem_size);
            if target_len > max_vec_len.saturating_sub(vm.current_call_frame.memory.current_base())
            {
                return Err(host_cap_err());
            }
        }

        let borrow_err = || {
            VMError::from(crate::errors::InternalError::Custom(
                "memory buffer is currently borrowed".to_owned(),
            ))
        };

        let copy_state =
            |memory: &crate::memory::Memory| -> Result<[u8; KECCAKF1600_STATE_LEN], VMError> {
                let start = memory
                    .current_base()
                    .checked_add(offset)
                    .ok_or(crate::errors::ExceptionalHalt::OutOfBounds)?;
                let slice_end = start
                    .checked_add(KECCAKF1600_STATE_LEN)
                    .ok_or(crate::errors::ExceptionalHalt::OutOfBounds)?;
                let buf = memory.buffer.try_borrow().map_err(|_| borrow_err())?;
                let src = buf
                    .get(start..slice_end)
                    .ok_or(crate::errors::ExceptionalHalt::OutOfBounds)?;
                let mut state_bytes = [0u8; KECCAKF1600_STATE_LEN];
                state_bytes.copy_from_slice(src);
                Ok(state_bytes)
            };

        // Check native provider identity via the sealed process-wide singleton pointers
        // (callback-free, non-overridable, and unforgeable in safe Rust).
        let crypto = vm.crypto;
        if crypto.is_native_keccak256() {
            vm.current_call_frame.memory.resize(end)?;
            let state_bytes = copy_state(&vm.current_call_frame.memory)?;
            let mut lanes = decode_keccak_state(&state_bytes);
            ethrex_crypto::keccak::keccak_f1600(&mut lanes);
            let out_bytes = encode_keccak_state(&lanes);
            vm.current_call_frame
                .memory
                .store_data(offset, &out_bytes)?;
            vm.current_call_frame.increase_consumed_gas(gas)?;
            let _ = vm.current_call_frame.stack.pop::<1>()?;
            return Ok(OpcodeResult::Continue);
        }

        // Custom `Crypto` provider path: snapshot the full externally writable live prefix
        // (`0..current_base + mem_len`, covering ancestor frames as well as the active frame)
        // when external `Memory` aliases exist, expand before invoking the provider (so
        // retained-clone `next_memory()` starts past `end`), drop every `RefCell` borrow before
        // the callback, and keep `KeccakUnwindGuard` armed until refresh and write-back complete.
        let live_prefix_end = vm
            .current_call_frame
            .memory
            .current_base()
            .checked_add(mem_len)
            .ok_or(crate::errors::ExceptionalHalt::OutOfBounds)?;
        let restore_live_bytes = if live_prefix_end > 0 && vm.has_external_memory_clones() {
            let buf = vm
                .current_call_frame
                .memory
                .buffer
                .try_borrow()
                .map_err(|_| borrow_err())?;
            let live = buf
                .get(..live_prefix_end)
                .ok_or(crate::errors::ExceptionalHalt::OutOfBounds)?;
            Some((0usize, live.to_vec()))
        } else {
            None
        };
        vm.current_call_frame.memory.resize(end)?;
        let mut guard = KeccakUnwindGuard {
            call_frame: &mut vm.current_call_frame,
            opcode_tracer: &mut vm.opcode_tracer,
            restore_len: Some(mem_len),
            restore_live_bytes,
            completed: false,
        };
        let state_bytes = copy_state(&guard.call_frame.memory)?;
        let mut lanes = decode_keccak_state(&state_bytes);
        crypto.keccak_f1600(&mut lanes);
        guard.call_frame.memory.refresh_cached_base()?;
        let out_bytes = encode_keccak_state(&lanes);
        guard.call_frame.memory.store_data(offset, &out_bytes)?;
        guard.completed = true;
        drop(guard);

        vm.current_call_frame.increase_consumed_gas(gas)?;
        let _ = vm.current_call_frame.stack.pop::<1>()?;

        Ok(OpcodeResult::Continue)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{
        Environment,
        db::{Database, gen_db::GeneralizedDatabase},
        errors::DatabaseError,
        memory::ReturnData,
        vm::{VM, VMType},
    };
    use bytes::Bytes;
    use ethrex_common::{
        Address, H256,
        constants::EMPTY_KECCAK_HASH,
        types::{
            AccountState, ChainConfig, Code, CodeMetadata, EIP1559Transaction, Fork, Transaction,
            TxKind,
        },
        utils::u256_from_big_endian,
    };
    use ethrex_crypto::{Crypto, NativeCrypto};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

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

    struct SingleContractDb {
        sender: Address,
        target: Address,
        code: Code,
    }
    impl Database for SingleContractDb {
        fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
            if addr == self.sender {
                return Ok(AccountState {
                    nonce: 0,
                    balance: U256::from(10u64.pow(18)),
                    storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                    code_hash: *EMPTY_KECCAK_HASH,
                });
            }
            if addr == self.target {
                return Ok(AccountState {
                    nonce: 1,
                    balance: U256::zero(),
                    storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                    code_hash: self.code.hash,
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
                Ok(self.code.clone())
            } else {
                Ok(Code::default())
            }
        }
        fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
            Ok(CodeMetadata {
                length: if code_hash == self.code.hash {
                    u64::try_from(self.code.len()).unwrap_or_default()
                } else {
                    0
                },
            })
        }
    }

    #[derive(Debug)]
    struct CustomCrypto {
        calls: AtomicUsize,
    }
    impl Crypto for CustomCrypto {
        fn keccak256(&self, input: &[u8]) -> [u8; 32] {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let mut h = ethrex_crypto::keccak::keccak_hash(input);
            h[0] ^= 0x5A;
            h
        }
    }

    thread_local! {
        static RESET_TARGET: std::cell::RefCell<Option<crate::memory::Memory>> =
            const { std::cell::RefCell::new(None) };
    }

    fn test_osaka_env(sender: Address) -> Environment {
        let mut env = Environment {
            origin: sender,
            gas_limit: 200_000,
            block_gas_limit: 30_000_000,
            ..Default::default()
        };
        env.config.fork = Fork::Osaka;
        env
    }

    fn test_call_tx(target: Address) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit: 200_000,
            to: TxKind::Call(target),
            ..Default::default()
        })
    }

    #[test]
    fn keccak64_memo_isolates_native_and_custom_crypto_providers() {
        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x8001);
        let bc = vec![
            0x63, 0x11, 0x22, 0x33, 0x44, 0x5F, 0x52, // mem[0x00..0x20]
            0x63, 0x55, 0x66, 0x77, 0x88, 0x60, 0x20, 0x52, // mem[0x20..0x40]
            0x60, 0x40, 0x5F, 0x20, // KECCAK256(0, 64)
            0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
        ];
        let code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&bc),
            H256(ethrex_crypto::keccak::keccak_hash(&bc)),
        );
        let mut input64 = [0u8; 64];
        input64[28..32].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        input64[60..64].copy_from_slice(&[0x55, 0x66, 0x77, 0x88]);
        let expected_native = ethrex_crypto::keccak::keccak_hash(input64);
        let mut expected_custom = expected_native;
        expected_custom[0] ^= 0x5A;

        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit: 200_000,
            to: TxKind::Call(target),
            ..Default::default()
        });
        let run_canonical = |crypto: &dyn Crypto| {
            let mut db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
                sender,
                target,
                code: code.clone(),
            }));
            let mut env = Environment {
                origin: sender,
                gas_limit: 200_000,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            env.config.fork = Fork::Osaka;
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                crypto,
                None,
            )
            .unwrap();
            // Force canonical OpKeccak256Handler regardless of TCO feature flags.
            vm.opcode_tracer.active = true;
            vm.opcode_tracer.cfg.disable_storage = true;
            vm.execute().unwrap()
        };

        // Order A: Custom first -> Native singleton second (custom digest must not poison keccak64).
        let native = ethrex_crypto::native_crypto();
        assert!(native.is_native_keccak256());
        let custom_a = CustomCrypto {
            calls: AtomicUsize::new(0),
        };
        assert_eq!(
            run_canonical(&custom_a).output.as_ref(),
            &expected_custom[..]
        );
        assert_eq!(custom_a.calls.load(Ordering::Relaxed), 1);
        assert_eq!(run_canonical(native).output.as_ref(), &expected_native[..]);

        // Order B: Native singleton already warmed memo -> Custom second (memo must not suppress
        // custom hook). Also exercises a non-`'static` borrowed `Crypto` provider.
        #[derive(Debug)]
        struct BorrowedCustomCrypto<'a>(&'a AtomicUsize);
        impl Crypto for BorrowedCustomCrypto<'_> {
            fn keccak256(&self, input: &[u8]) -> [u8; 32] {
                self.0.fetch_add(1, Ordering::Relaxed);
                let mut h = ethrex_crypto::keccak::keccak_hash(input);
                h[0] ^= 0x5A;
                h
            }
        }
        let borrowed_calls = AtomicUsize::new(0);
        let custom_b = BorrowedCustomCrypto(&borrowed_calls);
        assert_eq!(
            run_canonical(&custom_b).output.as_ref(),
            &expected_custom[..]
        );
        assert_eq!(borrowed_calls.load(Ordering::Relaxed), 1);

        // Order C: Wrapper embedding `native_crypto()` while overriding `keccak256` must NOT be
        // misidentified as native, and its override must always run.
        #[derive(Debug)]
        struct NativeWrapper(&'static dyn Crypto);
        impl Crypto for NativeWrapper {
            fn keccak256(&self, input: &[u8]) -> [u8; 32] {
                let mut h = self.0.keccak256(input);
                h[0] ^= 0x5A;
                h
            }
        }
        let wrapper = NativeWrapper(native);
        let wrapper_dyn: &dyn Crypto = &wrapper;
        assert!(!wrapper_dyn.is_native_keccak256());
        assert_eq!(
            run_canonical(&wrapper).output.as_ref(),
            &expected_custom[..]
        );

        // Retained `Memory` clone cleared via `reset_for_reuse()` inside `Crypto::keccak256`:
        // owned snapshot protects the active hash input and `refresh_cached_base()` restores the
        // backing buffer so a subsequent in-bounds `MLOAD` + `RETURN` stays memory-safe.
        #[derive(Debug)]
        struct ResettingCrypto {
            should_panic: std::sync::atomic::AtomicBool,
            swap_buffer: bool,
        }
        impl Crypto for ResettingCrypto {
            fn keccak256(&self, input: &[u8]) -> [u8; 32] {
                RESET_TARGET.with(|cell| {
                    if let Some(m) = cell.borrow_mut().as_mut() {
                        if self.swap_buffer {
                            // Replace the backing Vec<u8> while the old buffer is live so the new
                            // allocation is guaranteed to sit at a distinct address.
                            let replacement = vec![0xCDu8; 32];
                            let old_buf =
                                std::mem::replace(&mut *m.buffer.borrow_mut(), replacement);
                            assert_ne!(old_buf.as_ptr().addr(), m.buffer.borrow().as_ptr().addr());
                            drop(old_buf);
                        } else {
                            m.reset_for_reuse();
                        }
                    }
                });
                #[allow(clippy::panic)]
                if self.should_panic.load(Ordering::Relaxed) {
                    panic!("simulated custom crypto panic after memory mutation");
                }
                ethrex_crypto::keccak::keccak_hash(input)
            }
        }
        let reset_bc = vec![
            0x60, 0x20, 0x5F, 0x20, // KECCAK256(0, 32)
            0x5F, 0x51, // MLOAD(0) (must safely see restored zeroed buffer, no OOB)
            0x18, // XOR
            0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3,
        ];
        let reset_code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&reset_bc),
            H256(ethrex_crypto::keccak::keccak_hash(&reset_bc)),
        );
        let mut reset_db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
            sender,
            target,
            code: reset_code.clone(),
        }));
        let mut reset_env = Environment {
            origin: sender,
            gas_limit: 200_000,
            block_gas_limit: 30_000_000,
            ..Default::default()
        };
        reset_env.config.fork = Fork::Osaka;
        let reset_crypto = ResettingCrypto {
            should_panic: std::sync::atomic::AtomicBool::new(false),
            swap_buffer: false,
        };
        let mut reset_vm = VM::new(
            reset_env.clone(),
            &mut reset_db,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &reset_crypto,
            None,
        )
        .unwrap();
        // Force canonical dispatch so this directly tests `OpKeccak256Handler`'s own refresh
        // rather than a subsequent TCO chain entry refreshing the buffer.
        reset_vm.opcode_tracer.active = true;
        reset_vm.opcode_tracer.cfg.disable_storage = true;
        reset_vm.prepare_execution().unwrap();
        let word = [0xABu8; 32];
        reset_vm
            .current_call_frame
            .memory
            .store_data(0, &word)
            .unwrap();
        RESET_TARGET.with(|cell| {
            *cell.borrow_mut() = Some(reset_vm.current_call_frame.memory.clone());
        });
        let reset_res = reset_vm.run_execution().unwrap();
        RESET_TARGET.with(|cell| {
            *cell.borrow_mut() = None;
        });
        let expected_reset_xor = {
            let mut h = ethrex_crypto::keccak::keccak_hash(word);
            for (b, w) in h.iter_mut().zip(word.iter()) {
                *b ^= *w;
            }
            h
        };
        assert_eq!(reset_res.output.as_ref(), &expected_reset_xor[..]);

        // Unwind safety: if a custom `Crypto::keccak256` replaces the shared backing `Vec<u8>`
        // (moving its allocation address) and then panics, `MemoryRefreshGuard` must refresh
        // `cached_base` to the new buffer address during unwind.
        let mut panic_db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
            sender,
            target,
            code: reset_code,
        }));
        let panic_crypto = ResettingCrypto {
            should_panic: std::sync::atomic::AtomicBool::new(true),
            swap_buffer: true,
        };
        let mut panic_vm = VM::new(
            reset_env,
            &mut panic_db,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &panic_crypto,
            None,
        )
        .unwrap();
        panic_vm.opcode_tracer.active = true;
        panic_vm.opcode_tracer.cfg.disable_storage = true;
        panic_vm.prepare_execution().unwrap();
        panic_vm
            .current_call_frame
            .memory
            .store_data(0, &word)
            .unwrap();
        let addr_before_panic = panic_vm.current_call_frame.memory.buffer_addr();
        RESET_TARGET.with(|cell| {
            *cell.borrow_mut() = Some(panic_vm.current_call_frame.memory.clone());
        });
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = panic_vm.run_execution();
        }));
        RESET_TARGET.with(|cell| {
            *cell.borrow_mut() = None;
        });
        assert!(caught.is_err(), "expected simulated crypto panic");
        let addr_after_panic = panic_vm.current_call_frame.memory.buffer_addr();
        assert_ne!(addr_before_panic, addr_after_panic);
        assert_eq!(
            panic_vm.current_call_frame.memory.cached_base.addr(),
            addr_after_panic,
            "MemoryRefreshGuard must refresh cached_base on unwind"
        );
        let recovered = panic_vm
            .current_call_frame
            .memory
            .load_range(0, 32)
            .unwrap();
        assert_eq!(recovered.as_ref(), &[0xCDu8; 32]);
        // Unwind must also rewind `pc` to `KECCAK256` (offset 3) with both operands intact on the
        // stack so clearing the panic and resuming produces the exact post-swap hash XORed with
        // `[0xCD; 32]`.
        assert_eq!(panic_vm.current_call_frame.pc, 3);
        assert_eq!(panic_vm.current_call_frame.stack.len(), 2);
        panic_crypto.should_panic.store(false, Ordering::Relaxed);
        let resumed = panic_vm.run_execution().unwrap();
        let expected_resumed_xor = {
            let mut h = ethrex_crypto::keccak::keccak_hash([0xCDu8; 32]);
            for b in &mut h {
                *b ^= 0xCD;
            }
            h
        };
        assert_eq!(resumed.output.as_ref(), &expected_resumed_xor[..]);
    }

    #[test]
    fn keccak256_custom_crypto_scratch_reuse_unwind_and_clone_write_consistency() {
        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x8001);
        let reset_env = test_osaka_env(sender);
        let word = [0xABu8; 32];

        // 1. Retained clone writing past `memory.len()` before `run_execution()` enters
        //    `KECCAK256(0, 64)`: `refresh_cached_base()` at dispatch entry truncates the unused
        //    tail back to `current_base + memory.len` so both `KECCAK256(0, 64)` and `MLOAD(32)`
        //    observe zero-initialized memory (consistent across all dispatchers).
        let clone_write_bc = vec![
            0x60, 0x40, 0x5F, 0x20, // KECCAK256(0, 64)
            0x5F, 0x52, // MSTORE(0, digest)
            0x60, 0x20, 0x51, // MLOAD(32)
            0x60, 0x20, 0x52, // MSTORE(32, word1)
            0x60, 0x40, 0x5F, 0xF3, // RETURN(0, 64)
        ];
        let clone_write_code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&clone_write_bc),
            H256(ethrex_crypto::keccak::keccak_hash(&clone_write_bc)),
        );
        let cw_tx = test_call_tx(target);
        let mut cw_db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
            sender,
            target,
            code: clone_write_code,
        }));
        let cw_custom = CustomCrypto {
            calls: AtomicUsize::new(0),
        };
        let mut cw_vm = VM::new(
            reset_env.clone(),
            &mut cw_db,
            &cw_tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &cw_custom,
            None,
        )
        .unwrap();
        cw_vm.opcode_tracer.active = true;
        cw_vm.opcode_tracer.cfg.disable_storage = true;
        cw_vm.prepare_execution().unwrap();
        cw_vm
            .current_call_frame
            .memory
            .store_data(0, &[0x11u8; 32])
            .unwrap();
        let mut retained_writer = cw_vm.current_call_frame.memory.clone();
        retained_writer.store_data(32, &[0x22u8; 32]).unwrap();
        assert_eq!(cw_vm.current_call_frame.memory.len(), 32);
        let cw_res = cw_vm.run_execution().unwrap();
        drop(retained_writer);
        let mut expected_64 = [0u8; 64];
        expected_64[..32].fill(0x11);
        let mut expected_digest = ethrex_crypto::keccak::keccak_hash(expected_64);
        expected_digest[0] ^= 0x5A;
        assert_eq!(cw_res.output.get(..32), Some(&expected_digest[..]));
        assert_eq!(cw_res.output.get(32..64), Some(&[0u8; 32][..]));

        // 2. Large (>128B) custom-provider KECCAK256 reuses `substate.keccak_scratch` across BOTH
        //    repeated hashes within a tx and across pooled transactions, verifying exact digests
        //    and exact backing-allocation reuse (same ptr and capacity).
        let large_bc = vec![
            0x60, 0x00, 0x35, 0x5F, 0x52, // mem[0x00..0x20] = CALLDATALOAD(0)
            0x61, 0x01, 0x00, 0x5F, 0x20, // d1 = KECCAK256(0, 256)
            0x60, 0x20, 0x35, 0x60, 0x20, 0x52, // mem[0x20..0x40] = CALLDATALOAD(32)
            0x61, 0x01, 0x00, 0x5F, 0x20, // d2 = KECCAK256(0, 256) (reuses scratch in-tx)
            0x60, 0x20, 0x52, // mem[0x20..0x40] = d2
            0x5F, 0x52, // mem[0x00..0x20] = d1
            0x60, 0x40, 0x5F, 0xF3, // RETURN(0, 64)
        ];
        let large_code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&large_bc),
            H256(ethrex_crypto::keccak::keccak_hash(&large_bc)),
        );
        let mut stack_pool = Vec::new();
        let mut memory_pool = Vec::new();
        let mut initcode_pool = Vec::new();
        let mut substate_pool = None;

        let mut run_large_pooled = |w0: u8, w1: u8| {
            let mut calldata = [0u8; 64];
            calldata[31] = w0;
            calldata[63] = w1;
            let large_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 0,
                max_fee_per_gas: 1,
                gas_limit: 200_000,
                to: TxKind::Call(target),
                data: Bytes::copy_from_slice(&calldata),
                ..Default::default()
            });
            let mut large_db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
                sender,
                target,
                code: large_code.clone(),
            }));
            let large_custom = CustomCrypto {
                calls: AtomicUsize::new(0),
            };
            let mut large_env = Environment {
                origin: sender,
                gas_limit: 200_000,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            large_env.config.fork = Fork::Osaka;
            let mut large_vm = VM::new_pooled_with_substate(
                large_env,
                &mut large_db,
                &large_tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &large_custom,
                None,
                &mut stack_pool,
                &mut memory_pool,
                &mut initcode_pool,
                Some(&mut substate_pool),
            )
            .unwrap();
            large_vm.opcode_tracer.active = true;
            large_vm.opcode_tracer.cfg.disable_storage = true;
            // Retain an external `Memory` clone during execution to exercise the snapshot +
            // pooled `keccak_scratch` path; drop it before `reclaim_into_with_substate`.
            let retained_clone = large_vm.current_call_frame.memory.clone();
            let res = large_vm.execute().unwrap();
            drop(retained_clone);
            assert_eq!(large_custom.calls.load(Ordering::Relaxed), 2);
            large_vm.reclaim_into_with_substate(
                &mut stack_pool,
                &mut memory_pool,
                &mut initcode_pool,
                Some(&mut substate_pool),
            );

            let mut buf1 = [0u8; 256];
            buf1[31] = w0;
            let mut expected1 = ethrex_crypto::keccak::keccak_hash(buf1);
            expected1[0] ^= 0x5A;
            let mut buf2 = buf1;
            buf2[63] = w1;
            let mut expected2 = ethrex_crypto::keccak::keccak_hash(buf2);
            expected2[0] ^= 0x5A;
            assert_eq!(res.output.get(0..32), Some(&expected1[..]));
            assert_eq!(res.output.get(32..64), Some(&expected2[..]));

            let scratch = substate_pool
                .as_ref()
                .unwrap()
                .keccak_scratch
                .lock()
                .unwrap();
            (scratch.as_ptr().addr(), scratch.capacity())
        };

        let (ptr1, cap1) = run_large_pooled(0x11, 0x22);
        assert!(cap1 >= 256);
        let (ptr2, cap2) = run_large_pooled(0x33, 0x44);
        assert_eq!(
            (ptr2, cap2),
            (ptr1, cap1),
            "pooled keccak_scratch must reuse the same allocation across transactions"
        );

        // Large (>128B) unwind safety: a panicking custom `Crypto::keccak256` on a >128B input
        // must still restore the pooled `substate.keccak_scratch` allocation via `ScratchRestore`,
        // and reclaiming a pooled VM while a host retains a `Memory` clone must detach cleanly
        // without panicking in debug builds.
        #[derive(Debug)]
        struct LargePanicCrypto {
            observed_len: AtomicUsize,
        }
        impl Crypto for LargePanicCrypto {
            fn keccak256(&self, input: &[u8]) -> [u8; 32] {
                self.observed_len.store(input.len(), Ordering::Relaxed);
                #[allow(clippy::panic)]
                {
                    panic!("simulated >128B custom crypto panic");
                }
            }
        }
        let mut large_panic_db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
            sender,
            target,
            code: large_code,
        }));
        let large_panic_crypto = LargePanicCrypto {
            observed_len: AtomicUsize::new(0),
        };
        let large_panic_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit: 200_000,
            to: TxKind::Call(target),
            data: Bytes::copy_from_slice(&word),
            ..Default::default()
        });
        let mut large_panic_vm = VM::new_pooled_with_substate(
            reset_env,
            &mut large_panic_db,
            &large_panic_tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &large_panic_crypto,
            None,
            &mut stack_pool,
            &mut memory_pool,
            &mut initcode_pool,
            Some(&mut substate_pool),
        )
        .unwrap();
        large_panic_vm.opcode_tracer.active = true;
        large_panic_vm.opcode_tracer.cfg.disable_storage = true;
        large_panic_vm.prepare_execution().unwrap();
        large_panic_vm
            .current_call_frame
            .memory
            .store_data(0, &word)
            .unwrap();
        let retained_for_reclaim = large_panic_vm.current_call_frame.memory.clone();
        let caught_large = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = large_panic_vm.run_execution();
        }));
        let err_payload = caught_large.unwrap_err();
        let msg = err_payload
            .downcast_ref::<&str>()
            .copied()
            .unwrap_or_default();
        assert_eq!(msg, "simulated >128B custom crypto panic");
        assert_eq!(large_panic_crypto.observed_len.load(Ordering::Relaxed), 256);
        let (unwind_ptr, unwind_cap) = {
            let s = large_panic_vm.substate.keccak_scratch.lock().unwrap();
            (s.as_ptr().addr(), s.capacity())
        };
        assert_eq!(
            (unwind_ptr, unwind_cap),
            (ptr1, cap1),
            "ScratchRestore must return the pooled keccak_scratch buffer on unwind"
        );
        // Reclaiming while `retained_for_reclaim` is still alive must not trigger a debug assert,
        // must leave the retained view's bytes intact, and a regrown pooled memory must read zeroes.
        large_panic_vm.reclaim_into_with_substate(
            &mut stack_pool,
            &mut memory_pool,
            &mut initcode_pool,
            Some(&mut substate_pool),
        );
        let pooled_mem = memory_pool.last_mut().unwrap();
        assert_eq!(pooled_mem.len(), 0);
        assert_eq!(pooled_mem.load_range(0, 32).unwrap().as_ref(), &[0u8; 32]);
        assert_eq!(retained_for_reclaim.copy_contents(), word);

        // 3. Zero-copy `KECCAK256` unwind rollback (NO external `Memory` clone): expanding memory
        //    from 0 -> 256 bytes and panicking inside custom `Crypto::keccak256` must roll back
        //    `memory.len`, backing buffer length, `pc`, `gas_remaining`, `stack`, and the
        //    uncommitted `opcode_tracer` step, leave `keccak_scratch` unallocated (`capacity == 0`),
        //    and produce bit-identical execution output + trace upon retry.
        {
            #[derive(Debug)]
            struct ZeroCopyPanicCrypto {
                should_panic: std::sync::atomic::AtomicBool,
            }
            impl Crypto for ZeroCopyPanicCrypto {
                fn keccak256(&self, input: &[u8]) -> [u8; 32] {
                    #[allow(clippy::panic)]
                    if self.should_panic.load(Ordering::Relaxed) {
                        panic!("simulated zero-copy keccak panic");
                    }
                    ethrex_crypto::keccak::keccak_hash(input)
                }
            }
            let zc_bc = vec![
                0x61, 0x01, 0x00, 0x5F, 0x20, // KECCAK256(0, 256) (pc = 4)
                0x5F, 0x52, // MSTORE(0, digest)
                0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
            ];
            let zc_code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&zc_bc),
                H256(ethrex_crypto::keccak::keccak_hash(&zc_bc)),
            );
            let zc_tx = test_call_tx(target);

            // Clean baseline trace without panic.
            let mut base_db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
                sender,
                target,
                code: zc_code.clone(),
            }));
            let base_crypto = ZeroCopyPanicCrypto {
                should_panic: std::sync::atomic::AtomicBool::new(false),
            };
            let mut base_vm = VM::new(
                test_osaka_env(sender),
                &mut base_db,
                &zc_tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &base_crypto,
                None,
            )
            .unwrap();
            base_vm.opcode_tracer.active = true;
            base_vm.opcode_tracer.cfg.disable_storage = true;
            base_vm.prepare_execution().unwrap();
            let base_res = base_vm.run_execution().unwrap();
            let step_key = |steps: &[ethrex_common::tracing::OpcodeStep]| {
                steps
                    .iter()
                    .map(|s| {
                        (
                            s.pc,
                            s.op,
                            s.gas,
                            s.gas_cost,
                            s.depth,
                            s.refund,
                            s.error.clone(),
                            s.stack.clone(),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            let base_steps = step_key(&base_vm.opcode_tracer.take_result().steps);

            let mut zc_db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
                sender,
                target,
                code: zc_code,
            }));
            let zc_crypto = ZeroCopyPanicCrypto {
                should_panic: std::sync::atomic::AtomicBool::new(true),
            };
            let mut zc_vm = VM::new(
                test_osaka_env(sender),
                &mut zc_db,
                &zc_tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &zc_crypto,
                None,
            )
            .unwrap();
            zc_vm.opcode_tracer.active = true;
            zc_vm.opcode_tracer.cfg.disable_storage = true;
            zc_vm.prepare_execution().unwrap();
            assert!(!zc_vm.has_external_memory_clones());
            let initial_gas = zc_vm.current_call_frame.gas_remaining;
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = zc_vm.run_execution();
            }));
            assert!(caught.is_err(), "expected simulated zero-copy keccak panic");
            assert_eq!(zc_vm.current_call_frame.memory.len(), 0);
            assert_eq!(zc_vm.current_call_frame.memory.buffer.borrow().len(), 0);
            assert_eq!(zc_vm.current_call_frame.pc, 4);
            // PUSH2 (3 gas) + PUSH0 (2 gas) = 5 gas consumed before KECCAK256.
            assert_eq!(
                zc_vm.current_call_frame.gas_remaining,
                initial_gas.checked_sub(5).unwrap()
            );
            assert_eq!(zc_vm.current_call_frame.stack.len(), 2);
            assert_eq!(zc_vm.substate.keccak_scratch.lock().unwrap().capacity(), 0);

            zc_crypto.should_panic.store(false, Ordering::Relaxed);
            let resumed = zc_vm.run_execution().unwrap();
            let resumed_steps = step_key(&zc_vm.opcode_tracer.take_result().steps);
            assert_eq!(resumed, base_res);
            assert_eq!(resumed_steps, base_steps);
            assert_eq!(zc_vm.substate.keccak_scratch.lock().unwrap().capacity(), 0);
        }
    }

    #[test]
    fn execute_precompile_isolates_caller_memory_callbacks_and_cache() {
        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x8001);
        let reset_env = test_osaka_env(sender);
        let tx = test_call_tx(target);
        let native = ethrex_crypto::native_crypto();
        let code = Code::from_bytecode_unchecked(
            Bytes::from_static(&[0x00]),
            H256(ethrex_crypto::keccak::keccak_hash([0x00])),
        );

        // 0. Reentrant `&self` callback test (100% safe Rust): even with ZERO pre-existing
        //    external `Memory` clones before `VM::execute_precompile(&self, ...)`, a custom
        //    `Crypto` provider that reentrantly borrows `&VM` from a thread-local `RefCell<VM>`,
        //    clones `current_call_frame.memory`, and calls `store_data` (forcing reallocation of
        //    the backing `Vec<u8>`) must NOT hit aliasing UB or `RefCell` borrow conflict because
        //    `execute_precompile` always releases the `CallData::CallerMemory` borrow before
        //    invoking custom `Crypto`.
        {
            let reentrant_code = Code::from_bytecode_unchecked(
                Bytes::from_static(&[0x00]),
                H256(ethrex_crypto::keccak::keccak_hash([0x00])),
            );
            thread_local! {
                static REENTRANT_VM: std::cell::RefCell<Option<VM<'static>>> =
                    const { std::cell::RefCell::new(None) };
            }
            #[derive(Debug)]
            struct ReentrantShaCrypto {
                reallocated: AtomicUsize,
            }
            impl Crypto for ReentrantShaCrypto {
                fn sha256(&self, input: &[u8]) -> [u8; 32] {
                    REENTRANT_VM.with(|cell| {
                        let borrowed = cell.borrow();
                        if let Some(vm) = borrowed.as_ref() {
                            let cloned = vm.current_call_frame.memory.clone();
                            // Swap in a separately allocated buffer while the original is still
                            // live so the new allocation is guaranteed to sit at a distinct
                            // address on every allocator.
                            let replacement = vec![0xEEu8; 4096];
                            let old_buf =
                                std::mem::replace(&mut *cloned.buffer.borrow_mut(), replacement);
                            assert_ne!(
                                old_buf.as_ptr().addr(),
                                cloned.buffer.borrow().as_ptr().addr()
                            );
                            drop(old_buf);
                            self.reallocated.fetch_add(1, Ordering::Relaxed);
                        }
                    });
                    NativeCrypto.sha256(input)
                }
            }
            let db: &'static mut GeneralizedDatabase = Box::leak(Box::new(
                GeneralizedDatabase::new(Arc::new(SingleContractDb {
                    sender,
                    target,
                    code: reentrant_code,
                })),
            ));
            let tx_static: &'static Transaction = Box::leak(Box::new(test_call_tx(target)));
            let crypto: &'static ReentrantShaCrypto = Box::leak(Box::new(ReentrantShaCrypto {
                reallocated: AtomicUsize::new(0),
            }));
            let mut vm = VM::new(
                reset_env.clone(),
                db,
                tx_static,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                crypto,
                None,
            )
            .unwrap();
            let payload = vec![0x33u8; 512];
            vm.current_call_frame
                .memory
                .store_data(0, &payload)
                .unwrap();
            assert!(!vm.has_external_memory_clones());
            let view = vm
                .current_call_frame
                .memory
                .calldata_view(0, payload.len())
                .unwrap();
            REENTRANT_VM.with(|cell| {
                *cell.borrow_mut() = Some(vm);
            });
            let mut gas = 100_000u64;
            let res = REENTRANT_VM.with(|cell| {
                let borrowed = cell.borrow();
                borrowed
                    .as_ref()
                    .unwrap()
                    .execute_precompile(
                        crate::precompiles::SHA2_256.address,
                        &view,
                        100_000,
                        &mut gas,
                    )
                    .unwrap()
            });
            REENTRANT_VM.with(|cell| {
                *cell.borrow_mut() = None;
            });
            assert!(res.is_success());
            assert_eq!(crypto.reallocated.load(Ordering::Relaxed), 1);
            assert_eq!(res.output.as_ref(), &NativeCrypto.sha256(&payload)[..]);
        }

        // Precompile callback isolation: a custom `Crypto::sha256` provider that mutates a
        // retained `Memory` clone via checked `buffer.borrow_mut()` during a `STATICCALL` to
        // precompile 0x02 receives an owned snapshot (both <=256B stack and >256B pooled scratch
        // paths) with no live `RefCell` borrow on caller memory, producing the exact SHA-256
        // digest of the pre-mutation bytes while the live memory reflects the callback's mutation.
        #[derive(Debug)]
        struct MutatingSha256Crypto {
            mutated: AtomicUsize,
        }
        impl Crypto for MutatingSha256Crypto {
            fn sha256(&self, input: &[u8]) -> [u8; 32] {
                RESET_TARGET.with(|cell| {
                    if let Some(m) = cell.borrow_mut().as_mut() {
                        let mut buf = m.buffer.borrow_mut();
                        if let Some(dst) = buf.get_mut(..32) {
                            dst.fill(0xFF);
                        }
                        self.mutated.fetch_add(1, Ordering::Relaxed);
                    }
                });
                NativeCrypto.sha256(input)
            }
        }
        for sha_len in [32usize, 300usize] {
            let len_hi = u8::try_from(sha_len >> 8).unwrap();
            let len_lo = u8::try_from(sha_len & 0xFF).unwrap();
            let sha_bc = vec![
                0x60, 0x20, 0x61, 0x02, 0x00, // retSize = 32, retOffset = 0x200
                0x61, len_hi, len_lo, 0x5F, // argsSize = sha_len, argsOffset = 0
                0x60, 0x02, // precompile 0x02 (SHA256)
                0x5A, 0xFA, // GAS; STATICCALL
                0x50, // POP ok
                0x60, 0x20, 0x61, 0x02, 0x00, 0xF3, // RETURN(0x200, 32)
            ];
            let sha_code = Code::from_bytecode_unchecked(
                Bytes::copy_from_slice(&sha_bc),
                H256(ethrex_crypto::keccak::keccak_hash(&sha_bc)),
            );
            let mut sha_db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
                sender,
                target,
                code: sha_code,
            }));
            let sha_crypto = MutatingSha256Crypto {
                mutated: AtomicUsize::new(0),
            };
            let mut sha_vm = VM::new(
                reset_env.clone(),
                &mut sha_db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &sha_crypto,
                None,
            )
            .unwrap();
            sha_vm.prepare_execution().unwrap();
            let mut input_bytes = vec![0u8; sha_len];
            for (i, b) in input_bytes.iter_mut().enumerate() {
                *b = u8::try_from((i.wrapping_mul(11).wrapping_add(3)) & 0xFF).unwrap();
            }
            sha_vm
                .current_call_frame
                .memory
                .store_data(0, &input_bytes)
                .unwrap();
            RESET_TARGET.with(|cell| {
                *cell.borrow_mut() = Some(sha_vm.current_call_frame.memory.clone());
            });
            let sha_res = sha_vm.run_execution().unwrap();
            RESET_TARGET.with(|cell| {
                *cell.borrow_mut() = None;
            });
            assert_eq!(sha_crypto.mutated.load(Ordering::Relaxed), 1);
            assert_eq!(
                sha_res.output.as_ref(),
                &NativeCrypto.sha256(&input_bytes)[..]
            );
            assert_eq!(
                sha_vm
                    .current_call_frame
                    .memory
                    .load_range(0, 32)
                    .unwrap()
                    .as_ref(),
                &[0xFFu8; 32]
            );
            if sha_len <= 256 {
                assert_eq!(sha_vm.substate.keccak_scratch.lock().unwrap().capacity(), 0);
            } else {
                // Repeating a >256B SHA256 call on the same VM must reuse `keccak_scratch` in place.
                let (pre_ptr, pre_cap) = {
                    let s = sha_vm.substate.keccak_scratch.lock().unwrap();
                    (s.as_ptr().addr(), s.capacity())
                };
                assert!(pre_cap >= sha_len);
                let view = sha_vm
                    .current_call_frame
                    .memory
                    .calldata_view(0, sha_len)
                    .unwrap();
                let retained = sha_vm.current_call_frame.memory.clone();
                let mut g = 100_000u64;
                let second = sha_vm
                    .execute_precompile(
                        crate::precompiles::SHA2_256.address,
                        &view,
                        100_000,
                        &mut g,
                    )
                    .unwrap();
                drop(retained);
                assert!(second.is_success());
                let (post_ptr, post_cap) = {
                    let s = sha_vm.substate.keccak_scratch.lock().unwrap();
                    (s.as_ptr().addr(), s.capacity())
                };
                assert_eq!((post_ptr, post_cap), (pre_ptr, pre_cap));
            }
        }

        // Valid prefix-capped `ECRECOVER` (512B caller memory, valid `v = 27` + signature +
        // trailing bytes past 128B), valid `MODEXP` on Prague & Osaka (both trailing bytes past
        // `modulus_limit` and a truncated exponent head), rejecting Osaka `MODEXP`, `BLS12_G1MSM`
        // (320B decoded under borrow), and `PrecompileCache` + `IDENTITY` / OOG `SHA2_256` with
        // an adversarial `Crypto::is_native_crypto()` hook mutating a retained `Memory` clone.
        {
            struct CachedDb {
                inner: SingleContractDb,
                cache: crate::precompiles::PrecompileCache,
            }
            impl Database for CachedDb {
                fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                    self.inner.get_account_state(addr)
                }
                fn get_storage_value(&self, a: Address, k: H256) -> Result<U256, DatabaseError> {
                    self.inner.get_storage_value(a, k)
                }
                fn get_block_hash(&self, n: u64) -> Result<H256, DatabaseError> {
                    self.inner.get_block_hash(n)
                }
                fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                    self.inner.get_chain_config()
                }
                fn get_account_code(&self, h: H256) -> Result<Code, DatabaseError> {
                    self.inner.get_account_code(h)
                }
                fn get_code_metadata(&self, h: H256) -> Result<CodeMetadata, DatabaseError> {
                    self.inner.get_code_metadata(h)
                }
                fn precompile_cache(&self) -> Option<&crate::precompiles::PrecompileCache> {
                    // Taking a checked `borrow_mut()` on the retained `Memory` clone proves
                    // `Database::precompile_cache()` runs strictly outside `CallerMemory` borrows.
                    RESET_TARGET.with(|cell| {
                        if let Some(m) = cell.borrow_mut().as_mut() {
                            let _guard = m.buffer.borrow_mut();
                        }
                    });
                    Some(&self.cache)
                }
            }

            type EcRecoverCall = ([u8; 64], u8, [u8; 32]);
            type ModExpCall = (Vec<u8>, Vec<u8>, Vec<u8>);

            #[derive(Debug)]
            struct MutatingPrecompileCrypto {
                claim_native_cache: bool,
                ecrecover_calls: AtomicUsize,
                modexp_calls: AtomicUsize,
                bls_g1msm_calls: AtomicUsize,
                is_native_calls: AtomicUsize,
                last_ecrecover: std::sync::Mutex<Option<EcRecoverCall>>,
                last_modexp: std::sync::Mutex<Option<ModExpCall>>,
            }
            impl MutatingPrecompileCrypto {
                fn mutate_retained() {
                    RESET_TARGET.with(|cell| {
                        if let Some(m) = cell.borrow_mut().as_mut() {
                            // Checked `borrow_mut()` panics deterministically if
                            // `CallData::CallerMemory` still holds a borrow.
                            let mut buf = m.buffer.borrow_mut();
                            if let Some(first) = buf.first_mut() {
                                *first ^= 0xAA;
                            }
                        }
                    });
                }
            }
            impl Crypto for MutatingPrecompileCrypto {
                fn is_native_crypto(&self) -> bool {
                    self.is_native_calls.fetch_add(1, Ordering::Relaxed);
                    // Checked `borrow_mut()` panics deterministically if `CallData::CallerMemory`
                    // still holds a borrow when `is_native_crypto()` is called.
                    RESET_TARGET.with(|cell| {
                        if let Some(m) = cell.borrow_mut().as_mut() {
                            let _guard = m.buffer.borrow_mut();
                        }
                    });
                    self.claim_native_cache
                }
                fn secp256k1_ecrecover(
                    &self,
                    sig: &[u8; 64],
                    recid: u8,
                    msg: &[u8; 32],
                ) -> Result<[u8; 32], ethrex_crypto::CryptoError> {
                    self.ecrecover_calls.fetch_add(1, Ordering::Relaxed);
                    Self::mutate_retained();
                    *self.last_ecrecover.lock().unwrap() = Some((*sig, recid, *msg));
                    NativeCrypto.secp256k1_ecrecover(sig, recid, msg)
                }
                fn modexp(
                    &self,
                    base: &[u8],
                    exp: &[u8],
                    modulus: &[u8],
                ) -> Result<Vec<u8>, ethrex_crypto::CryptoError> {
                    self.modexp_calls.fetch_add(1, Ordering::Relaxed);
                    Self::mutate_retained();
                    *self.last_modexp.lock().unwrap() =
                        Some((base.to_vec(), exp.to_vec(), modulus.to_vec()));
                    NativeCrypto.modexp(base, exp, modulus)
                }
                fn bls12_381_g1_msm(
                    &self,
                    pairs: &[(([u8; 48], [u8; 48]), [u8; 32])],
                ) -> Result<[u8; 96], ethrex_crypto::CryptoError> {
                    self.bls_g1msm_calls.fetch_add(1, Ordering::Relaxed);
                    Self::mutate_retained();
                    assert_eq!(pairs.len(), 26);
                    Ok([0u8; 96])
                }
            }

            // 1. PrecompileCache + adversarial `is_native_crypto()` hook on `IDENTITY` and OOG
            //    `SHA2_256`: neither may invoke `is_native_crypto()` while `CallerMemory` is
            //    borrowed (would panic with `BorrowMutError`).
            let mut cache_db = GeneralizedDatabase::new(Arc::new(CachedDb {
                inner: SingleContractDb {
                    sender,
                    target,
                    code: code.clone(),
                },
                cache: crate::precompiles::PrecompileCache::new(),
            }));
            let cache_crypto = MutatingPrecompileCrypto {
                claim_native_cache: true,
                ecrecover_calls: AtomicUsize::new(0),
                modexp_calls: AtomicUsize::new(0),
                bls_g1msm_calls: AtomicUsize::new(0),
                is_native_calls: AtomicUsize::new(0),
                last_ecrecover: std::sync::Mutex::new(None),
                last_modexp: std::sync::Mutex::new(None),
            };
            let mut cache_vm = VM::new(
                reset_env.clone(),
                &mut cache_db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &cache_crypto,
                None,
            )
            .unwrap();
            let id_payload = vec![0x3Cu8; 320];
            cache_vm
                .current_call_frame
                .memory
                .store_data(0, &id_payload)
                .unwrap();
            let id_view = cache_vm
                .current_call_frame
                .memory
                .calldata_view(0, id_payload.len())
                .unwrap();
            RESET_TARGET.with(|cell| {
                *cell.borrow_mut() = Some(cache_vm.current_call_frame.memory.clone());
            });
            let mut g_id = 100_000u64;
            let id_res = cache_vm
                .execute_precompile(
                    crate::precompiles::IDENTITY.address,
                    &id_view,
                    100_000,
                    &mut g_id,
                )
                .unwrap();
            assert!(id_res.is_success());
            assert_eq!(id_res.output.as_ref(), id_payload.as_slice());
            assert_eq!(cache_crypto.is_native_calls.load(Ordering::Relaxed), 0);

            let mut g_oog = 10u64;
            let oog_res = cache_vm
                .execute_precompile(
                    crate::precompiles::SHA2_256.address,
                    &id_view,
                    10,
                    &mut g_oog,
                )
                .unwrap();
            assert!(!oog_res.is_success());
            // 320B SHA2_256 is below the 512B cache threshold so `is_native_crypto()` is skipped.
            assert_eq!(cache_crypto.is_native_calls.load(Ordering::Relaxed), 0);

            // Cache-eligible 512B SHA2_256 must call `is_native_crypto()` EXACTLY ONCE (not twice).
            let sha512 = vec![0x7Au8; 512];
            cache_vm
                .current_call_frame
                .memory
                .store_data(0, &sha512)
                .unwrap();
            let sha512_view = cache_vm
                .current_call_frame
                .memory
                .calldata_view(0, sha512.len())
                .unwrap();
            let mut g_sha512 = 100_000u64;
            let sha512_res = cache_vm
                .execute_precompile(
                    crate::precompiles::SHA2_256.address,
                    &sha512_view,
                    100_000,
                    &mut g_sha512,
                )
                .unwrap();
            assert!(sha512_res.is_success());
            assert_eq!(cache_crypto.is_native_calls.load(Ordering::Relaxed), 1);

            // 4,097-byte MODEXP (> PRECOMPILE_CACHE_MAX_INPUT_BYTES) with 1-byte operands
            // (`copy_len = 99 < 4097`) must NOT bypass the cache cap or invoke `is_native_crypto()`.
            let mut over_cap_mod = vec![0u8; 4097];
            *over_cap_mod.get_mut(31).unwrap() = 1; // base_size = 1
            *over_cap_mod.get_mut(63).unwrap() = 1; // exp_size = 1
            *over_cap_mod.get_mut(95).unwrap() = 1; // mod_size = 1
            *over_cap_mod.get_mut(96).unwrap() = 2; // base = 2
            *over_cap_mod.get_mut(97).unwrap() = 3; // exp = 3
            *over_cap_mod.get_mut(98).unwrap() = 5; // modulus = 5
            cache_vm
                .current_call_frame
                .memory
                .store_data(0, &over_cap_mod)
                .unwrap();
            let over_cap_view = cache_vm
                .current_call_frame
                .memory
                .calldata_view(0, over_cap_mod.len())
                .unwrap();
            let mut g_over_cap = 100_000u64;
            let over_cap_res = cache_vm
                .execute_precompile(
                    crate::precompiles::MODEXP.address,
                    &over_cap_view,
                    100_000,
                    &mut g_over_cap,
                )
                .unwrap();
            assert!(over_cap_res.is_success());
            assert_eq!(over_cap_res.output.as_ref(), &[3u8]);
            assert_eq!(over_cap_res.gas_used, 500);
            assert_eq!(cache_crypto.is_native_calls.load(Ordering::Relaxed), 1);
            assert!(
                cache_vm
                    .db
                    .store
                    .precompile_cache()
                    .unwrap()
                    .get(
                        &crate::precompiles::MODEXP.address,
                        Fork::Osaka,
                        over_cap_mod.get(..99).unwrap(),
                    )
                    .is_none(),
                "prefix-capped MODEXP snapshot must never populate PrecompileCache under truncated key"
            );

            // Cache-eligible 512B MODEXP with trailing bytes (<= 4 KiB cap): first call populates
            // the cache under the full 512B key; second call hits the cache directly without
            // calling `crypto.modexp()` again.
            let mut cached_mod = vec![0xBBu8; 512];
            cached_mod.get_mut(0..99).unwrap().fill(0);
            *cached_mod.get_mut(31).unwrap() = 1; // base_size = 1
            *cached_mod.get_mut(63).unwrap() = 1; // exp_size = 1
            *cached_mod.get_mut(95).unwrap() = 1; // mod_size = 1
            *cached_mod.get_mut(96).unwrap() = 2; // base = 2
            *cached_mod.get_mut(97).unwrap() = 3; // exp = 3
            *cached_mod.get_mut(98).unwrap() = 5; // modulus = 5
            cache_vm
                .current_call_frame
                .memory
                .store_data(0, &cached_mod)
                .unwrap();
            let cached_mod_view = cache_vm
                .current_call_frame
                .memory
                .calldata_view(0, cached_mod.len())
                .unwrap();
            let modexp_calls_before = cache_crypto.modexp_calls.load(Ordering::Relaxed);
            let mut g_cm1 = 100_000u64;
            let cm1 = cache_vm
                .execute_precompile(
                    crate::precompiles::MODEXP.address,
                    &cached_mod_view,
                    100_000,
                    &mut g_cm1,
                )
                .unwrap();
            assert!(cm1.is_success());
            assert_eq!(cm1.output.as_ref(), &[3u8]);
            assert_eq!(
                cache_crypto.modexp_calls.load(Ordering::Relaxed),
                modexp_calls_before.saturating_add(1)
            );
            // Restore the original 512B input (since `modexp()` mutated byte 0 during the miss)
            // and re-invoke: the second call must hit the exact 512B entry inserted by `cm1`
            // without calling `crypto.modexp()` again.
            cache_vm
                .current_call_frame
                .memory
                .store_data(0, &cached_mod)
                .unwrap();
            let mut g_cm2 = 100_000u64;
            let cm2 = cache_vm
                .execute_precompile(
                    crate::precompiles::MODEXP.address,
                    &cached_mod_view,
                    100_000,
                    &mut g_cm2,
                )
                .unwrap();
            assert!(cm2.is_success());
            assert_eq!(cm2.output.as_ref(), &[3u8]);
            assert_eq!(cm2.gas_used, 500);
            assert_eq!(
                cache_crypto.modexp_calls.load(Ordering::Relaxed),
                modexp_calls_before.saturating_add(1),
                "eligible 512B MODEXP with trailing bytes must hit PrecompileCache on full key"
            );

            // Public `precompiles::execute_precompile` with a cache must NOT invoke
            // `crypto.is_native_crypto()` for `EXECUTE` or an invalid precompile address.
            RESET_TARGET.with(|cell| {
                *cell.borrow_mut() = None;
            });
            let is_native_before = cache_crypto.is_native_calls.load(Ordering::Relaxed);
            let mut g_inv = 100_000u64;
            assert!(
                crate::precompiles::execute_precompile(
                    Address::from_low_u64_be(0xDEAD),
                    &[0u8; 64],
                    &mut g_inv,
                    Fork::LStar,
                    cache_vm.db.store.precompile_cache(),
                    &cache_crypto,
                    None,
                )
                .is_err()
            );
            assert!(
                crate::precompiles::execute_precompile(
                    crate::precompiles::EXECUTE.address,
                    &[0u8; 64],
                    &mut g_inv,
                    Fork::LStar,
                    cache_vm.db.store.precompile_cache(),
                    &cache_crypto,
                    None,
                )
                .is_err()
            );
            assert_eq!(
                cache_crypto.is_native_calls.load(Ordering::Relaxed),
                is_native_before,
                "invalid address and EXECUTE must not invoke crypto.is_native_crypto()"
            );

            // 2. Valid oversized `ECRECOVER` (4097B caller memory > 4 KiB cache cap, valid
            //    `v = 27`, non-zero trailing bytes past 128B): verifies exact `(sig, recid, msg)`,
            //    recovered output, exact `ECRECOVER_COST` gas, and zero `keccak_scratch` allocation.
            let mut ec_input = vec![0xEEu8; 4097];
            let ec_msg = [0x11u8; 32];
            let mut ec_v = [0u8; 32];
            ec_v[31] = 27;
            let mut ec_sig = [0u8; 64];
            ec_sig[31] = 1; // r = 1
            ec_sig[63] = 2; // s = 2
            ec_input.get_mut(0..32).unwrap().copy_from_slice(&ec_msg);
            ec_input.get_mut(32..64).unwrap().copy_from_slice(&ec_v);
            ec_input.get_mut(64..128).unwrap().copy_from_slice(&ec_sig);
            let mut ref_ec_gas = 100_000u64;
            let expected_ec = crate::precompiles::ecrecover(
                &ec_input,
                &mut ref_ec_gas,
                Fork::Osaka,
                &NativeCrypto,
            )
            .unwrap();
            assert_eq!(expected_ec.len(), 32);

            let mut cap_db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
                sender,
                target,
                code: code.clone(),
            }));
            let cap_crypto = MutatingPrecompileCrypto {
                claim_native_cache: false,
                ecrecover_calls: AtomicUsize::new(0),
                modexp_calls: AtomicUsize::new(0),
                bls_g1msm_calls: AtomicUsize::new(0),
                is_native_calls: AtomicUsize::new(0),
                last_ecrecover: std::sync::Mutex::new(None),
                last_modexp: std::sync::Mutex::new(None),
            };
            let mut cap_vm = VM::new(
                reset_env.clone(),
                &mut cap_db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &cap_crypto,
                None,
            )
            .unwrap();
            cap_vm
                .current_call_frame
                .memory
                .store_data(0, &ec_input)
                .unwrap();
            let ec_view = cap_vm
                .current_call_frame
                .memory
                .calldata_view(0, ec_input.len())
                .unwrap();
            RESET_TARGET.with(|cell| {
                *cell.borrow_mut() = Some(cap_vm.current_call_frame.memory.clone());
            });
            let mut g_ec = 100_000u64;
            let ec_res = cap_vm
                .execute_precompile(
                    crate::precompiles::ECRECOVER.address,
                    &ec_view,
                    100_000,
                    &mut g_ec,
                )
                .unwrap();
            RESET_TARGET.with(|cell| {
                *cell.borrow_mut() = None;
            });
            assert!(ec_res.is_success());
            assert_eq!(cap_crypto.ecrecover_calls.load(Ordering::Relaxed), 1);
            assert_eq!(
                *cap_crypto.last_ecrecover.lock().unwrap(),
                Some((ec_sig, 0, ec_msg))
            );
            assert_eq!(ec_res.output, ReturnData::from_bytes(expected_ec));
            assert_eq!(g_ec, ref_ec_gas);
            assert_eq!(ec_res.gas_used, crate::gas_cost::ECRECOVER_COST);
            assert_eq!(cap_vm.substate.keccak_scratch.lock().unwrap().capacity(), 0);

            // 3. Valid `MODEXP` on BOTH Prague and Osaka:
            //    (a) 4097B caller memory (> 4 KiB cache cap) with trailing garbage past
            //        `modulus_limit = 161` (stays on stack -> zero `keccak_scratch` allocation)
            //    (b) truncated exponent head (`exp_size = 16`, calldata ends 4 bytes into exp)
            for fork in [Fork::Prague, Fork::Osaka] {
                let mut fork_env = reset_env.clone();
                fork_env.config.fork = fork;

                // (a) base=32B (value 3), exp=1B (value 5), mod=32B (value 97), + trailing garbage.
                let mut mod_trailing = vec![0xCCu8; 4097];
                mod_trailing.get_mut(0..161).unwrap().fill(0);
                *mod_trailing.get_mut(31).unwrap() = 32; // base_size = 32
                *mod_trailing.get_mut(63).unwrap() = 1; // exp_size = 1
                *mod_trailing.get_mut(95).unwrap() = 32; // mod_size = 32
                *mod_trailing.get_mut(127).unwrap() = 3; // base = 3
                *mod_trailing.get_mut(128).unwrap() = 5; // exp = 5
                *mod_trailing.get_mut(160).unwrap() = 97; // modulus = 97

                // (b) base=32B (value 2), exp=16B (truncated to 4B = [0,0,0,1], rest zero-padded),
                //     mod=32B (all zero in calldata -> padded 0 => modexp output 0).
                let mut mod_trunc = vec![0u8; 96 + 32 + 4];
                *mod_trunc.get_mut(31).unwrap() = 32; // base_size = 32
                *mod_trunc.get_mut(63).unwrap() = 16; // exp_size = 16
                *mod_trunc.get_mut(95).unwrap() = 32; // mod_size = 32
                *mod_trunc.get_mut(127).unwrap() = 2; // base = 2
                *mod_trunc.get_mut(131).unwrap() = 1; // exp[0..4] = 1, exp[4..16] = 0 (truncated)

                let (trailing_expected_gas, trunc_expected_gas) = match fork {
                    // EIP-2565 (Prague):
                    //   trailing: max_len=32 (words=4, mult=16), exp=5 (adj=2) => max(200, 16*2/3) = 200
                    //   trunc:    max_len=32 (words=4, mult=16), exp=1<<96 (adj=96) => 16*96/3 = 512
                    Fork::Prague => (200u64, 512u64),
                    // EIP-7883 (Osaka):
                    //   trailing: min_gas=500, mult=16, adj=2 => max(500, 16*2) = 500
                    //   trunc:    mult=16, adj=96 => 16*96 = 1536
                    _ => (500u64, 1536u64),
                };
                let mut trailing_expected_out = [0u8; 32];
                trailing_expected_out[31] = 49; // 3^5 mod 97 = 243 mod 97 = 49
                let trunc_expected_out = [0u8; 32]; // modulus == 0 => 32 zero bytes

                for (payload, expect_base, expect_exp, expect_mod, expect_out, expect_gas) in [
                    (
                        &mod_trailing,
                        mod_trailing.get(96..128).unwrap().to_vec(),
                        vec![5u8],
                        mod_trailing.get(129..161).unwrap().to_vec(),
                        trailing_expected_out,
                        trailing_expected_gas,
                    ),
                    (
                        &mod_trunc,
                        mod_trunc.get(96..128).unwrap().to_vec(),
                        {
                            let mut e = vec![0u8; 16];
                            *e.get_mut(3).unwrap() = 1;
                            e
                        },
                        Vec::new(),
                        trunc_expected_out,
                        trunc_expected_gas,
                    ),
                ] {
                    let mut m_db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
                        sender,
                        target,
                        code: code.clone(),
                    }));
                    let m_crypto = MutatingPrecompileCrypto {
                        claim_native_cache: false,
                        ecrecover_calls: AtomicUsize::new(0),
                        modexp_calls: AtomicUsize::new(0),
                        bls_g1msm_calls: AtomicUsize::new(0),
                        is_native_calls: AtomicUsize::new(0),
                        last_ecrecover: std::sync::Mutex::new(None),
                        last_modexp: std::sync::Mutex::new(None),
                    };
                    let mut m_vm = VM::new(
                        fork_env.clone(),
                        &mut m_db,
                        &tx,
                        crate::tracing::LevmCallTracer::disabled(),
                        VMType::L1,
                        &m_crypto,
                        None,
                    )
                    .unwrap();
                    m_vm.current_call_frame
                        .memory
                        .store_data(0, payload)
                        .unwrap();
                    let m_view = m_vm
                        .current_call_frame
                        .memory
                        .calldata_view(0, payload.len())
                        .unwrap();
                    RESET_TARGET.with(|cell| {
                        *cell.borrow_mut() = Some(m_vm.current_call_frame.memory.clone());
                    });
                    let mut g_m = 500_000u64;
                    let m_res = m_vm
                        .execute_precompile(
                            crate::precompiles::MODEXP.address,
                            &m_view,
                            500_000,
                            &mut g_m,
                        )
                        .unwrap();
                    RESET_TARGET.with(|cell| {
                        *cell.borrow_mut() = None;
                    });
                    assert!(m_res.is_success());
                    assert_eq!(m_crypto.modexp_calls.load(Ordering::Relaxed), 1);
                    assert_eq!(
                        *m_crypto.last_modexp.lock().unwrap(),
                        Some((expect_base, expect_exp, expect_mod))
                    );
                    assert_eq!(m_res.output.as_ref(), &expect_out[..]);
                    assert_eq!(m_res.gas_used, expect_gas);
                    assert_eq!(g_m, 500_000u64.saturating_sub(expect_gas));
                    assert_eq!(m_vm.substate.keccak_scratch.lock().unwrap().capacity(), 0);
                }
            }

            // 4. Rejecting Osaka `MODEXP` (base_size = 1025) skips snapshotting completely.
            let mut oversized = vec![0u8; 512];
            oversized
                .get_mut(30..32)
                .unwrap()
                .copy_from_slice(&[0x04, 0x01]);
            cap_vm
                .current_call_frame
                .memory
                .store_data(0, &oversized)
                .unwrap();
            let mod_rej_view = cap_vm
                .current_call_frame
                .memory
                .calldata_view(0, oversized.len())
                .unwrap();
            let mut g_mod = 100_000u64;
            let mod_res = cap_vm
                .execute_precompile(
                    crate::precompiles::MODEXP.address,
                    &mod_rej_view,
                    100_000,
                    &mut g_mod,
                )
                .unwrap();
            assert!(!mod_res.is_success());
            assert_eq!(cap_crypto.modexp_calls.load(Ordering::Relaxed), 0);
            assert_eq!(cap_vm.substate.keccak_scratch.lock().unwrap().capacity(), 0);

            // 5. Large `BLS12_G1MSM` (>4 KiB cache cap: 26 pairs = 4160B) decodes directly under
            //    borrow and invokes `Crypto::bls12_381_g1_msm` after releasing the borrow without
            //    touching `keccak_scratch`.
            let g1msm_input = vec![0u8; 4160];
            cap_vm
                .current_call_frame
                .memory
                .store_data(0, &g1msm_input)
                .unwrap();
            let g1msm_view = cap_vm
                .current_call_frame
                .memory
                .calldata_view(0, g1msm_input.len())
                .unwrap();
            RESET_TARGET.with(|cell| {
                *cell.borrow_mut() = Some(cap_vm.current_call_frame.memory.clone());
            });
            let mut g_bls = 500_000u64;
            let bls_res = cap_vm
                .execute_precompile(
                    crate::precompiles::BLS12_G1MSM.address,
                    &g1msm_view,
                    500_000,
                    &mut g_bls,
                )
                .unwrap();
            RESET_TARGET.with(|cell| {
                *cell.borrow_mut() = None;
            });
            assert!(bls_res.is_success());
            assert_eq!(bls_res.output.as_ref(), &[0u8; 128]);
            assert_eq!(cap_crypto.bls_g1msm_calls.load(Ordering::Relaxed), 1);
            assert_eq!(cap_vm.substate.keccak_scratch.lock().unwrap().capacity(), 0);
        }

        // EXECUTE precompile with native singleton crypto and a `StatelessValidator`: caller
        // memory's `RefCell` read borrow must be released before `StatelessValidator::verify`
        // runs, so borrowing the retained `Memory` mutably inside `verify` succeeds without panic.
        struct MutatingValidator {
            verified: AtomicUsize,
        }
        impl crate::StatelessValidator for MutatingValidator {
            fn verify(
                &self,
                _input: &ethrex_common::types::stateless_ssz::SszStatelessInput,
            ) -> Result<Vec<u8>, VMError> {
                use libssz::SszEncode;
                self.verified.fetch_add(1, Ordering::Relaxed);
                RESET_TARGET.with(|cell| {
                    if let Some(m) = cell.borrow_mut().as_mut() {
                        // Direct `borrow_mut()` would panic if `CallData::CallerMemory` still held
                        // a `RefCell` read borrow across `verify()`.
                        let mut buf = m.buffer.borrow_mut();
                        if let Some(first) = buf.first_mut() {
                            *first ^= 0xFF;
                        }
                    }
                });
                let result = ethrex_common::types::stateless_ssz::SszStatelessValidationResult {
                    new_payload_request_root: [0u8; 32],
                    successful_validation: true,
                    chain_id: 1,
                    schema_id: 0x1501,
                };
                let mut out = Vec::new();
                result.ssz_append(&mut out);
                Ok(out)
            }
        }
        let mut exec_input = ethrex_common::types::stateless_ssz::STATELESS_INPUT_SCHEMA_ID
            .to_be_bytes()
            .to_vec();
        {
            use libssz::SszEncode;
            let ssz_in = ethrex_common::types::stateless_ssz::SszStatelessInput {
                new_payload_request: ethrex_common::types::stateless_ssz::NewPayloadRequest {
                    execution_payload: ethrex_common::types::stateless_ssz::ExecutionPayload {
                        parent_hash: [0u8; 32],
                        fee_recipient: ethrex_common::types::stateless_ssz::Bytes20([0u8; 20]),
                        state_root: [0u8; 32],
                        receipts_root: [0u8; 32],
                        logs_bloom: vec![0u8; 256].try_into().unwrap(),
                        prev_randao: [0u8; 32],
                        block_number: 1,
                        gas_limit: 100_000,
                        gas_used: 0,
                        timestamp: 1_000_000,
                        extra_data: Vec::new().try_into().unwrap(),
                        base_fee_per_gas: [0u8; 32],
                        block_hash: [0u8; 32],
                        transactions: Vec::new().into(),
                        withdrawals: Vec::new().into(),
                        blob_gas_used: 0,
                        excess_blob_gas: 0,
                        slot_number: 0,
                        block_access_list: Vec::new().into(),
                    },
                    versioned_hashes: Default::default(),
                    parent_beacon_block_root: [0u8; 32],
                    execution_requests: ethrex_common::types::stateless_ssz::ExecutionRequests {
                        deposits: Vec::new().into(),
                        withdrawals: Vec::new().into(),
                        consolidations: Vec::new().into(),
                        builder_deposits: Vec::new().into(),
                        builder_exits: Vec::new().into(),
                    },
                },
                witness: ethrex_common::types::stateless_ssz::SszExecutionWitness {
                    state: Vec::new().into(),
                    codes: Vec::new().into(),
                    headers: Vec::new().try_into().unwrap(),
                },
                chain_id: 1,
            };
            ssz_in.ssz_append(&mut exec_input);
        }
        let mut exec_db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
            sender,
            target,
            code,
        }));
        let mut exec_env = reset_env;
        exec_env.config.fork = Fork::LStar;
        exec_env.gas_limit = 5_000_000;
        let validator = MutatingValidator {
            verified: AtomicUsize::new(0),
        };
        let mut exec_vm = VM::new(
            exec_env,
            &mut exec_db,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            native,
            Some(&validator),
        )
        .unwrap();
        exec_vm
            .current_call_frame
            .memory
            .store_data(0, &exec_input)
            .unwrap();
        let exec_calldata = exec_vm
            .current_call_frame
            .memory
            .calldata_view(0, exec_input.len())
            .unwrap();
        RESET_TARGET.with(|cell| {
            *cell.borrow_mut() = Some(exec_vm.current_call_frame.memory.clone());
        });
        let mut exec_gas = 5_000_000u64;
        let exec_res = exec_vm
            .execute_precompile(
                crate::precompiles::EXECUTE.address,
                &exec_calldata,
                5_000_000,
                &mut exec_gas,
            )
            .unwrap();
        RESET_TARGET.with(|cell| {
            *cell.borrow_mut() = None;
        });
        assert!(exec_res.is_success());
        assert_eq!(validator.verified.load(Ordering::Relaxed), 1);
        assert_eq!(
            exec_vm.substate.keccak_scratch.lock().unwrap().capacity(),
            0
        );

        // Rejected `EXECUTE` (bad schema ID, >256B caller memory) also decodes directly under
        // borrow with zero `keccak_scratch` allocation.
        let bad_exec = vec![0xFFu8; 512];
        exec_vm
            .current_call_frame
            .memory
            .store_data(0, &bad_exec)
            .unwrap();
        let bad_exec_view = exec_vm
            .current_call_frame
            .memory
            .calldata_view(0, bad_exec.len())
            .unwrap();
        let mut bad_exec_gas = 5_000_000u64;
        let bad_exec_res = exec_vm
            .execute_precompile(
                crate::precompiles::EXECUTE.address,
                &bad_exec_view,
                5_000_000,
                &mut bad_exec_gas,
            )
            .unwrap();
        assert!(!bad_exec_res.is_success());
        assert_eq!(validator.verified.load(Ordering::Relaxed), 1);
        assert_eq!(
            exec_vm.substate.keccak_scratch.lock().unwrap().capacity(),
            0
        );

        // CALL-site fork/VM-type gating:
        // (a) STATICCALL to BLS12_G1MSM (0x0C) is a no-op empty-account call on Cancun, and
        //     activates the precompile on Prague (returning 128 zero bytes with exact gas).
        // (b) STATICCALL to EXECUTE (0x0101) runs on L1 LStar (invoking `StatelessValidator`) and
        //     is excluded on L2 LStar (treated as an empty account; validator not invoked).
        let call_bls_bc = vec![
            0x60, 0x80, 0x61, 0x02, 0x00, // retSize = 128, retOffset = 0x200
            0x61, 0x01, 0x40, 0x5F, // argsSize = 320, argsOffset = 0
            0x60, 0x0C, // BLS12_G1MSM (0x0C)
            0x5A, 0xFA, // GAS; STATICCALL
            0x50, // POP ok
            0x3D, 0x5F, 0x52, // RETURNDATASIZE -> mem[0..32]
            0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
        ];
        let call_bls_code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&call_bls_bc),
            H256(ethrex_crypto::keccak::keccak_hash(&call_bls_bc)),
        );
        #[derive(Debug)]
        struct BlsOnlyCrypto(AtomicUsize);
        impl Crypto for BlsOnlyCrypto {
            fn bls12_381_g1_msm(
                &self,
                _pairs: &[(([u8; 48], [u8; 48]), [u8; 32])],
            ) -> Result<[u8; 96], ethrex_crypto::CryptoError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok([0u8; 96])
            }
        }
        for (fork, expect_active) in [(Fork::Cancun, false), (Fork::Prague, true)] {
            let mut db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
                sender,
                target,
                code: call_bls_code.clone(),
            }));
            let bls_crypto = BlsOnlyCrypto(AtomicUsize::new(0));
            let mut env = Environment {
                origin: sender,
                gas_limit: 500_000,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            env.config.fork = fork;
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &bls_crypto,
                None,
            )
            .unwrap();
            let res = vm.execute().unwrap();
            let ret_len = U256::from_big_endian(&res.output);
            assert_eq!(ret_len, U256::from(if expect_active { 128 } else { 0 }));
            assert_eq!(
                bls_crypto.0.load(Ordering::Relaxed),
                usize::from(expect_active)
            );
            assert_eq!(vm.substate.keccak_scratch.lock().unwrap().capacity(), 0);
        }

        let exec_len_hi = u8::try_from(exec_input.len() >> 8).unwrap();
        let exec_len_lo = u8::try_from(exec_input.len() & 0xFF).unwrap();
        let call_exec_bc = vec![
            0x60,
            0x00,
            0x5F, // retSize = 0, retOffset = 0
            0x61,
            exec_len_hi,
            exec_len_lo,
            0x5F, // argsSize, argsOffset = 0
            0x61,
            0x01,
            0x01, // EXECUTE (0x0101)
            0x5A,
            0xFA, // GAS; STATICCALL
            0x50, // POP ok
            0x3D,
            0x5F,
            0x52, // RETURNDATASIZE -> mem[0..32]
            0x60,
            0x20,
            0x5F,
            0xF3, // RETURN(0, 32)
        ];
        let call_exec_code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&call_exec_bc),
            H256(ethrex_crypto::keccak::keccak_hash(&call_exec_bc)),
        );
        let exec_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit: 5_000_000,
            to: TxKind::Call(target),
            ..Default::default()
        });
        for (vm_type, expect_active) in
            [(VMType::L1, true), (VMType::L2(Default::default()), false)]
        {
            let mut db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
                sender,
                target,
                code: call_exec_code.clone(),
            }));
            let val = MutatingValidator {
                verified: AtomicUsize::new(0),
            };
            let mut env = Environment {
                origin: sender,
                gas_limit: 5_000_000,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            env.config.fork = Fork::LStar;
            let mut vm = VM::new(
                env,
                &mut db,
                &exec_tx,
                crate::tracing::LevmCallTracer::disabled(),
                vm_type,
                native,
                Some(&val),
            )
            .unwrap();
            vm.prepare_execution().unwrap();
            vm.current_call_frame
                .memory
                .store_data(0, &exec_input)
                .unwrap();
            RESET_TARGET.with(|cell| {
                *cell.borrow_mut() = Some(vm.current_call_frame.memory.clone());
            });
            let res = vm.run_execution().unwrap();
            RESET_TARGET.with(|cell| {
                *cell.borrow_mut() = None;
            });
            let ret_len = U256::from_big_endian(&res.output);
            if expect_active {
                assert!(ret_len > U256::zero());
                assert_eq!(val.verified.load(Ordering::Relaxed), 1);
            } else {
                assert_eq!(ret_len, U256::zero());
                assert_eq!(val.verified.load(Ordering::Relaxed), 0);
            }
            assert_eq!(vm.substate.keccak_scratch.lock().unwrap().capacity(), 0);
        }
    }

    #[test]
    fn precompile_bls12_split_decode_isolation_zero_copy_and_fork_cache_scoping() {
        struct EmptyDb {
            sender: Address,
            target: Address,
            code: Code,
            cache: Option<crate::precompiles::PrecompileCache>,
        }
        impl Database for EmptyDb {
            fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                if addr == self.sender {
                    return Ok(AccountState {
                        nonce: 0,
                        balance: U256::from(10u64.pow(18)),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: *EMPTY_KECCAK_HASH,
                    });
                }
                if addr == self.target {
                    return Ok(AccountState {
                        nonce: 1,
                        balance: U256::zero(),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: self.code.hash,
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
                    Ok(self.code.clone())
                } else {
                    Ok(Code::default())
                }
            }
            fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                Ok(CodeMetadata {
                    length: if code_hash == self.code.hash {
                        u64::try_from(self.code.len()).unwrap_or_default()
                    } else {
                        0
                    },
                })
            }
            fn precompile_cache(&self) -> Option<&crate::precompiles::PrecompileCache> {
                self.cache.as_ref()
            }
        }

        thread_local! {
            static BLS_MEM: std::cell::RefCell<Option<crate::memory::Memory>> =
                const { std::cell::RefCell::new(None) };
        }

        #[derive(Debug)]
        struct BlsMutatingCrypto {
            g1msm_calls: AtomicUsize,
            g2add_calls: AtomicUsize,
            g2msm_calls: AtomicUsize,
            pairing_calls: AtomicUsize,
            sha256_calls: AtomicUsize,
            keccak_calls: AtomicUsize,
        }
        impl BlsMutatingCrypto {
            fn checked_borrow_mut() {
                BLS_MEM.with(|cell| {
                    if let Some(m) = cell.borrow_mut().as_mut() {
                        let mut buf = m.buffer.borrow_mut();
                        if let Some(first) = buf.first_mut() {
                            *first ^= 0x55;
                        }
                    }
                });
            }
        }
        impl Crypto for BlsMutatingCrypto {
            fn keccak256(&self, input: &[u8]) -> [u8; 32] {
                self.keccak_calls.fetch_add(1, Ordering::Relaxed);
                NativeCrypto.keccak256(input)
            }
            fn sha256(&self, input: &[u8]) -> [u8; 32] {
                self.sha256_calls.fetch_add(1, Ordering::Relaxed);
                NativeCrypto.sha256(input)
            }
            fn bls12_381_g1_msm(
                &self,
                pairs: &[(([u8; 48], [u8; 48]), [u8; 32])],
            ) -> Result<[u8; 96], ethrex_crypto::CryptoError> {
                self.g1msm_calls.fetch_add(1, Ordering::Relaxed);
                Self::checked_borrow_mut();
                assert_eq!(pairs.len(), 26);
                Ok([0x11u8; 96])
            }
            fn bls12_381_g2_add(
                &self,
                _a: ([u8; 48], [u8; 48], [u8; 48], [u8; 48]),
                _b: ([u8; 48], [u8; 48], [u8; 48], [u8; 48]),
            ) -> Result<[u8; 192], ethrex_crypto::CryptoError> {
                self.g2add_calls.fetch_add(1, Ordering::Relaxed);
                Self::checked_borrow_mut();
                Ok([0x22u8; 192])
            }
            fn bls12_381_g2_msm(
                &self,
                pairs: &[(([u8; 48], [u8; 48], [u8; 48], [u8; 48]), [u8; 32])],
            ) -> Result<[u8; 192], ethrex_crypto::CryptoError> {
                self.g2msm_calls.fetch_add(1, Ordering::Relaxed);
                Self::checked_borrow_mut();
                assert_eq!(pairs.len(), 15);
                Ok([0x33u8; 192])
            }
            fn bls12_381_pairing_check(
                &self,
                pairs: &[(
                    ([u8; 48], [u8; 48]),
                    ([u8; 48], [u8; 48], [u8; 48], [u8; 48]),
                )],
            ) -> Result<bool, ethrex_crypto::CryptoError> {
                self.pairing_calls.fetch_add(1, Ordering::Relaxed);
                Self::checked_borrow_mut();
                assert_eq!(pairs.len(), 11);
                Ok(true)
            }
        }

        let sender = Address::from_low_u64_be(0x2001);
        let target = Address::from_low_u64_be(0x9001);
        let keccak_512_bc = vec![
            0x61, 0x02, 0x00, 0x5F, 0x20, // KECCAK256(0, 512)
            0x5F, 0x52, 0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
        ];
        let code = Code::from_bytecode_unchecked(
            Bytes::copy_from_slice(&keccak_512_bc),
            H256(ethrex_crypto::keccak::keccak_hash(&keccak_512_bc)),
        );
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: 0,
            max_fee_per_gas: 1,
            gas_limit: 500_000,
            to: TxKind::Call(target),
            ..Default::default()
        });
        let make_env = |fork: Fork| {
            let mut env = Environment {
                origin: sender,
                gas_limit: 500_000,
                block_gas_limit: 30_000_000,
                ..Default::default()
            };
            env.config.fork = fork;
            env
        };

        // 1. Large (>4 KiB cache cap) split BLS12 decode branches (`G1MSM`, `G2MSM`,
        //    `PAIRING_CHECK`) under an externally retained `Memory` clone: each must release the
        //    `CallerMemory` borrow before invoking `Crypto` (checked `borrow_mut()`), match direct
        //    `precompiles::execute_precompile` output and exact gas, and leave `keccak_scratch`
        //    unallocated (`capacity == 0`). Plus `BLS12_G2ADD` (512B) stays zero-copy via
        //    `execute_precompile_exclusive` (no external clone) and releases borrow under
        //    `execute_precompile` (with external clone).
        let crypto = BlsMutatingCrypto {
            g1msm_calls: AtomicUsize::new(0),
            g2add_calls: AtomicUsize::new(0),
            g2msm_calls: AtomicUsize::new(0),
            pairing_calls: AtomicUsize::new(0),
            sha256_calls: AtomicUsize::new(0),
            keccak_calls: AtomicUsize::new(0),
        };
        let mut db = GeneralizedDatabase::new(Arc::new(EmptyDb {
            sender,
            target,
            code: code.clone(),
            cache: None,
        }));
        let mut vm = VM::new(
            make_env(Fork::Prague),
            &mut db,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &crypto,
            None,
        )
        .unwrap();

        let bls_split_cases = [
            (crate::precompiles::BLS12_G1MSM.address, 4160usize),
            (crate::precompiles::BLS12_G2MSM.address, 4320usize),
            (crate::precompiles::BLS12_PAIRING_CHECK.address, 4224usize),
        ];
        for (addr, input_len) in bls_split_cases {
            let input = vec![0u8; input_len];
            let mut direct_gas = 5_000_000u64;
            let direct_out = crate::precompiles::execute_precompile(
                addr,
                &input,
                &mut direct_gas,
                Fork::Prague,
                None,
                &crypto,
                None,
            )
            .unwrap();
            let direct_used = 5_000_000u64.saturating_sub(direct_gas);

            vm.current_call_frame.memory.store_data(0, &input).unwrap();
            let view = vm
                .current_call_frame
                .memory
                .calldata_view(0, input_len)
                .unwrap();
            BLS_MEM.with(|cell| {
                *cell.borrow_mut() = Some(vm.current_call_frame.memory.clone());
            });
            let mut vm_gas = 5_000_000u64;
            let vm_res = vm
                .execute_precompile(addr, &view, 5_000_000, &mut vm_gas)
                .unwrap();
            BLS_MEM.with(|cell| {
                *cell.borrow_mut() = None;
            });
            assert!(vm_res.is_success());
            assert_eq!(vm_res.output, ReturnData::from_bytes(direct_out));
            assert_eq!(vm_res.gas_used, direct_used);
            assert_eq!(vm_gas, direct_gas);
            assert_eq!(vm.substate.keccak_scratch.lock().unwrap().capacity(), 0);
        }
        // `BLS12_G2ADD` (512B): zero-copy via `execute_precompile_exclusive` (no external clone).
        {
            let g2add_input = vec![0u8; 512];
            let mut direct_gas = 500_000u64;
            let direct_out = crate::precompiles::execute_precompile(
                crate::precompiles::BLS12_G2ADD.address,
                &g2add_input,
                &mut direct_gas,
                Fork::Prague,
                None,
                &crypto,
                None,
            )
            .unwrap();
            let direct_used = 500_000u64.saturating_sub(direct_gas);
            vm.current_call_frame
                .memory
                .store_data(0, &g2add_input)
                .unwrap();
            let view = vm
                .current_call_frame
                .memory
                .calldata_view(0, g2add_input.len())
                .unwrap();
            let mut excl_gas = 500_000u64;
            let excl_res = vm
                .execute_precompile_exclusive(
                    crate::precompiles::BLS12_G2ADD.address,
                    view,
                    500_000,
                    &mut excl_gas,
                )
                .unwrap();
            assert!(excl_res.is_success());
            assert_eq!(excl_res.output, ReturnData::from_bytes(direct_out));
            assert_eq!(excl_res.gas_used, direct_used);
            assert_eq!(excl_gas, direct_gas);
            assert_eq!(vm.substate.keccak_scratch.lock().unwrap().capacity(), 0);
        }
        assert_eq!(crypto.g1msm_calls.load(Ordering::Relaxed), 2);
        assert_eq!(crypto.g2add_calls.load(Ordering::Relaxed), 2);
        assert_eq!(crypto.g2msm_calls.load(Ordering::Relaxed), 2);
        assert_eq!(crypto.pairing_calls.load(Ordering::Relaxed), 2);

        // 2. Custom `Crypto` with no external `Memory` clones (models zkVM guest providers such
        //    as ZisK/SP1/OpenVM):
        //    - Ordinary EVM precompile calls via `&mut VM` (`execute_precompile_exclusive` /
        //      `STATICCALL` to `SHA2_256`) AND `KECCAK256` both execute zero-copy directly from
        //      caller memory with zero `keccak_scratch` allocation (`capacity == 0`).
        //    - Direct public `execute_precompile(&self)` calls snapshot via pooled `keccak_scratch`
        //      (required for `&self` reentrancy soundness) and reuse it in place.
        let sha_payload = vec![0x42u8; 512];
        vm.current_call_frame
            .memory
            .store_data(0, &sha_payload)
            .unwrap();
        let sha_view = vm
            .current_call_frame
            .memory
            .calldata_view(0, sha_payload.len())
            .unwrap();
        let mut g_sha_excl = 500_000u64;
        let sha_excl_res = vm
            .execute_precompile_exclusive(
                crate::precompiles::SHA2_256.address,
                sha_view,
                500_000,
                &mut g_sha_excl,
            )
            .unwrap();
        assert!(sha_excl_res.is_success());
        assert_eq!(
            sha_excl_res.output.as_ref(),
            &NativeCrypto.sha256(&sha_payload)[..]
        );
        assert_eq!(crypto.sha256_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            vm.substate.keccak_scratch.lock().unwrap().capacity(),
            0,
            "exclusive &mut VM precompile dispatch must stay zero-copy for zkVM guests"
        );

        let sha_view = vm
            .current_call_frame
            .memory
            .calldata_view(0, sha_payload.len())
            .unwrap();
        let mut g_sha = 500_000u64;
        let sha_res = vm
            .execute_precompile(
                crate::precompiles::SHA2_256.address,
                &sha_view,
                500_000,
                &mut g_sha,
            )
            .unwrap();
        assert!(sha_res.is_success());
        assert_eq!(sha_res.output, sha_excl_res.output);
        assert_eq!(crypto.sha256_calls.load(Ordering::Relaxed), 2);
        let (sha_ptr, sha_cap) = {
            let s = vm.substate.keccak_scratch.lock().unwrap();
            (s.as_ptr().addr(), s.capacity())
        };
        assert!(sha_cap >= sha_payload.len());
        let mut g_sha2 = 500_000u64;
        let sha_res2 = vm
            .execute_precompile(
                crate::precompiles::SHA2_256.address,
                &sha_view,
                500_000,
                &mut g_sha2,
            )
            .unwrap();
        assert!(sha_res2.is_success());
        assert_eq!(sha_res2.output, sha_res.output);
        let (sha_ptr2, sha_cap2) = {
            let s = vm.substate.keccak_scratch.lock().unwrap();
            (s.as_ptr().addr(), s.capacity())
        };
        assert_eq!((sha_ptr2, sha_cap2), (sha_ptr, sha_cap));

        let mut k_db = GeneralizedDatabase::new(Arc::new(EmptyDb {
            sender,
            target,
            code: code.clone(),
            cache: None,
        }));
        let mut k_vm = VM::new(
            make_env(Fork::Osaka),
            &mut k_db,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &crypto,
            None,
        )
        .unwrap();
        k_vm.opcode_tracer.active = true;
        k_vm.opcode_tracer.cfg.disable_storage = true;
        let k_res = k_vm.execute().unwrap();
        assert_eq!(
            k_res.output.as_ref(),
            &NativeCrypto.keccak256(&[0u8; 512])[..]
        );
        assert_eq!(crypto.keccak_calls.load(Ordering::Relaxed), 1);
        assert_eq!(k_vm.substate.keccak_scratch.lock().unwrap().capacity(), 0);

        // 3. Cross-fork `PrecompileCache` isolation: sharing one `PrecompileCache` across Prague
        //    and Osaka must NEVER serve a Prague 200-gas MODEXP entry to an Osaka 500-gas call.
        let shared_db = Arc::new(EmptyDb {
            sender,
            target,
            code,
            cache: Some(crate::precompiles::PrecompileCache::new()),
        });
        let mut modexp_small = vec![0u8; 99];
        *modexp_small.get_mut(31).unwrap() = 1;
        *modexp_small.get_mut(63).unwrap() = 1;
        *modexp_small.get_mut(95).unwrap() = 1;
        *modexp_small.get_mut(96).unwrap() = 2;
        *modexp_small.get_mut(97).unwrap() = 3;
        *modexp_small.get_mut(98).unwrap() = 5;

        let shared_cache = shared_db.cache.as_ref().unwrap();
        assert!(
            shared_cache
                .get(
                    &crate::precompiles::MODEXP.address,
                    Fork::Prague,
                    &modexp_small
                )
                .is_none()
        );
        assert!(
            shared_cache
                .get(
                    &crate::precompiles::MODEXP.address,
                    Fork::Osaka,
                    &modexp_small
                )
                .is_none()
        );

        for (fork, expected_gas) in [(Fork::Prague, 200u64), (Fork::Osaka, 500u64)] {
            let mut db_f = GeneralizedDatabase::new(shared_db.clone());
            let mut vm_f = VM::new(
                make_env(fork),
                &mut db_f,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            vm_f.current_call_frame
                .memory
                .store_data(0, &modexp_small)
                .unwrap();
            let view = vm_f
                .current_call_frame
                .memory
                .calldata_view(0, modexp_small.len())
                .unwrap();
            let retained = vm_f.current_call_frame.memory.clone();
            let mut g = 100_000u64;
            let res = vm_f
                .execute_precompile(crate::precompiles::MODEXP.address, &view, 100_000, &mut g)
                .unwrap();
            drop(retained);
            assert!(res.is_success());
            assert_eq!(res.output.as_ref(), &[3u8]);
            assert_eq!(res.gas_used, expected_gas);
            assert_eq!(
                shared_cache.get(&crate::precompiles::MODEXP.address, fork, &modexp_small),
                Some((Bytes::from_static(&[3u8]), expected_gas)),
                "{fork:?} call must populate its fork-scoped PrecompileCache entry"
            );
            if fork == Fork::Prague {
                assert!(
                    shared_cache
                        .get(
                            &crate::precompiles::MODEXP.address,
                            Fork::Osaka,
                            &modexp_small
                        )
                        .is_none(),
                    "Prague entry must not populate Osaka cache key"
                );
            }
        }
        assert_eq!(
            shared_cache.get(
                &crate::precompiles::MODEXP.address,
                Fork::Prague,
                &modexp_small
            ),
            Some((Bytes::from_static(&[3u8]), 200u64))
        );
        assert_eq!(
            shared_cache.get(
                &crate::precompiles::MODEXP.address,
                Fork::Osaka,
                &modexp_small
            ),
            Some((Bytes::from_static(&[3u8]), 500u64))
        );

        // 4. `KECCAK256` preserves the 32-bit operand limit (`offset = 2^32, len = 1` ->
        //    `VeryLargeNumber` before charging gas), prices `offset = u32::MAX, len = 1` as
        //    `OutOfGas` on both 32-bit and 64-bit hosts with non-zero struct-log `gasCost`, and
        //    `CallFrame::increase_consumed_gas` cleanly rejects costs > i64::MAX (`offset = 2^41`)
        //    without wrapping signed `gas_remaining` or panicking.
        {
            // PUSH1 0x01, PUSH5 0x0100000000 (2^32), KECCAK256, STOP -> VeryLargeNumber
            let keccak_vln = vec![0x60, 0x01, 0x64, 0x01, 0x00, 0x00, 0x00, 0x00, 0x20, 0x00];
            let mut vln_db = GeneralizedDatabase::new(Arc::new(EmptyDb {
                sender,
                target,
                code: Code::from_bytecode(Bytes::from(keccak_vln), &NativeCrypto),
                cache: None,
            }));
            let mut vln_vm = VM::new(
                make_env(Fork::Osaka),
                &mut vln_db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            let vln_res = vln_vm.execute().unwrap();
            assert!(
                matches!(
                    vln_res.result,
                    crate::errors::TxResult::Revert(VMError::ExceptionalHalt(
                        crate::errors::ExceptionalHalt::VeryLargeNumber
                    ))
                ),
                "KECCAK256 offset = 2^32 must halt with VeryLargeNumber, got {:?}",
                vln_res.result
            );

            // PUSH1 0x01, PUSH4 0xffffffff, KECCAK256, STOP -> OutOfGas
            let keccak_u32max = vec![0x60, 0x01, 0x63, 0xff, 0xff, 0xff, 0xff, 0x20, 0x00];
            let mut huge_db = GeneralizedDatabase::new(Arc::new(EmptyDb {
                sender,
                target,
                code: Code::from_bytecode(Bytes::from(keccak_u32max), &NativeCrypto),
                cache: None,
            }));
            let mut huge_vm = VM::new(
                make_env(Fork::Osaka),
                &mut huge_db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NativeCrypto,
                None,
            )
            .unwrap();
            huge_vm.opcode_tracer.active = true;
            huge_vm.opcode_tracer.cfg.disable_storage = true;
            let res = huge_vm.execute().unwrap();
            assert!(
                matches!(
                    res.result,
                    crate::errors::TxResult::Revert(VMError::ExceptionalHalt(
                        crate::errors::ExceptionalHalt::OutOfGas
                    ))
                ),
                "KECCAK256 offset = u32::MAX, len = 1 must fail with OutOfGas, got {:?}",
                res.result
            );
            let steps = huge_vm.opcode_tracer.take_result().steps;
            let last = steps.last().unwrap();
            assert!(
                last.gas_cost > 0,
                "OOG step must report non-zero gas_cost, got {:?}",
                last
            );

            // Direct `expansion_cost_u64` + `CallFrame::increase_consumed_gas` check: cost > i64::MAX
            // must reject with `OutOfGas` and clamp `gas_remaining` negative (never wrap positive).
            let huge_cost = crate::memory::expansion_cost_u64(1u64 << 41, 0).unwrap();
            assert!(huge_cost > u64::try_from(i64::MAX).unwrap());
            huge_vm.current_call_frame.gas_remaining = 1_000_000;
            assert_eq!(
                huge_vm.current_call_frame.increase_consumed_gas(huge_cost),
                Err(crate::errors::ExceptionalHalt::OutOfGas)
            );
            assert!(huge_vm.current_call_frame.gas_remaining < 0);
        }

        // 5. `KECCAK256` with an external `Memory` clone: if the custom `Crypto::keccak256` hook
        //    calls `next_memory()` on its retained clone and writes bytes, the frame's memory has
        //    already expanded before the callback runs so `next_memory()` starts past `end` and
        //    subsequent `MLOAD` reads zeros matching the hashed zeros.
        {
            thread_local! {
                static NEXT_MEM_CLONE: core::cell::RefCell<Option<crate::memory::Memory>> =
                    const { core::cell::RefCell::new(None) };
            }
            #[derive(Debug)]
            struct NextMemWriterCrypto;
            impl ethrex_crypto::Crypto for NextMemWriterCrypto {
                fn keccak256(&self, input: &[u8]) -> [u8; 32] {
                    NEXT_MEM_CLONE.with(|cell| {
                        if let Some(m) = cell.borrow().as_ref() {
                            let mut child = m.next_memory();
                            let _ = child.store_data(0, &[0xCCu8; 32]);
                        }
                    });
                    NativeCrypto.keccak256(input)
                }
            }
            // PUSH1 32, PUSH1 0, KECCAK256, PUSH1 0, MSTORE, PUSH1 0, MLOAD,
            // PUSH1 32, MSTORE, PUSH1 64, PUSH1 0, RETURN
            // Wait: read word at offset 32 (newly expanded by KECCAK256 over [32..64]):
            // PUSH1 32, PUSH1 32, KECCAK256, PUSH1 0, MSTORE, PUSH1 32, MLOAD,
            // PUSH1 64, MSTORE, PUSH1 96, PUSH1 0, RETURN
            let bc = vec![
                0x60, 0x20, 0x60, 0x20, 0x20, // KECCAK256(32, 32)
                0x60, 0x00, 0x52, // MSTORE(0, hash)
                0x60, 0x20, 0x51, // MLOAD(32)
                0x60, 0x40, 0x52, // MSTORE(64, word_at_32)
                0x60, 0x60, 0x60, 0x00, 0xf3, // RETURN(0, 96)
            ];
            let mut nm_db = GeneralizedDatabase::new(Arc::new(EmptyDb {
                sender,
                target,
                code: Code::from_bytecode(Bytes::from(bc), &NativeCrypto),
                cache: None,
            }));
            let mut nm_vm = VM::new(
                make_env(Fork::Osaka),
                &mut nm_db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &NextMemWriterCrypto,
                None,
            )
            .unwrap();
            NEXT_MEM_CLONE.with(|cell| {
                *cell.borrow_mut() = Some(nm_vm.current_call_frame.memory.clone());
            });
            let res = nm_vm.execute().unwrap();
            NEXT_MEM_CLONE.with(|cell| {
                *cell.borrow_mut() = None;
            });
            assert!(res.is_success());
            let zero_hash = NativeCrypto.keccak256(&[0u8; 32]);
            assert_eq!(res.output.get(0..32), Some(&zero_hash[..]));
            assert_eq!(
                res.output.get(64..96),
                Some(&[0u8; 32][..]),
                "callback next_memory() writes must not land inside frame's KECCAK256 expansion"
            );
        }

        // 6. Cache callbacks (`Database::precompile_cache()` and `Crypto::is_native_crypto()`)
        //    mutating or truncating a retained `Memory` clone must NOT change precompile calldata
        //    or turn the call into an `InternalError` (calldata is captured before either runs).
        {
            thread_local! {
                static CACHE_CB_MEM: core::cell::RefCell<Option<crate::memory::Memory>> =
                    const { core::cell::RefCell::new(None) };
            }
            struct TruncatingCacheDb {
                sender: Address,
                target: Address,
                code: Code,
                cache: crate::precompiles::PrecompileCache,
            }
            impl Database for TruncatingCacheDb {
                fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                    if addr == self.sender {
                        Ok(AccountState {
                            balance: U256::from(1_000_000_000_000_000_000u64),
                            ..Default::default()
                        })
                    } else if addr == self.target {
                        Ok(AccountState {
                            code_hash: self.code.hash,
                            ..Default::default()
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
                fn get_account_code(&self, h: H256) -> Result<Code, DatabaseError> {
                    if h == self.code.hash {
                        Ok(self.code.clone())
                    } else {
                        Ok(Code::default())
                    }
                }
                fn get_code_metadata(&self, h: H256) -> Result<CodeMetadata, DatabaseError> {
                    Ok(CodeMetadata {
                        length: if h == self.code.hash {
                            u64::try_from(self.code.code().len()).unwrap()
                        } else {
                            0
                        },
                    })
                }
                fn precompile_cache(&self) -> Option<&crate::precompiles::PrecompileCache> {
                    CACHE_CB_MEM.with(|cell| {
                        if let Some(m) = cell.borrow().as_ref() {
                            // Overwrite AND truncate caller memory from inside `precompile_cache()`.
                            m.buffer.borrow_mut().clear();
                        }
                    });
                    Some(&self.cache)
                }
            }
            #[derive(Debug)]
            struct MutatingIsNativeCrypto;
            impl ethrex_crypto::Crypto for MutatingIsNativeCrypto {
                fn is_native_crypto(&self) -> bool {
                    CACHE_CB_MEM.with(|cell| {
                        if let Some(m) = cell.borrow().as_ref() {
                            m.buffer.borrow_mut().clear();
                        }
                    });
                    true
                }
            }

            let sha_in = vec![0x5Au8; 512];
            let expected_sha = NativeCrypto.sha256(&sha_in);
            let mut tc_db = GeneralizedDatabase::new(Arc::new(TruncatingCacheDb {
                sender,
                target,
                code: Code::default(),
                cache: crate::precompiles::PrecompileCache::default(),
            }));
            let mut tc_vm = VM::new(
                make_env(Fork::Osaka),
                &mut tc_db,
                &tx,
                crate::tracing::LevmCallTracer::disabled(),
                VMType::L1,
                &MutatingIsNativeCrypto,
                None,
            )
            .unwrap();
            tc_vm
                .current_call_frame
                .memory
                .store_data(0, &sha_in)
                .unwrap();
            let view = tc_vm
                .current_call_frame
                .memory
                .calldata_view(0, sha_in.len())
                .unwrap();
            CACHE_CB_MEM.with(|cell| {
                *cell.borrow_mut() = Some(tc_vm.current_call_frame.memory.clone());
            });
            let mut gas_excl = 100_000u64;
            let res_excl = tc_vm
                .execute_precompile_exclusive(
                    crate::precompiles::SHA2_256.address,
                    view,
                    100_000,
                    &mut gas_excl,
                )
                .unwrap();
            CACHE_CB_MEM.with(|cell| {
                *cell.borrow_mut() = None;
            });
            assert!(res_excl.is_success());
            assert_eq!(res_excl.output.as_ref(), &expected_sha[..]);

            // Also verify that when a precompile callback appends bytes past the caller frame's
            // `memory.len()` via `retained_clone.next_memory().store_data(...)`,
            // `refresh_cached_base()` strips the appended tail so subsequent `MLOAD` in newly
            // expanded memory reads zeros.
            let mut next_mem = tc_vm.current_call_frame.memory.next_memory();
            next_mem.store_data(0, &[0xDDu8; 64]).unwrap();
            tc_vm
                .current_call_frame
                .memory
                .refresh_cached_base()
                .unwrap();
            let expanded_offset = tc_vm.current_call_frame.memory.len();
            let loaded = tc_vm
                .current_call_frame
                .memory
                .load_range(expanded_offset, 32)
                .unwrap();
            assert_eq!(
                loaded.as_ref(),
                &[0u8; 32],
                "refresh_cached_base must strip callback-appended tail so newly expanded EVM memory reads zeros"
            );

            // And verify that `Memory::resize` / `resize_prerounded` return `Err(Internal)`
            // under BOTH shared `Ref` and mutable `RefMut` borrows so subsequent safe writers
            // (`store_data`, `store_word_prerounded`) can never alias a live borrow.
            let borrow_holder = tc_vm.current_call_frame.memory.clone();
            {
                let live_ref = borrow_holder.buffer.borrow();
                assert!(tc_vm.current_call_frame.memory.resize(32).is_err());
                assert!(
                    tc_vm
                        .current_call_frame
                        .memory
                        .resize_prerounded(32)
                        .is_err()
                );
                drop(live_ref);
            }
            {
                let live_mut = borrow_holder.buffer.borrow_mut();
                assert!(tc_vm.current_call_frame.memory.resize(32).is_err());
                assert!(
                    tc_vm
                        .current_call_frame
                        .memory
                        .resize_prerounded(32)
                        .is_err()
                );
                drop(live_mut);
            }
        }
    }

    #[test]
    fn keccakf1600_custom_provider_fidelity_unwind_rollback_and_child_base() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::sync::atomic::AtomicBool;

        let sender = Address::from_low_u64_be(0x1001);
        let target = Address::from_low_u64_be(0x2002);
        let child = Address::from_low_u64_be(0x2003);

        struct MapDb {
            sender: Address,
            contracts: Vec<(Address, Code)>,
        }
        impl Database for MapDb {
            fn get_account_state(&self, addr: Address) -> Result<AccountState, DatabaseError> {
                if addr == self.sender {
                    return Ok(AccountState {
                        nonce: 0,
                        balance: U256::from(10u64.pow(18)),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: *EMPTY_KECCAK_HASH,
                    });
                }
                for (c_addr, code) in &self.contracts {
                    if *c_addr == addr {
                        return Ok(AccountState {
                            nonce: 1,
                            balance: U256::zero(),
                            storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                            code_hash: code.hash,
                        });
                    }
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
                for (_, code) in &self.contracts {
                    if code.hash == code_hash {
                        return Ok(code.clone());
                    }
                }
                Ok(Code::default())
            }
            fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                let length = self
                    .contracts
                    .iter()
                    .find(|(_, c)| c.hash == code_hash)
                    .map_or(0, |(_, c)| c.len() as u64);
                Ok(CodeMetadata { length })
            }
        }

        let make_code = |bc: Vec<u8>| {
            let hash = H256(ethrex_crypto::keccak::keccak_hash(&bc));
            Code::from_bytecode_unchecked(Bytes::from(bc), hash)
        };
        let make_env = |gas_limit: u64| {
            let mut env = Environment {
                origin: sender,
                gas_limit,
                block_gas_limit: 30_000_000,
                chain_id: U256::from(1),
                ..Default::default()
            };
            env.config.fork = Fork::Hegota;
            env
        };
        let make_tx = |gas_limit: u64| {
            Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                max_fee_per_gas: 1,
                gas_limit,
                to: TxKind::Call(target),
                ..Default::default()
            })
        };

        // 1. Custom provider that XORs lane 0 with a sentinel must NEVER be bypassed
        //    (neither in TCO nor canonical, even when wrapping the native singleton).
        #[derive(Debug)]
        struct SentinelCrypto {
            calls: AtomicUsize,
            mask: u64,
        }
        impl Crypto for SentinelCrypto {
            fn keccak_f1600(&self, state: &mut [u64; 25]) {
                self.calls.fetch_add(1, Ordering::Relaxed);
                ethrex_crypto::keccak::keccak_f1600(state);
                state[0] ^= self.mask;
            }
        }

        let bc = vec![
            0x5F, 0x21, // KECCAKF1600(0) -> expands to 224
            0x5F, 0x21, // KECCAKF1600(0) -> in-bounds (tests TCO non-bypass!)
            0x60, 0xC8, 0x5F, 0xF3, // RETURN(0, 200)
        ];
        let mut expected_lanes = [0u64; 25];
        let mask = 0xA5A5_5A5A_1234_5678u64;
        ethrex_crypto::keccak::keccak_f1600(&mut expected_lanes);
        expected_lanes[0] ^= mask;
        ethrex_crypto::keccak::keccak_f1600(&mut expected_lanes);
        expected_lanes[0] ^= mask;
        let expected_out = encode_keccak_state(&expected_lanes);

        let custom = SentinelCrypto {
            calls: AtomicUsize::new(0),
            mask,
        };
        let mut db = GeneralizedDatabase::new(Arc::new(MapDb {
            sender,
            contracts: vec![(target, make_code(bc.clone()))],
        }));
        let tx = make_tx(500_000);
        let mut vm = VM::new(
            make_env(500_000),
            &mut db,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &custom,
            None,
        )
        .unwrap();
        let report = vm.execute().unwrap();
        assert!(report.is_success());
        assert_eq!(custom.calls.load(Ordering::Relaxed), 2);
        assert_eq!(report.output.as_ref(), &expected_out[..]);

        // 2. Custom provider that panics on first call must roll back memory expansion, pc,
        //    stack, gas, and opcode_tracer entry cleanly, and retry cleanly on second step.
        #[derive(Debug)]
        struct PanicOnceCrypto {
            should_panic: AtomicBool,
        }
        impl Crypto for PanicOnceCrypto {
            fn keccak_f1600(&self, state: &mut [u64; 25]) {
                if self.should_panic.swap(false, Ordering::SeqCst) {
                    panic!("simulated provider panic");
                }
                ethrex_crypto::keccak::keccak_f1600(state);
            }
        }
        let unwind_bc = vec![
            0x5F, // pc=0: PUSH0 (2 gas)
            0x21, // pc=1: KECCAKF1600(0) (81 gas)
            0x60, 0xC8, 0x5F, 0xF3, // RETURN(0, 200)
        ];
        let panic_once = PanicOnceCrypto {
            should_panic: AtomicBool::new(true),
        };
        let mut db2 = GeneralizedDatabase::new(Arc::new(MapDb {
            sender,
            contracts: vec![(target, make_code(unwind_bc))],
        }));
        let mut vm2 = VM::new(
            make_env(500_000),
            &mut db2,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &panic_once,
            None,
        )
        .unwrap();
        vm2.opcode_tracer.active = true;
        vm2.opcode_tracer.cfg.disable_storage = true;
        vm2.prepare_execution().unwrap();
        let initial_gas = vm2.current_call_frame.gas_remaining;

        // First `run_execution` executes PUSH0 (pc=0, 2 gas), then panics inside KECCAKF1600
        // (pc=1). Unwind must leave exact pre-KECCAKF1600 checkpoint: pc=1, gas=initial-2,
        // memory.len=0, stack.len=1, and tracer has only the PUSH0 step (1 log).
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _ = vm2.run_execution();
        }));
        assert!(panicked.is_err());
        assert_eq!(vm2.current_call_frame.pc, 1);
        assert_eq!(vm2.current_call_frame.gas_remaining, initial_gas - 2);
        assert_eq!(vm2.current_call_frame.memory.len(), 0);
        assert_eq!(vm2.current_call_frame.stack.len(), 1);
        assert_eq!(vm2.opcode_tracer.logs.len(), 1);

        // Resuming `run_execution` from the rolled-back checkpoint now succeeds and returns
        // Case 1 output.
        let resumed = vm2.run_execution().unwrap();
        assert!(resumed.is_success());
        let mut expected_zero = [0u64; 25];
        ethrex_crypto::keccak::keccak_f1600(&mut expected_zero);
        assert_eq!(
            resumed.output.as_ref(),
            &encode_keccak_state(&expected_zero)[..]
        );

        // 3. Child frame with nonzero `current_base` runs KECCAKF1600 without corrupting parent.
        let child_bc = vec![
            0x60, 0x06, 0x5F, 0x53, // MSTORE8(0, 0x06)
            0x60, 0x80, 0x60, 0x87, 0x53, // MSTORE8(135, 0x80)
            0x5F, 0x21, // KECCAKF1600(0) -> SHA3-256("")
            0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
        ];
        // Parent writes 0xAA canary at [0..32], calls child, verifies parent[0..32] untouched,
        // and returns parent[0..32] || child_returndata[0..32].
        let mut parent_bc = vec![
            0x7F, // PUSH32 0xAA..AA
        ];
        parent_bc.extend([0xAAu8; 32]);
        parent_bc.extend([
            0x5F, 0x52, // MSTORE(0, 0xAA..AA)
            0x60, 0x20, 0x60, 0x20, 0x5F,
            0x5F, // retSize=32, retOffset=32, argSize=0, argOff=0
            0x61, 0x20, 0x03, // child addr
            0x5A, // GAS
            0xFA, // STATICCALL
            0x50, // POP
            0x60, 0x40, 0x5F, 0xF3, // RETURN(0, 64)
        ]);
        let mut db3 = GeneralizedDatabase::new(Arc::new(MapDb {
            sender,
            contracts: vec![(target, make_code(parent_bc)), (child, make_code(child_bc))],
        }));
        let mut vm3 = VM::new(
            make_env(500_000),
            &mut db3,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
        .unwrap();
        let report3 = vm3.execute().unwrap();
        assert!(report3.is_success());
        assert_eq!(report3.output.len(), 64);
        assert_eq!(&report3.output[0..32], &[0xAAu8; 32]);
        let sha3_empty = [
            0xa7, 0xff, 0xc6, 0xf8, 0xbf, 0x1e, 0xd7, 0x66, 0x51, 0xc1, 0x47, 0x56, 0xa0, 0x61,
            0xd6, 0x62, 0xf5, 0x80, 0xff, 0x4d, 0xe4, 0x3b, 0x49, 0xfa, 0x82, 0xd8, 0x0a, 0x4b,
            0x80, 0xf8, 0x43, 0x4a,
        ];
        assert_eq!(&report3.output[32..64], &sha3_empty);

        // 4. Retained `Memory` alias mutating a live canary byte before panicking must be rolled
        // back completely on unwind so retrying `run_execution` observes the original memory.
        thread_local! {
            static KECCAKF_ALIAS: std::cell::RefCell<Option<crate::memory::Memory>> =
                const { std::cell::RefCell::new(None) };
        }
        #[derive(Debug)]
        struct AliasMutatingPanicCrypto {
            armed: AtomicBool,
        }
        impl Crypto for AliasMutatingPanicCrypto {
            fn keccak_f1600(&self, state: &mut [u64; 25]) {
                if self.armed.swap(false, Ordering::SeqCst) {
                    KECCAKF_ALIAS.with(|slot| {
                        if let Some(ref mem) = *slot.borrow() {
                            mem.buffer.borrow_mut()[0] = 0xEE;
                        }
                    });
                    panic!("simulated panic after retained-alias live-byte mutation");
                }
                ethrex_crypto::keccak::keccak_f1600(state);
            }
        }
        let alias_bc = vec![
            0x60, 0x06, 0x5F, 0x53, // MSTORE8(0, 0x06)
            0x60, 0x80, 0x60, 0x87, 0x53, // MSTORE8(135, 0x80)
            0x5F, 0x21, // KECCAKF1600(0) -> SHA3-256("")
            0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
        ];
        let mut db4 = GeneralizedDatabase::new(Arc::new(MapDb {
            sender,
            contracts: vec![(target, make_code(alias_bc))],
        }));
        let alias_crypto = AliasMutatingPanicCrypto {
            armed: AtomicBool::new(true),
        };
        let mut vm4 = VM::new(
            make_env(500_000),
            &mut db4,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &alias_crypto,
            None,
        )
        .unwrap();
        vm4.prepare_execution().unwrap();
        // Retain a live clone of `Memory` sharing the backing `Rc<RefCell<Vec<u8>>>`.
        KECCAKF_ALIAS.with(|slot| {
            *slot.borrow_mut() = Some(vm4.current_call_frame.memory.clone());
        });
        let panicked4 = catch_unwind(AssertUnwindSafe(|| {
            let _ = vm4.run_execution();
        }));
        assert!(panicked4.is_err());
        // Byte 0 MUST have been restored from 0xEE back to 0x06 (the pre-KECCAKF1600 value).
        assert_eq!(vm4.current_call_frame.memory.buffer.borrow()[0], 0x06);
        assert_eq!(vm4.current_call_frame.memory.len(), 160);
        let resumed4 = vm4.run_execution().unwrap();
        KECCAKF_ALIAS.with(|slot| {
            *slot.borrow_mut() = None;
        });
        assert!(resumed4.is_success());
        assert_eq!(resumed4.output.as_ref(), &sha3_empty);

        // 5. Retained parent `Memory` alias mutating a parent byte below `child.current_base`
        // during a child-frame `KECCAKF1600` panic (even while child memory is empty) must be
        // restored completely on unwind so retrying observes the original parent memory.
        let child_empty_bc = vec![
            0x5F, 0x21, // KECCAKF1600(0) on empty child memory
            0x60, 0x20, 0x5F, 0xF3, // RETURN(0, 32)
        ];
        let mut parent_child_bc = vec![0x7F];
        parent_child_bc.extend([0xBBu8; 32]);
        parent_child_bc.extend([
            0x5F, 0x52, // MSTORE(0, 0xBB..BB)
            0x60, 0x20, 0x60, 0x20, 0x5F, 0x5F, // retSize=32, retOff=32, argSize=0, argOff=0
            0x61, 0x20, 0x03, // child addr
            0x5A, // GAS
            0xFA, // STATICCALL
            0x50, // POP
            0x60, 0x40, 0x5F, 0xF3, // RETURN(0, 64)
        ]);
        let mut db5 = GeneralizedDatabase::new(Arc::new(MapDb {
            sender,
            contracts: vec![
                (target, make_code(parent_child_bc)),
                (child, make_code(child_empty_bc)),
            ],
        }));
        let alias_crypto5 = AliasMutatingPanicCrypto {
            armed: AtomicBool::new(true),
        };
        let mut vm5 = VM::new(
            make_env(500_000),
            &mut db5,
            &tx,
            crate::tracing::LevmCallTracer::disabled(),
            VMType::L1,
            &alias_crypto5,
            None,
        )
        .unwrap();
        vm5.prepare_execution().unwrap();
        KECCAKF_ALIAS.with(|slot| {
            *slot.borrow_mut() = Some(vm5.current_call_frame.memory.clone());
        });
        let panicked5 = catch_unwind(AssertUnwindSafe(|| {
            let _ = vm5.run_execution();
        }));
        assert!(panicked5.is_err());
        // Parent byte 0 (below child's current_base) MUST be restored from 0xEE back to 0xBB.
        assert_eq!(vm5.current_call_frame.memory.buffer.borrow()[0], 0xBB);
        let resumed5 = vm5.run_execution().unwrap();
        KECCAKF_ALIAS.with(|slot| {
            *slot.borrow_mut() = None;
        });
        assert!(resumed5.is_success());
        assert_eq!(&resumed5.output[0..32], &[0xBBu8; 32]);
        assert_eq!(
            &resumed5.output[32..64],
            &encode_keccak_state(&expected_zero)[0..32]
        );
    }
}
