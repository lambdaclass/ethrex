//! # EIP-8141 Frame Transaction opcodes
//!
//! Includes:
//!   - `APPROVE` (0xAA)
//!   - `TXPARAM` (0xB0)
//!   - `FRAMEDATALOAD` (0xB1)
//!   - `FRAMEDATACOPY` (0xB2)
//!   - `FRAMEPARAM` (0xB3)
//!   - `HASCLAIM` (0xB4)
//!   - `STATICCALL` as the pure context of a proof frame's verifier restricts it
//!   - The default code of a frame whose target has no code or is delegated to
//!     the default code, `0xef0101 || DEFAULT_ACCOUNT` (EIP-8141 §"Default
//!     code"): a `VERIFY` frame approves on the target's key, read from its
//!     storage for a keyed account; the set-delegate operation gives the sender an
//!     EIP-7851 ECDSA-disabled delegation; the set-key operation stores a new key
//!     and makes the sender a keyed account; the vouch operation writes the
//!     sender's EIP-8565 vouch storage.

use crate::{
    errors::{ExceptionalHalt, InternalError, OpcodeResult, VMError},
    gas_cost,
    memory::{ReturnData, calculate_memory_size},
    opcode_handlers::{
        OpcodeHandler,
        stack_memory_storage_flow::{OpSLoadHandler, OpSStoreHandler},
        system::OpStaticCallHandler,
    },
    utils::{size_offset_to_usize, word_to_address},
    vm::{FrameTxContext, VM},
};
use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    types::{
        APPROVE_EXECUTION, APPROVE_EXECUTION_AND_PAYMENT, APPROVE_PAYMENT, DEFAULT_ACCOUNT,
        FRAME_TX_SECP256K1_VERIFIER, Fork, Frame, FrameMode, KEY_TWO_WORD_MAX_LENGTH,
        PROOF_CLAIM_FIELD_MAX_LENGTH, PROOF_CLAIM_FIELD_MIN_LENGTH, PROOF_CLAIM_MAX_LENGTH,
        PROOF_CLAIM_MIN_LENGTH, ProofParts, SET_DELEGATE_DATA_LENGTH, SET_KEY_DATA_MAX_LENGTH,
        SET_KEY_DATA_MIN_LENGTH, VOUCH_DATA_LENGTH, is_keyed_account_code, key_slot,
        key_storage_words,
    },
};

/// The frame transaction context, or an exceptional halt outside a frame
/// transaction: the frame opcodes are defined only there.
fn frame_context<'v>(vm: &'v VM<'_>) -> Result<&'v FrameTxContext, VMError> {
    vm.frame_tx_context
        .as_ref()
        .ok_or_else(|| ExceptionalHalt::InvalidOpcode.into())
}

/// The data `FRAMEDATALOAD` and `FRAMEDATACOPY` read from frame `frame_index`
/// (EIP-8141 `frame_data`). A read from inside a proof frame halts, as does an
/// out-of-bounds index and the data of a proof frame: only its verifier receives
/// the proof.
fn readable_frame_data(ctx: &FrameTxContext, frame_index: U256) -> Result<&Bytes, VMError> {
    let current_is_proof = ctx
        .tx
        .frames
        .get(ctx.current_frame_index)
        .is_some_and(Frame::is_proof);
    if current_is_proof {
        return Err(ExceptionalHalt::InvalidOpcode.into());
    }
    let frame = frame_at(ctx, frame_index)?;
    if frame.is_proof() {
        return Err(ExceptionalHalt::InvalidOpcode.into());
    }
    Ok(&frame.data)
}

/// The frame at `frame_index`, or an exceptional halt when the index is out of
/// bounds.
fn frame_at(ctx: &FrameTxContext, frame_index: U256) -> Result<&Frame, VMError> {
    u256_to_offset(frame_index)
        .and_then(|index| ctx.tx.frames.get(index))
        .ok_or_else(|| ExceptionalHalt::InvalidOpcode.into())
}

/// Convert a U256 offset to usize, returning None when the value does not fit
/// in usize on the current target. Used by FRAMEDATALOAD and FRAMEDATACOPY so
/// out-of-range offsets are treated as past-the-end rather than as an
/// exceptional halt (the load returns zero and the copy writes zero bytes).
pub fn u256_to_offset(value: U256) -> Option<usize> {
    if value.0[1] != 0 || value.0[2] != 0 || value.0[3] != 0 {
        return None;
    }
    usize::try_from(value.0[0]).ok()
}

/// EIP-8141 `attempt_approval`: approve `scope` on behalf of the executing
/// frame's resolved target, applying its effects on success.
///
/// Returns `Ok(false)` when the approval is refused, which reverts the requesting
/// call frame. The scope must be non-empty and within the frame's allowed scope.
/// Approving execution requires that execution is not yet approved and that the
/// resolved target is the sender. Approving payment requires that no payer is
/// set, that execution is approved (by this scope or earlier), and that the
/// resolved target covers the transaction's `max_cost`; it then increments the
/// sender's nonce and collects `max_cost` from the target, which becomes the
/// payer. A sender nonce of 2**64 - 1, which cannot be incremented, is an
/// exceptional halt with no approval effects, checked after every refusal. When
/// incrementing the nonce creates the sender account, the account creation is
/// charged from the frame's state gas pool first, and a pool that cannot cover it
/// is an exceptional halt with no approval effects.
pub fn attempt_approval(vm: &mut VM<'_>, scope: u8) -> Result<bool, VMError> {
    let ctx = frame_context(vm)?;
    let frame = ctx
        .tx
        .frames
        .get(ctx.current_frame_index)
        .ok_or(ExceptionalHalt::InvalidOpcode)?;
    let sender = ctx.tx.sender;
    let resolved_target = frame.target.unwrap_or(sender);
    let allowed_scope = frame.scope_restriction();
    let sender_approved = ctx.sender_approved;
    let payer_set = ctx.payer_address.is_some();
    let max_cost = ctx.fee_budget.max_cost;

    // An empty scope, or one beyond the frame's allowed flags.
    if scope == 0 || scope & !allowed_scope != 0 {
        return Ok(false);
    }
    let approves_execution = scope & APPROVE_EXECUTION != 0;
    let approves_payment = scope & APPROVE_PAYMENT != 0;

    if approves_execution && (sender_approved || resolved_target != sender) {
        return Ok(false);
    }
    if approves_payment {
        if payer_set || !(sender_approved || approves_execution) {
            return Ok(false);
        }
        if vm.db.get_account(resolved_target)?.info.balance < max_cost {
            return Ok(false);
        }
        // The payment increments the sender's current nonce, which execution may
        // already have raised past the transaction's (a CREATE of the sender's own
        // code). A nonce that cannot be incremented halts the call frame
        // exceptionally before any of the approval's effects, rather than wrapping
        // or failing midway.
        if vm.db.get_account(sender)?.info.nonce == u64::MAX {
            return Err(ExceptionalHalt::NonceOverflow.into());
        }
        // EIP-8037 existence rule: incrementing the nonce of a sender that does not
        // exist creates it, which the frame's state gas pays for.
        if vm.db.get_account(sender)?.is_empty() {
            vm.increase_state_gas(vm.state_gas_new_account)?;
        }
    }

    let ctx = vm
        .frame_tx_context
        .as_mut()
        .ok_or(ExceptionalHalt::InvalidOpcode)?;
    ctx.journal_approvals();
    if approves_execution {
        ctx.sender_approved = true;
    }
    if approves_payment {
        ctx.payer_address = Some(resolved_target);
        vm.increment_account_nonce(sender)?;
        vm.decrease_account_balance(resolved_target, max_cost)
            .map_err(VMError::from)?;
    }
    Ok(true)
}

/// APPROVE (0xAA) -- Frame transaction approval opcode.
///
/// Halts outside a frame transaction, and in a static context unless the frame is
/// a `VERIFY` frame: it writes the sender's nonce and the payer's balance, which
/// only a `VERIFY` frame may do while static. Then pops `[offset, length, scope]`,
/// charges the memory expansion of the return-data region, as RETURN does, and
/// reverts unless the executing account is the frame's resolved target and the
/// approval of `scope` is granted. On success it exits the call frame with
/// `memory[offset..offset+length]` as its output.
pub struct OpApproveHandler;
impl OpcodeHandler for OpApproveHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let ctx = frame_context(vm)?;
        let frame = ctx
            .tx
            .frames
            .get(ctx.current_frame_index)
            .ok_or(ExceptionalHalt::InvalidOpcode)?;
        let resolved_target = frame.target.unwrap_or(ctx.tx.sender);
        if vm.current_call_frame.is_static && frame.execution_mode() != FrameMode::Verify {
            return Err(ExceptionalHalt::OpcodeNotAllowedInStaticContext.into());
        }

        let [offset, length, scope] = *vm.current_call_frame.stack.pop()?;
        let (length, offset) = size_offset_to_usize(length, offset)?;

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::exit_opcode(
                calculate_memory_size(offset, length)?,
                vm.current_call_frame.memory.len(),
            )?)?;

        if vm.current_call_frame.to != resolved_target {
            return Err(VMError::RevertOpcode);
        }
        // A scope with bits beyond the approval mask is never allowed.
        let Ok(scope) = u8::try_from(scope) else {
            return Err(VMError::RevertOpcode);
        };
        if scope & !APPROVE_EXECUTION_AND_PAYMENT != 0 {
            return Err(VMError::RevertOpcode);
        }
        if !attempt_approval(vm, scope)? {
            return Err(VMError::RevertOpcode);
        }

        if length != 0 {
            vm.current_call_frame.output =
                vm.current_call_frame
                    .memory
                    .with_range(offset, length, ReturnData::from_slice)?;
        }

        Ok(OpcodeResult::Halt)
    }
}

/// TXPARAM (0xB0) -- Load a transaction parameter as a 32-byte word.
/// Gas cost: 2
pub struct OpTxParamHandler;
impl OpcodeHandler for OpTxParamHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [param] = *vm.current_call_frame.stack.pop()?;

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::TXPARAM)?;

        let ctx = frame_context(vm)?;
        let param = u64::try_from(param).map_err(|_| ExceptionalHalt::InvalidOpcode)?;
        let value = match param {
            // The frame transaction's type identifier.
            0x00 => U256::from(0x06u8),
            0x01 => U256::from(ctx.tx.nonce),
            0x02 => address_to_u256(ctx.tx.sender),
            0x03 => ctx.tx.max_priority_fee_per_gas,
            0x04 => ctx.tx.max_fee,
            0x07 => U256::from(ctx.tx.blob_versioned_hashes.len()),
            // 0x08 and 0x10 are not parameters: a claim refers to the signature
            // hash by a zero `msg` instead.
            0x09 => U256::from(ctx.tx.frames.len()),
            0x0A => U256::from(ctx.current_frame_index),
            // The state gas remaining in the executing frame's pool, which lives
            // on the VM.
            0x0B => U256::from(vm.state_gas_reservoir),
            _ => return Err(ExceptionalHalt::InvalidOpcode.into()),
        };
        vm.current_call_frame.stack.push(value)?;

        Ok(OpcodeResult::Continue)
    }
}

/// FRAMEDATALOAD (0xB1) -- Load one 32-byte word from a frame's data.
/// Stack: `[offset, frameIndex]` with `offset` on top. Gas cost: 3.
pub struct OpFrameDataLoadHandler;
impl OpcodeHandler for OpFrameDataLoadHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [offset, frame_index] = *vm.current_call_frame.stack.pop()?;

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::FRAMEDATALOAD)?;

        let data = readable_frame_data(frame_context(vm)?, frame_index)?;
        let mut word = [0u8; 32];
        if let Some(offset) = u256_to_offset(offset)
            && let Some(tail) = data.get(offset..)
        {
            for (dst, src) in word.iter_mut().zip(tail) {
                *dst = *src;
            }
        }
        vm.current_call_frame
            .stack
            .push(U256::from_big_endian(&word))?;

        Ok(OpcodeResult::Continue)
    }
}

/// FRAMEDATACOPY (0xB2) -- Copy a range of a frame's data into memory.
/// Stack: `[memOffset, dataOffset, length, frameIndex]` with `memOffset` on top.
/// Gas is computed exactly as for CALLDATACOPY.
pub struct OpFrameDataCopyHandler;
impl OpcodeHandler for OpFrameDataCopyHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [mem_offset, data_offset, length, frame_index] = *vm.current_call_frame.stack.pop()?;
        let (length, mem_offset) = size_offset_to_usize(length, mem_offset)?;

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::framedatacopy(
                calculate_memory_size(mem_offset, length)?,
                vm.current_call_frame.memory.len(),
                length,
            )?)?;

        let data = readable_frame_data(frame_context(vm)?, frame_index)?.clone();
        if length == 0 {
            return Ok(OpcodeResult::Continue);
        }
        let mut chunk = vec![0u8; length];
        if let Some(data_offset) = u256_to_offset(data_offset)
            && let Some(tail) = data.get(data_offset..)
        {
            for (dst, src) in chunk.iter_mut().zip(tail) {
                *dst = *src;
            }
        }
        vm.current_call_frame
            .memory
            .store_data(mem_offset, &chunk)?;

        Ok(OpcodeResult::Continue)
    }
}

/// FRAMEPARAM (0xB3) -- Load a frame-scoped parameter.
/// Stack: `[frameIndex, param]` with `frameIndex` on top. Gas cost: 2.
pub struct OpFrameParamHandler;
impl OpcodeHandler for OpFrameParamHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [frame_index, param] = *vm.current_call_frame.stack.pop()?;

        vm.current_call_frame
            .increase_consumed_gas(gas_cost::FRAMEPARAM)?;

        let ctx = frame_context(vm)?;
        let frame = frame_at(ctx, frame_index)?;
        let index = u256_to_offset(frame_index).ok_or(ExceptionalHalt::InvalidOpcode)?;
        // The receipt of a completed frame; the current and later frames have none.
        let completed_result = || {
            if index >= ctx.current_frame_index {
                return Err(VMError::from(ExceptionalHalt::InvalidOpcode));
            }
            ctx.frame_results
                .get(index)
                .ok_or_else(|| ExceptionalHalt::InvalidOpcode.into())
        };
        let param = u64::try_from(param).map_err(|_| ExceptionalHalt::InvalidOpcode)?;
        let value = match param {
            0x00 => address_to_u256(frame.target.unwrap_or(ctx.tx.sender)),
            0x01 => U256::from(frame.gas_limit),
            0x02 => U256::from(frame.mode),
            0x03 => U256::from(frame.flags),
            0x04 => U256::from(frame.data.len()),
            0x05 => U256::from(completed_result()?.0),
            0x06 => U256::from(frame.scope_restriction()),
            0x07 => U256::from(u8::from(frame.is_atomic_batch())),
            0x08 => frame.value,
            0x09 => U256::from(frame.state_gas_limit),
            0x0A => U256::from(completed_result()?.1),
            0x0B => U256::from(completed_result()?.2),
            _ => return Err(ExceptionalHalt::InvalidOpcode.into()),
        };
        vm.current_call_frame.stack.push(value)?;

        Ok(OpcodeResult::Continue)
    }
}

/// HASCLAIM (0xB4) -- Test whether the transaction proves a claim.
/// Stack: `[verifier, offset, length]` with `verifier` on top. Pushes 1 if the
/// memory slice `[offset, offset + length)` is a well-formed claim of exactly
/// `length` bytes and some proof frame whose resolved target, left-padded,
/// equals the whole `verifier` word proves it, both sides resolved against the
/// 40-byte signature hash: a zero `msg` of 32 or 40 bytes stands for the
/// signature hash of that length. Pushes 0 otherwise.
///
/// A `length` outside 66 to 130 costs 3 gas and reads no memory, so `offset` is
/// never converted or expanded to. Otherwise the cost is `3 + 3 * ceil(length /
/// 32)` plus the memory expansion, which a miss pays too.
pub struct OpHasClaimHandler;
impl OpcodeHandler for OpHasClaimHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [verifier, offset, length] = *vm.current_call_frame.stack.pop()?;
        frame_context(vm)?;

        let claim_lengths = U256::from(PROOF_CLAIM_MIN_LENGTH)..=U256::from(PROOF_CLAIM_MAX_LENGTH);
        if !claim_lengths.contains(&length) {
            vm.current_call_frame
                .increase_consumed_gas(gas_cost::HASCLAIM_STATIC)?;
            vm.current_call_frame.stack.push_zero()?;
            return Ok(OpcodeResult::Continue);
        }

        let (length, offset) = size_offset_to_usize(length, offset)?;
        vm.current_call_frame
            .increase_consumed_gas(gas_cost::hasclaim(
                calculate_memory_size(offset, length)?,
                vm.current_call_frame.memory.len(),
                length,
            )?)?;
        let slice = vm
            .current_call_frame
            .memory
            .load_range(offset, length)?
            .to_vec();

        let ctx = frame_context(vm)?;
        let proved = ProofParts::parse(&slice).is_ok_and(|query| {
            query.claim.len() == length
                && ctx.tx.proves_claim(
                    &ctx.sig_hash_40,
                    H256(verifier.to_big_endian()),
                    &query.resolve(&ctx.sig_hash_40),
                )
        });
        vm.current_call_frame
            .stack
            .push(U256::from(u8::from(proved)))?;

        Ok(OpcodeResult::Continue)
    }
}

/// `STATICCALL` in the pure context of a proof frame's verifier: a call to an
/// account other than an active precompile, or to a precompile that reads state,
/// halts before anything is charged. EIP-8151's `ecrecover` reads the code of the
/// account it recovers, so it is one.
pub struct OpPureStaticCallHandler;
impl OpcodeHandler for OpPureStaticCallHandler {
    #[inline(always)]
    fn eval(vm: &mut VM<'_>) -> Result<OpcodeResult, VMError> {
        let [_, callee] = *vm.current_call_frame.stack.peek::<2>()?;
        let callee = word_to_address(callee);
        if !vm.address_is_precompile(&callee) || reads_state(vm, callee) {
            return Err(ExceptionalHalt::InvalidOpcode.into());
        }
        OpStaticCallHandler::eval(vm)
    }
}

/// Whether the precompile at `address` reads state: from Hegota, EIP-8151's
/// `ecrecover`.
fn reads_state(vm: &VM<'_>, address: Address) -> bool {
    vm.env.config.fork >= Fork::Hegota
        && vm.effective_precompile_address(address) == crate::precompiles::ECRECOVER.address
}

pub fn address_to_u256(addr: Address) -> U256 {
    let mut bytes = [0u8; 32];
    bytes[12..].copy_from_slice(addr.as_bytes());
    U256::from_big_endian(&bytes)
}

/// What the default code of a frame does (EIP-8141 §Default code).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultCodeOp {
    /// A `VERIFY` frame: approve the allowed scope on the target's key.
    Verify,
    /// The set-delegate operation of a `SENDER` frame at the sender.
    SetDelegate,
    /// The set-key operation of a `SENDER` frame at the sender.
    SetKey,
    /// The vouch operation of a `SENDER` frame at the sender.
    Vouch,
}

/// Run `op`, the default code of a frame whose resolved target is `target`. The
/// caller has installed a call frame executing as `target` with the frame's
/// execution gas left after its entry charges: the storage reads and writes of
/// the default code are that frame's `SLOAD`s and `SSTORE`s, charged against it.
///
/// Returns `Ok(true)` when the frame succeeds and `Ok(false)` when it reverts. An
/// `Err` that does not propagate is an exceptional halt: a charge that its pool
/// cannot cover.
pub fn execute_default_code(
    vm: &mut VM<'_>,
    frame: &Frame,
    target: Address,
    op: DefaultCodeOp,
) -> Result<bool, VMError> {
    match op {
        DefaultCodeOp::Verify => execute_default_verify(vm, frame, target),
        DefaultCodeOp::SetDelegate => execute_default_set_delegate(vm, frame, target),
        DefaultCodeOp::SetKey => execute_default_set_key(vm, frame, target),
        DefaultCodeOp::Vouch => execute_default_vouch(vm, frame, target),
    }
}

/// `SLOAD(slot)` as the executing account, through the opcode handler itself: the
/// warm or cold access charged against the current call frame, the slot warmed
/// and journaled, and the read recorded in the block access list.
fn native_sload(vm: &mut VM<'_>, slot: H256) -> Result<[u8; 32], VMError> {
    vm.current_call_frame
        .stack
        .push(U256::from_big_endian(slot.as_bytes()))?;
    OpSLoadHandler::eval(vm)?;
    let [value] = *vm.current_call_frame.stack.pop()?;
    Ok(value.to_big_endian())
}

/// `SSTORE(slot, value)` as the executing account, through the opcode handler
/// itself: the stipend check, the access, write and state gas, the refunds, the
/// state-gas ownership record and the block access list entries of an `SSTORE`.
fn native_sstore(vm: &mut VM<'_>, slot: H256, value: H256) -> Result<(), VMError> {
    vm.current_call_frame
        .stack
        .push(U256::from_big_endian(value.as_bytes()))?;
    vm.current_call_frame
        .stack
        .push(U256::from_big_endian(slot.as_bytes()))?;
    OpSStoreHandler::eval(vm)?;
    Ok(())
}

/// EIP-8141 `account_key`: the verifier and key the default code authenticates
/// `account` with, `account` being the account the current call frame executes
/// as. A keyed account, `0xef0101 || DEFAULT_ACCOUNT`, holds them in its storage
/// from `KEY_SLOT`, read with `SLOAD`s: two words, then a third for a key longer
/// than 43 bytes. Every other account is authenticated by its secp256k1 key.
///
/// Returns `None`, a revert, when the stored key length is outside 32 to 64: a
/// keyed account never falls back to its ECDSA key.
fn account_key(vm: &mut VM<'_>, account: Address) -> Result<Option<(Address, Vec<u8>)>, VMError> {
    if !is_keyed_account_code(vm.db.get_account_code(account)?.code()) {
        return Ok(Some((
            FRAME_TX_SECP256K1_VERIFIER,
            H256::from(account).as_bytes().to_vec(),
        )));
    }
    // During mempool simulation the reads of a keyed payer's key are allowed and
    // recorded as the transaction's dependencies on that key.
    let observing = vm.validation_observer.active;
    vm.validation_observer.native_key_read = observing;
    let stored = read_stored_key(vm);
    vm.validation_observer.native_key_read = false;
    stored
}

/// The `verifier || k || key` a keyed account stores, read from the executing
/// account's storage (see [`account_key`]).
fn read_stored_key(vm: &mut VM<'_>) -> Result<Option<(Address, Vec<u8>)>, VMError> {
    let mut data = native_sload(vm, key_slot(0))?.to_vec();
    data.extend_from_slice(&native_sload(vm, key_slot(1))?);
    let (Some(verifier), Some(&key_length)) = (data.get(..20), data.get(20)) else {
        return Err(InternalError::Slicing.into());
    };
    let verifier = Address::from_slice(verifier);
    let key_length = usize::from(key_length);
    if !(PROOF_CLAIM_FIELD_MIN_LENGTH..=PROOF_CLAIM_FIELD_MAX_LENGTH).contains(&key_length) {
        return Ok(None);
    }
    if key_length > KEY_TWO_WORD_MAX_LENGTH {
        data.extend_from_slice(&native_sload(vm, key_slot(2))?);
    }
    let key = data
        .get(21..21usize.saturating_add(key_length))
        .ok_or(InternalError::Slicing)?
        .to_vec();
    Ok(Some((verifier, key)))
}

/// Whether the transaction proves the key of `account` (EIP-8141 `proves_key`
/// over `account_key`). `None` is a revert: a stored key of a bad length.
fn proves_account_key(vm: &mut VM<'_>, account: Address) -> Result<Option<bool>, VMError> {
    let Some((verifier, key)) = account_key(vm, account)? else {
        return Ok(None);
    };
    let ctx = frame_context(vm)?;
    Ok(Some(ctx.tx.proves_key(&ctx.sig_hash_40, verifier, &key)))
}

/// The default code of a `VERIFY` frame (EIP-8141 §Default code). It fails unless
/// the frame allows an approval scope, its data is empty and the transaction
/// proves the key of `target`; then it approves the allowed scope.
fn execute_default_verify(
    vm: &mut VM<'_>,
    frame: &Frame,
    target: Address,
) -> Result<bool, VMError> {
    debug_assert_eq!(frame.execution_mode(), FrameMode::Verify);
    let allowed_scope = frame.scope_restriction();
    if allowed_scope == 0 || !frame.data.is_empty() {
        return Ok(false);
    }
    if proves_account_key(vm, target)? != Some(true) {
        return Ok(false);
    }
    attempt_approval(vm, allowed_scope)
}

/// Write `0xef0101 || delegate` as the code of `sender`, as the set-delegate and
/// set-key operations do: the creation of a sender that does not exist under
/// EIP-8037, `SETSELFDELEGATE_WRITE_GAS`, and the 23 indicator bytes as state gas
/// when the sender has no code, in that order. A sender running the default code
/// either has no code or is a keyed account, whose indicator is replaced.
fn write_sender_indicator(
    vm: &mut VM<'_>,
    sender: Address,
    delegate: Address,
) -> Result<(), VMError> {
    if vm.db.get_account(sender)?.is_empty() {
        vm.increase_state_gas(vm.state_gas_new_account)?;
    }
    vm.current_call_frame
        .increase_consumed_gas(gas_cost::SETSELFDELEGATE_WRITE_GAS)?;
    if vm.db.get_account_code(sender)?.is_empty() {
        vm.increase_state_gas(vm.state_gas_auth_base)?;
    }
    vm.set_ecdsa_disabled_delegation(sender, delegate)
}

/// The set-delegate operation of the default code (EIP-8141 §Set-delegate
/// operation): give `sender` the EIP-7851 ECDSA-disabled delegation to the
/// address in the frame's data.
///
/// Returns `Ok(false)`, a revert, unless the data is the selector followed by a
/// 20-byte address that is neither zero nor `DEFAULT_ACCOUNT` and the transaction
/// proves the sender's key. Otherwise it charges the sender's creation if it does
/// not exist, `SETSELFDELEGATE_WRITE_GAS` and, when the sender has no code, the
/// 23 indicator bytes, and writes `0xef0101 || delegate` as its code. The delegate
/// is not accessed, and the key storage of a keyed sender is left as it is.
fn execute_default_set_delegate(
    vm: &mut VM<'_>,
    frame: &Frame,
    sender: Address,
) -> Result<bool, VMError> {
    debug_assert_eq!(frame.execution_mode(), FrameMode::Sender);
    if frame.data.len() != SET_DELEGATE_DATA_LENGTH {
        return Ok(false);
    }
    let delegate = frame
        .data
        .get(1..SET_DELEGATE_DATA_LENGTH)
        .map(Address::from_slice)
        .ok_or(InternalError::Slicing)?;
    if delegate.is_zero() || delegate == DEFAULT_ACCOUNT {
        return Ok(false);
    }
    if proves_account_key(vm, sender)? != Some(true) {
        return Ok(false);
    }
    write_sender_indicator(vm, sender, delegate)?;
    Ok(true)
}

/// The set-key operation of the default code (EIP-8141 §Set-key operation): set
/// the key of `sender` to the verifier and key in the frame's data,
/// `SET_KEY_SELECTOR || verifier (20 bytes) || key (32 to 64 bytes)`.
///
/// Returns `Ok(false)`, a revert, unless the data has that length and the
/// transaction proves both the sender's current key and the new one. A sender
/// that is not keyed yet, whose code is then empty, gets `0xef0101 ||
/// DEFAULT_ACCOUNT` as its code, charged as the set-delegate operation charges its
/// write to an account without code. The key is stored last, one word per `SSTORE`
/// of the sender in increasing slot order, two words for a key of up to 43 bytes
/// and three otherwise; a third word a two-word key does not use is neither read
/// nor cleared. The verifier is not accessed.
fn execute_default_set_key(
    vm: &mut VM<'_>,
    frame: &Frame,
    sender: Address,
) -> Result<bool, VMError> {
    debug_assert_eq!(frame.execution_mode(), FrameMode::Sender);
    if !(SET_KEY_DATA_MIN_LENGTH..=SET_KEY_DATA_MAX_LENGTH).contains(&frame.data.len()) {
        return Ok(false);
    }
    let (Some(verifier), Some(key)) = (frame.data.get(1..21), frame.data.get(21..)) else {
        return Err(InternalError::Slicing.into());
    };
    let verifier = Address::from_slice(verifier);
    if proves_account_key(vm, sender)? != Some(true) {
        return Ok(false);
    }
    let ctx = frame_context(vm)?;
    if !ctx.tx.proves_key(&ctx.sig_hash_40, verifier, key) {
        return Ok(false);
    }
    if !is_keyed_account_code(vm.db.get_account_code(sender)?.code()) {
        write_sender_indicator(vm, sender, DEFAULT_ACCOUNT)?;
    }
    let words = key_storage_words(verifier, key).ok_or(InternalError::Slicing)?;
    for (index, word) in (0u64..).zip(words) {
        native_sstore(vm, key_slot(index), word)?;
    }
    Ok(true)
}

/// The vouch operation of the default code (EIP-8141 §Vouch operation): set the
/// EIP-8565 vouch storage of `sender` at the frame data's key to its value,
/// `VOUCH_SELECTOR || key (32 bytes) || value (32 bytes)`.
///
/// Returns `Ok(false)`, a revert, unless the data has exactly that length and the
/// transaction proves the sender's key. It then charges `VOUCH_GAS`, which halts
/// when the frame's execution gas cannot cover it, and writes the vouch storage as
/// `VOUCH` does, a zero value clearing it: no state gas, no refund, no storage
/// access and no block access list entry beyond the reads of a keyed sender's key.
/// The write is journaled under the frame's checkpoint, so a failed atomic batch
/// takes it back; otherwise it lasts until the transaction ends.
fn execute_default_vouch(vm: &mut VM<'_>, frame: &Frame, sender: Address) -> Result<bool, VMError> {
    debug_assert_eq!(frame.execution_mode(), FrameMode::Sender);
    if frame.data.len() != VOUCH_DATA_LENGTH {
        return Ok(false);
    }
    let (Some(key), Some(value)) = (frame.data.get(1..33), frame.data.get(33..65)) else {
        return Err(InternalError::Slicing.into());
    };
    let (key, value) = (U256::from_big_endian(key), U256::from_big_endian(value));
    if proves_account_key(vm, sender)? != Some(true) {
        return Ok(false);
    }
    vm.current_call_frame
        .increase_consumed_gas(gas_cost::VOUCH)?;
    vm.substate.set_vouch(sender, key, value);
    Ok(true)
}
