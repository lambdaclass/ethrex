//! The environment and block opcodes (`vm/instructions/environment.py`, `block.py`) and what
//! they read: the block's environment (`vm/__init__.py:BlockEnvironment`), the transaction's
//! (`TransactionEnvironment`) and the frame's message. ADDRESS, ORIGIN, CALLER, CALLVALUE,
//! GASPRICE, COINBASE, TIMESTAMP, NUMBER, PREVRANDAO, GASLIMIT, CHAINID, BASEFEE, BLOBBASEFEE and
//! SLOTNUM push a value fixed for the frame's run, so they are hot arms of the interpreter loop
//! instead, as is SELFBALANCE.
//!
//! Each handler keeps its spec function's order of pops, charges and reads. BALANCE, EXTCODESIZE,
//! EXTCODECOPY, EXTCODEHASH and SELFBALANCE read the account only after their charge, which the
//! block access list records: a frame that runs out of gas there reads nothing.
//! EXTCODESIZE takes the length of the code where it lies, in the witness or the overlay, and
//! EXTCODECOPY copies only the bytes it writes.

use primitives::{Address, B256, U256};

use crate::fork::Fork;
use crate::interpreter::{CopySource, Exception, Frame, Halt, Host, Step, Word};
use crate::memory;
use crate::state::{EMPTY_ACCOUNT, Fatal};
use crate::system::access;
use crate::transaction::CheckedList;

/// The block a transaction runs in: what admission, fees and the block opcodes read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockEnv<'b> {
    pub chain_id: U256,
    pub coinbase: Address,
    pub number: u64,
    pub timestamp: u64,
    pub prev_randao: B256,
    pub gas_limit: u64,
    pub base_fee_per_gas: U256,
    pub excess_blob_gas: u64,
    /// `calculate_blob_gas_price(excess_blob_gas)` ([`crate::gas::blob_base_fee`] in the
    /// block's fork), computed once per block: `None` past 2^256, where BLOBBASEFEE's
    /// `U256(...)` raises. Admission's `check_max_fee_per_blob_gas` reads it too.
    pub blob_base_fee: Option<U256>,
    pub slot_number: u64,
    /// `block_hashes`: the hashes of the ancestors at hand, oldest first, the parent last.
    pub block_hashes: &'b [B256],
}

/// What the frames of a transaction read of it (`vm/__init__.py:TransactionEnvironment`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxEnv<'t> {
    pub origin: Address,
    pub gas_price: U256,
    pub blob_hashes: CheckedList<'t>,
    /// Whether the accessed addresses start with the precompiles: every transaction's and
    /// Amsterdam's system calls' do (`prepare_message`, `create_evm`); BPO2's system calls start
    /// with none (`process_unchecked_system_transaction`).
    pub precompiles_warm: bool,
}

/// The environments of a host without state, which never runs these opcodes.
pub(crate) const NO_BLOCK: BlockEnv<'static> = BlockEnv {
    chain_id: U256::ZERO,
    coinbase: Address::ZERO,
    number: 0,
    timestamp: 0,
    prev_randao: B256::ZERO,
    gas_limit: 0,
    base_fee_per_gas: U256::ZERO,
    excess_blob_gas: 0,
    blob_base_fee: None,
    slot_number: 0,
    block_hashes: &[],
};

pub(crate) const NO_TX: TxEnv<'static> = TxEnv {
    origin: Address::ZERO,
    gas_price: U256::ZERO,
    blob_hashes: CheckedList::EMPTY,
    precompiles_warm: true,
};

pub(crate) fn address_word(address: &Address) -> Word {
    let mut word = [0u8; 32];
    if let Some(tail) = word.get_mut(12..) {
        tail.copy_from_slice(&address.0);
    }
    U256::from_be_bytes(&word).0
}

/// `to_address_masked`: the low 20 bytes of the word.
pub(crate) fn masked_address(word: &Word) -> Address {
    let bytes = U256(*word).to_be_bytes();
    let mut address = [0u8; 20];
    if let Some(low) = bytes.get(12..) {
        address.copy_from_slice(low);
    }
    Address(address)
}

/// Charges `cost` and pushes `value`, the spec's order for an opcode that pops nothing.
fn push_after(frame: &mut Frame<'_>, cost: u64, value: Word) -> Step {
    frame.charge(cost)?;
    frame.push(value)?;
    frame.pc += 1;
    Ok(())
}

/// `balance`: the account is read after the access charge.
pub(crate) fn balance<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let address = masked_address(&frame.pop()?);
    let cost = access::<F, H>(host, &address, frame.gas_left());
    frame.charge(cost)?;
    let balance = host.account(&address).map_err(Halt::Abort)?.balance;
    frame.push(balance.0)?;
    frame.pc += 1;
    Ok(())
}

/// `calldataload`: 32 bytes from the offset, zero past the end of the calldata.
pub(crate) fn calldataload<F: Fork, H>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    frame
        .fast_calldataload(F::GAS_VERY_LOW)
        .unwrap_or_else(|| calldataload_slow::<F, H>(frame, host))
}

/// [`calldataload`]'s general body.
#[cold]
#[inline(never)]
pub(crate) fn calldataload_slow<F: Fork, H>(frame: &mut Frame<'_>, _: &mut H) -> Step {
    let start = frame.pop()?;
    frame.charge(F::GAS_VERY_LOW)?;
    let mut word = [0u8; 32];
    memory::write_padded(&mut word, 0, 32, frame.calldata(), &start)?;
    frame.push(U256::from_be_bytes(&word).0)?;
    frame.pc += 1;
    Ok(())
}

/// `calldatasize`.
pub(crate) fn calldatasize<F: Fork, H>(frame: &mut Frame<'_>, _: &mut H) -> Step {
    let size = frame.calldata().len() as u64;
    push_after(frame, F::GAS_BASE, [size, 0, 0, 0])
}

/// The memory range of a copy of `size` bytes to `offset`, charged with `extra` gas, 3 per
/// word copied and the expansion (`calldatacopy`, `codecopy`, `extcodecopy`): its offset and
/// size.
fn charge_copy<F: Fork>(
    frame: &mut Frame<'_>,
    extra: u64,
    offset: &Word,
    size: &Word,
) -> Result<(usize, usize), Halt> {
    let end = memory::range_end(offset, size)?;
    // A nonzero size passed `range_end`, so it fits in 64 bits.
    let size = size[0];
    let copy = F::GAS_COPY_PER_WORD.saturating_mul(size.div_ceil(32));
    frame.charge_with_memory::<F>(extra.saturating_add(copy), end)?;
    if end == 0 {
        return Ok((0, 0));
    }
    Ok((offset[0] as usize, size as usize))
}

/// `calldatacopy`.
pub(crate) fn calldatacopy<F: Fork, H>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    frame
        .fast_copy::<F>(CopySource::Calldata)
        .unwrap_or_else(|| calldatacopy_slow::<F, H>(frame, host))
}

/// [`calldatacopy`]'s general body.
#[cold]
#[inline(never)]
pub(crate) fn calldatacopy_slow<F: Fork, H>(frame: &mut Frame<'_>, _: &mut H) -> Step {
    let offset = frame.pop()?;
    let start = frame.pop()?;
    let size = frame.pop()?;
    let (offset, size) = charge_copy::<F>(frame, F::GAS_VERY_LOW, &offset, &size)?;
    let (calldata, memory) = frame.calldata_and_memory_mut();
    memory::write_padded(memory, offset, size, calldata, &start)?;
    frame.pc += 1;
    Ok(())
}

/// `codesize`.
pub(crate) fn codesize<F: Fork, H>(frame: &mut Frame<'_>, _: &mut H) -> Step {
    let size = frame.code().len() as u64;
    push_after(frame, F::GAS_BASE, [size, 0, 0, 0])
}

/// `codecopy`.
pub(crate) fn codecopy<F: Fork, H>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    frame
        .fast_copy::<F>(CopySource::Code)
        .unwrap_or_else(|| codecopy_slow::<F, H>(frame, host))
}

/// [`codecopy`]'s general body.
#[cold]
#[inline(never)]
pub(crate) fn codecopy_slow<F: Fork, H>(frame: &mut Frame<'_>, _: &mut H) -> Step {
    let offset = frame.pop()?;
    let start = frame.pop()?;
    let size = frame.pop()?;
    let (offset, size) = charge_copy::<F>(frame, F::GAS_VERY_LOW, &offset, &size)?;
    let (code, memory) = frame.code_and_memory_mut();
    memory::write_padded(memory, offset, size, code, &start)?;
    frame.pc += 1;
    Ok(())
}

/// `extcodesize`: the access and, in Amsterdam, the code read (EIP-8038) are charged before the
/// account and its code are read. A delegated account's code is its 23-byte indicator.
pub(crate) fn extcodesize<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let address = masked_address(&frame.pop()?);
    let cost = access::<F, H>(host, &address, frame.gas_left());
    frame.charge(cost.saturating_add(F::GAS_CODE_READ))?;
    let code_hash = host.account(&address).map_err(Halt::Abort)?.code_hash;
    let size = host.code(&code_hash).map_err(Halt::Abort)?.len() as u64;
    frame.push([size, 0, 0, 0])?;
    frame.pc += 1;
    Ok(())
}

/// `extcodecopy`: one charge for the access, the code read, the copy and the expansion, then
/// the read.
pub(crate) fn extcodecopy<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let address = masked_address(&frame.pop()?);
    let offset = frame.pop()?;
    let start = frame.pop()?;
    let size = frame.pop()?;
    let cost = access::<F, H>(host, &address, frame.gas_left());
    let (offset, size) =
        charge_copy::<F>(frame, cost.saturating_add(F::GAS_CODE_READ), &offset, &size)?;
    let code_hash = host.account(&address).map_err(Halt::Abort)?.code_hash;
    let code = host.code(&code_hash).map_err(Halt::Abort)?;
    memory::write_padded(frame.memory_mut(), offset, size, code, &start)?;
    frame.pc += 1;
    Ok(())
}

/// `returndatasize`.
pub(crate) fn returndatasize<F: Fork, H>(frame: &mut Frame<'_>, _: &mut H) -> Step {
    let size = frame.return_data.len() as u64;
    push_after(frame, F::GAS_BASE, [size, 0, 0, 0])
}

/// `returndatacopy`: the copy and the expansion are charged first, then a range past
/// the end of the return data halts, even an empty one that starts past it.
pub(crate) fn returndatacopy<F: Fork, H>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    frame
        .fast_copy::<F>(CopySource::ReturnData)
        .unwrap_or_else(|| returndatacopy_slow::<F, H>(frame, host))
}

/// [`returndatacopy`]'s general body.
#[cold]
#[inline(never)]
pub(crate) fn returndatacopy_slow<F: Fork, H>(frame: &mut Frame<'_>, _: &mut H) -> Step {
    let offset = frame.pop()?;
    let start = frame.pop()?;
    let size = frame.pop()?;
    let (offset, size) = charge_copy::<F>(frame, F::GAS_VERY_LOW, &offset, &size)?;
    let start = match start {
        [low, 0, 0, 0] => usize::try_from(low).unwrap_or(usize::MAX),
        _ => usize::MAX,
    };
    if start.saturating_add(size) > frame.return_data.len() {
        return Err(Halt::Exception(Exception::OutOfBoundsRead));
    }
    let (return_data, memory) = frame.return_data_and_memory_mut();
    memory::write_padded(memory, offset, size, return_data, &[start as u64, 0, 0, 0])?;
    frame.pc += 1;
    Ok(())
}

/// `extcodehash`: zero for an account that is absent or `EMPTY_ACCOUNT`.
pub(crate) fn extcodehash<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let address = masked_address(&frame.pop()?);
    let cost = access::<F, H>(host, &address, frame.gas_left());
    frame.charge(cost)?;
    let account = host.account(&address).map_err(Halt::Abort)?;
    let hash = if account == EMPTY_ACCOUNT {
        [0; 4]
    } else {
        U256::from_be_bytes(&account.code_hash.0).0
    };
    frame.push(hash)?;
    frame.pc += 1;
    Ok(())
}

/// `block.py:block_hash`: zero unless the block is one of the 256 before this one. A block in
/// that window whose hash the block's ancestors do not hold makes the block invalid: the spec's
/// `block_hashes[-age]` raises.
pub(crate) fn block_hash<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let requested = U256(frame.pop()?);
    frame.charge(F::GAS_BLOCKHASH)?;
    let block = host.block();
    let current = U256::from_u64(block.number);
    let hash = match current.checked_sub(requested).and_then(|age| age.to_u64()) {
        Some(age @ 1..=256) => {
            let hashes = block.block_hashes;
            hashes
                .len()
                .checked_sub(age as usize)
                .and_then(|index| hashes.get(index))
                .map(|hash| U256::from_be_bytes(&hash.0).0)
                .ok_or(Halt::Abort(Fatal::UnknownAncestor))?
        }
        _ => [0; 4],
    };
    frame.push(hash)?;
    frame.pc += 1;
    Ok(())
}

/// `blob_hash`: the transaction's blob versioned hash at the index, zero past the last.
pub(crate) fn blob_hash<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let index = U256(frame.pop()?);
    frame.charge(F::GAS_VERY_LOW)?;
    let hash = index
        .to_u64()
        .and_then(|index| usize::try_from(index).ok())
        .and_then(|index| host.tx().blob_hashes.hash_at(index))
        .map_or([0; 4], |hash| U256::from_be_bytes(hash).0);
    frame.push(hash)?;
    frame.pc += 1;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_the_low_twenty_bytes_of_a_word() {
        let address = Address([0xab; 20]);
        let word = address_word(&address);
        assert_eq!(masked_address(&word), address);
        // Bytes above the low 20 are dropped.
        let mut high = word;
        high[3] = u64::MAX;
        assert_eq!(masked_address(&high), address);
        assert_eq!(U256(word).to_be_bytes()[..12], [0; 12]);
    }
}
