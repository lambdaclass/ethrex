//! # Keccak256 operations
//!
//! Includes the following opcodes:
//!   - `KECCAK256`

use crate::{
    errors::{OpcodeResult, VMError},
    gas_cost,
    hash_memo::keccak64,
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
        if let Some(end) = offset.checked_add(len)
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
        } else {
            vm.current_call_frame
                .increase_consumed_gas(gas_cost::keccak256(
                    calculate_memory_size(offset, len)?,
                    mem_len,
                    len,
                )?)?;
        }

        // Check native provider identity via the process-wide native singleton pointers
        // (callback-free, non-overridable, and unforgeable in safe Rust). For the native
        // singletons, the zero-copy `with_range` branch executes pure native hashing without
        // invoking user code while holding a slice into `Memory`'s shared buffer. Custom
        // providers (including zkVM guest providers) copy the input into a stack buffer for
        // `len <= 128` (zero heap allocations) or reuse `vm.substate.keccak_scratch` (pooled
        // across transactions via `Substate`) for larger inputs, and an RAII drop guard runs
        // `refresh_cached_base()` on both normal return and unwind in case the callback mutated
        // a retained `Memory` clone.
        let crypto = vm.crypto;
        let digest = if crypto.is_native_keccak256() {
            vm.current_call_frame
                .memory
                .with_range(offset, len, keccak_native)?
        } else {
            struct MemoryRefreshGuard<'a>(&'a mut crate::memory::Memory);
            impl Drop for MemoryRefreshGuard<'_> {
                #[inline]
                fn drop(&mut self) {
                    self.0.refresh_cached_base();
                }
            }
            const STACK_BUF_LEN: usize = 128;
            if len <= STACK_BUF_LEN {
                let mut stack_buf = [0u8; STACK_BUF_LEN];
                vm.current_call_frame
                    .memory
                    .with_range(offset, len, |bytes| {
                        if let Some(dst) = stack_buf.get_mut(..len) {
                            dst.copy_from_slice(bytes);
                        }
                    })?;
                let input = stack_buf.get(..len).unwrap_or(&[]);
                let _refresh_guard = MemoryRefreshGuard(&mut vm.current_call_frame.memory);
                crypto.keccak256(input)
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
                let mut scratch = ScratchRestore {
                    buf: core::mem::take(&mut vm.substate.keccak_scratch),
                    slot: &mut vm.substate.keccak_scratch,
                };
                scratch.buf.clear();
                vm.current_call_frame
                    .memory
                    .with_range(offset, len, |bytes| {
                        scratch.buf.extend_from_slice(bytes);
                    })?;
                let _refresh_guard = MemoryRefreshGuard(&mut vm.current_call_frame.memory);
                crypto.keccak256(&scratch.buf)
            }
        };
        *vm.current_call_frame.stack.top_mut()? = u256_from_big_endian_const(digest);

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

    #[test]
    fn keccak64_memo_isolates_native_and_custom_crypto_providers() {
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
        thread_local! {
            static RESET_TARGET: std::cell::RefCell<Option<crate::memory::Memory>> =
                const { std::cell::RefCell::new(None) };
        }
        #[derive(Debug)]
        struct ResettingCrypto {
            should_panic: bool,
        }
        impl Crypto for ResettingCrypto {
            fn keccak256(&self, input: &[u8]) -> [u8; 32] {
                RESET_TARGET.with(|cell| {
                    if let Some(m) = cell.borrow_mut().as_mut() {
                        m.reset_for_reuse();
                    }
                });
                #[allow(clippy::panic)]
                if self.should_panic {
                    panic!("simulated custom crypto panic after memory reset");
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
            should_panic: false,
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

        // Unwind safety: if a custom `Crypto::keccak256` calls `reset_for_reuse()` on a retained
        // `Memory` clone and then panics, `reset_for_reuse` detaches without corrupting the live
        // frame and the RAII guard restores `cached_base`, leaving `Memory::load_range` intact.
        let mut panic_db = GeneralizedDatabase::new(Arc::new(SingleContractDb {
            sender,
            target,
            code: reset_code,
        }));
        let panic_crypto = ResettingCrypto { should_panic: true };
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
        let recovered = panic_vm
            .current_call_frame
            .memory
            .load_range(0, 32)
            .unwrap();
        assert_eq!(recovered.as_ref(), &word[..]);

        // Large (>128B) custom-provider KECCAK256 reuses `substate.keccak_scratch` across BOTH
        // repeated hashes within a tx and across pooled transactions, verifying exact digests and
        // exact backing-allocation reuse (same ptr and capacity).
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
            let res = large_vm.execute().unwrap();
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

            let scratch = &substate_pool.as_ref().unwrap().keccak_scratch;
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
    }
}
