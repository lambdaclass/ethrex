//! The CALL and CREATE families and SELFDESTRUCT (`vm/instructions/system.py`).
//!
//! Each handler keeps its spec function's order of pops, static check, gas checks, state reads
//! and charges, which the block access list and the witness see: the CALL family checks
//! that it can pay the access, the transfer and the memory before it reads the target, and
//! CREATE, CREATE2 and SELFDESTRUCT halt in a static frame before popping. A handler that spawns
//! a child leaves a [`Pending`] request in the frame after every charge, the child's gas
//! withheld and the reservoir drained, and returns [`Halt::Child`]; `crate::frames` runs the
//! child and resumes the frame. The early aborts of `generic_call` and `generic_create` (depth,
//! balance, nonce, collision) settle here without a child.
//!
//! BPO2 orders the CALL family and SELFDESTRUCT the other way ([`Fork::READS_BEFORE_CHECKS`]):
//! each reads its target, and a delegated target's delegate, before any gas check, and CALL with
//! value and SELFDESTRUCT check the static context only after their charge. Those handlers
//! (`*_reading_first`) follow `bpo2/vm/instructions/system.py`, so a frame that fails there has
//! read what the spec's has, and the witness must hold it.

use crypto::KECCAK_EMPTY;
use primitives::{Address, B256, U256};

use crate::environment::masked_address;
use crate::fork::Fork;
use crate::gas::{self, GasMeter};
use crate::interpreter::{Exception, Frame, Halt, Host, OUT_OF_GAS, Step, Word};
use crate::memory;
use crate::state::{Account, EMPTY_ACCOUNT};

/// `vm/interpreter.py:STACK_DEPTH_LIMIT`: the top frame is at depth 0.
pub(crate) const STACK_DEPTH_LIMIT: usize = 1024;

const WRITE_IN_STATIC_CONTEXT: Halt = Halt::Exception(Exception::WriteInStaticContext);

/// A child a CALL or CREATE set up, and what its caller needs when it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pending {
    /// The child's execution gas, the stipend included.
    pub gas: u64,
    pub reservoir: u64,
    pub value: U256,
    pub caller: Address,
    /// `current_target`: for a CREATE, the new account.
    pub target: Address,
    pub is_static: bool,
    /// The caller paid a new account's state gas, which the child's failure gives back.
    pub new_account_charged: bool,
    pub kind: PendingKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingKind {
    Call {
        code_address: Address,
        code_hash: B256,
        /// `should_transfer_value`: false for DELEGATECALL.
        transfer: bool,
        disable_precompiles: bool,
        /// The calldata: bytes `start .. start + len` of the shared memory buffer.
        input: (usize, usize),
        /// Where the output goes in the caller's memory: offset and size.
        output: (usize, usize),
    },
    Create {
        /// The initcode in the caller's memory: offset and length.
        init: (usize, usize),
    },
}

/// Whether `address` is in the accessed addresses: the precompiles are, unless the frame runs
/// a system call that starts with none ([`crate::environment::TxEnv::precompiles_warm`]).
pub(crate) fn is_warm<F: Fork, H: Host>(host: &H, address: &Address) -> bool {
    (F::is_precompile(address) && host.tx().precompiles_warm) || host.is_account_warm(address)
}

/// Adds `address` to the accessed addresses.
pub(crate) fn warm<F: Fork, H: Host>(host: &mut H, address: &Address) {
    if !(F::is_precompile(address) && host.tx().precompiles_warm) {
        host.warm_account(address);
    }
}

/// The access cost of `address` (warm or cold), warming it as the spec's
/// `accessed_addresses.add` does before the charge, when `gas` covers a cold access. Below it a
/// cold address fails the charge, and its frame's halt drops the warm mark but would keep the
/// entry the mark made, which no gas pays for: such an address is only priced.
pub(crate) fn access<F: Fork, H: Host>(host: &mut H, address: &Address, gas: u64) -> u64 {
    let precompile_warm = F::is_precompile(address) && host.tx().precompiles_warm;
    let cold = if precompile_warm {
        false
    } else if gas < F::GAS_COLD_ACCOUNT_ACCESS {
        cold_account(host, address)
    } else {
        host.warm_account(address)
    };
    access_cost::<F>(cold)
}

/// Whether an address a frame cannot pay a cold access for is cold. Out of line, as few frames
/// come to an access this short of gas.
#[cold]
#[inline(never)]
fn cold_account<H: Host>(host: &H, address: &Address) -> bool {
    !host.is_account_warm(address)
}

fn access_cost<F: Fork>(is_cold: bool) -> u64 {
    if is_cold {
        F::GAS_COLD_ACCOUNT_ACCESS
    } else {
        F::GAS_WARM_ACCESS
    }
}

/// `is_account_alive`.
fn is_alive<H: Host>(host: &mut H, address: &Address) -> Result<bool, Halt> {
    let account = host.account(address).map_err(Halt::Abort)?;
    Ok(account != EMPTY_ACCOUNT)
}

/// The code hash of `address`, its code read as the spec's `get_code` reads it (a code the
/// witness lacks makes the block invalid).
fn read_code_hash<H: Host>(host: &mut H, address: &Address) -> Result<B256, Halt> {
    let hash = host.account(address).map_err(Halt::Abort)?.code_hash;
    host.code(&hash).map_err(Halt::Abort)?;
    Ok(hash)
}

/// `calculate_delegation_cost` of `address`, which it reads with its code: the account whose
/// code runs, `address`'s own code hash (the code that runs unless it delegates), and for a
/// delegation the delegate's access cost (one level only); the caller reads the
/// delegate's code once it has checked that cost.
fn resolve<F: Fork, H: Host>(
    host: &mut H,
    address: &Address,
) -> Result<(Address, B256, Option<u64>), Halt> {
    let hash = host.account(address).map_err(Halt::Abort)?.code_hash;
    let delegate = crate::delegation::delegated_address(host.code(&hash).map_err(Halt::Abort)?);
    Ok(match delegate {
        None => (*address, hash, None),
        Some(delegate) => {
            let cost = access_cost::<F>(!is_warm::<F, H>(host, &delegate));
            (delegate, hash, Some(cost))
        }
    })
}

/// `calculate_gas_extend_memory` over a call's input and output ranges: the end they reach,
/// the cost of growing to it, and the ranges themselves (empty for a zero size, whatever the
/// offset).
#[allow(clippy::type_complexity)]
fn call_memory<F: Fork>(
    frame: &Frame<'_>,
    input: (&Word, &Word),
    output: (&Word, &Word),
) -> Result<(u64, u64, (usize, usize), (usize, usize)), Halt> {
    let input_end = memory::range_end(input.0, input.1)?;
    let output_end = memory::range_end(output.0, output.1)?;
    let end = input_end.max(output_end);
    let cost = frame
        .memory_ref()
        .expansion_cost(end, F::GAS_MEMORY_PER_WORD)?;
    // A nonzero size passed `range_end`, so the offset and the size fit in 64 bits.
    let range = |end: u64, offset: &Word, size: &Word| {
        if end == 0 {
            (0, 0)
        } else {
            (offset[0] as usize, size[0] as usize)
        }
    };
    Ok((
        end,
        cost,
        range(input_end, input.0, input.1),
        range(output_end, output.0, output.1),
    ))
}

/// The CALL family's operands after the gas and the address.
struct CallRanges {
    end: u64,
    memory_cost: u64,
    input: (usize, usize),
    output: (usize, usize),
}

fn pop_ranges(frame: &mut Frame<'_>) -> Result<[Word; 4], Halt> {
    Ok([frame.pop()?, frame.pop()?, frame.pop()?, frame.pop()?])
}

fn ranges<F: Fork>(frame: &Frame<'_>, words: &[Word; 4]) -> Result<CallRanges, Halt> {
    let [input_offset, input_size, output_offset, output_size] = words;
    let (end, memory_cost, input, output) = call_memory::<F>(
        frame,
        (input_offset, input_size),
        (output_offset, output_size),
    )?;
    Ok(CallRanges {
        end,
        memory_cost,
        input,
        output,
    })
}

/// What `generic_call` needs besides the frame.
struct Call {
    gas: u64,
    reservoir: u64,
    value: U256,
    caller: Address,
    to: Address,
    code_address: Address,
    code_hash: B256,
    transfer: bool,
    is_static: bool,
    disable_precompiles: bool,
    ranges: CallRanges,
    new_account_charged: bool,
    insufficient_balance: bool,
}

/// `generic_call` up to the dispatch: the return data emptied, then the aborts that spawn no
/// child (the depth limit, a balance short of the value), which give both grants and any new
/// account's state gas back and push 0. Otherwise the child is made in place if the host can
/// ([`Host::call_in_place`]), or left for the frame stack.
///
/// In line: out of line, its caller would write each of the call's addresses, hashes and value
/// into `call` on its stack and this would copy each again into the request, a DMA call per
/// field on ZisK either way; in line, each goes from where it was found to the request once.
#[inline(always)]
fn generic_call<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H, call: Call) -> Step {
    frame.return_data.clear();
    if frame.depth + 1 > STACK_DEPTH_LIMIT || call.insufficient_balance {
        frame.with_meter(|meter| {
            meter.restore_child_gas(call.gas, call.reservoir);
            if call.new_account_charged {
                meter.credit_state_gas_refund(F::STATE_GAS_NEW_ACCOUNT);
            }
        });
        frame.push([0; 4])?;
        frame.pc += 1;
        return Ok(());
    }
    let base = frame.memory_ref().base_offset();
    let (input_offset, input_len) = call.ranges.input;
    frame.pending = Some(Pending {
        gas: call.gas,
        reservoir: call.reservoir,
        value: call.value,
        caller: call.caller,
        target: call.to,
        is_static: call.is_static || frame.is_static,
        new_account_charged: call.new_account_charged,
        kind: PendingKind::Call {
            code_address: call.code_address,
            code_hash: call.code_hash,
            transfer: call.transfer,
            disable_precompiles: call.disable_precompiles,
            input: (base.saturating_add(input_offset), input_len),
            output: call.ranges.output,
        },
    });
    frame.pc += 1;
    // Only a child at an account without code is offered to the host: one comparison, which
    // leaves the handler's way into code free of calls. A precompile at an account with code,
    // which no chain has, takes a frame, where `crate::frames` runs it all the same.
    if host.is_empty_code(&call.code_hash) {
        frame.forget_own_balance();
        if let Some(step) = host.call_in_place::<F>(frame) {
            return step;
        }
    }
    Err(Halt::Child)
}

/// `call`.
pub(crate) fn call<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let gas = U256(frame.pop()?);
    let to = masked_address(&frame.pop()?);
    let value = U256(frame.pop()?);
    let words = pop_ranges(frame)?;
    if frame.is_static && !value.is_zero() {
        return Err(WRITE_IN_STATIC_CONTEXT);
    }
    let ranges = ranges::<F>(frame, &words)?;
    let is_cold = !is_warm::<F, H>(host, &to);
    let access = access_cost::<F>(is_cold);
    let transfer = if value.is_zero() {
        0
    } else {
        F::GAS_CALL_VALUE
    };
    frame.check_gas(
        access
            .saturating_add(transfer)
            .saturating_add(ranges.memory_cost),
    )?;
    if is_cold {
        warm::<F, H>(host, &to);
    }
    let mut extra = access + transfer;
    let (code_address, mut code_hash, delegation) = resolve::<F, H>(host, &to)?;
    if let Some(cost) = delegation {
        extra += cost;
        frame.check_gas(extra.saturating_add(ranges.memory_cost))?;
        warm::<F, H>(host, &code_address);
        code_hash = read_code_hash(host, &code_address)?;
    }
    frame.charge(extra.saturating_add(ranges.memory_cost))?;
    let new_account_charged = !value.is_zero() && !is_alive(host, &to)?;
    if new_account_charged {
        frame.charge_state_gas(F::STATE_GAS_NEW_ACCOUNT)?;
    }
    let (cost, child_gas) = gas::message_call_gas::<F>(&value, &gas, frame.gas_left(), 0, 0);
    frame.charge(cost)?;
    let reservoir = frame.with_meter(GasMeter::drain_state_gas_reservoir);
    frame.memory_mut_ref().grow(ranges.end);
    let balance = host.account(&frame.address).map_err(Halt::Abort)?.balance;
    let caller = frame.address;
    generic_call::<F, H>(
        frame,
        host,
        Call {
            gas: child_gas,
            reservoir,
            value,
            caller,
            to,
            code_address,
            code_hash,
            transfer: true,
            is_static: false,
            disable_precompiles: delegation.is_some(),
            ranges,
            new_account_charged,
            insufficient_balance: balance < value,
        },
    )
}

/// `callcode`: `code_address`'s code on the frame's own account, with the frame's value
/// transfer to itself. Allowed with value in a static frame.
pub(crate) fn callcode<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let gas = U256(frame.pop()?);
    let code_address = masked_address(&frame.pop()?);
    let value = U256(frame.pop()?);
    let words = pop_ranges(frame)?;
    let to = frame.address;
    let ranges = ranges::<F>(frame, &words)?;
    let is_cold = !is_warm::<F, H>(host, &code_address);
    let access = access_cost::<F>(is_cold);
    let transfer = if value.is_zero() {
        0
    } else {
        F::GAS_CALL_VALUE
    };
    frame.check_gas(
        access
            .saturating_add(ranges.memory_cost)
            .saturating_add(transfer),
    )?;
    if is_cold {
        warm::<F, H>(host, &code_address);
    }
    let mut extra = access + transfer;
    let (code_address, code_hash, delegation) =
        delegated_code::<F, H>(frame, host, &code_address, &mut extra, ranges.memory_cost)?;
    let (cost, child_gas) =
        gas::message_call_gas::<F>(&value, &gas, frame.gas_left(), ranges.memory_cost, extra);
    frame.charge(cost.saturating_add(ranges.memory_cost))?;
    let reservoir = frame.with_meter(GasMeter::drain_state_gas_reservoir);
    frame.memory_mut_ref().grow(ranges.end);
    let balance = host.account(&frame.address).map_err(Halt::Abort)?.balance;
    generic_call::<F, H>(
        frame,
        host,
        Call {
            gas: child_gas,
            reservoir,
            value,
            caller: to,
            to,
            code_address,
            code_hash,
            transfer: true,
            is_static: false,
            disable_precompiles: delegation,
            ranges,
            new_account_charged: false,
            insufficient_balance: balance < value,
        },
    )
}

/// The delegation step CALLCODE, DELEGATECALL and STATICCALL share: `address`'s delegate, if
/// any, adds its access cost to `extra`, which must then be affordable with the memory, and is
/// warmed; the code that runs is read. Returns its account, its code hash and whether it is a
/// delegate.
fn delegated_code<F: Fork, H: Host>(
    frame: &Frame<'_>,
    host: &mut H,
    address: &Address,
    extra: &mut u64,
    memory_cost: u64,
) -> Result<(Address, B256, bool), Halt> {
    let (code_address, mut hash, delegation) = resolve::<F, H>(host, address)?;
    if let Some(cost) = delegation {
        *extra += cost;
        frame.check_gas(extra.saturating_add(memory_cost))?;
        warm::<F, H>(host, &code_address);
        hash = read_code_hash(host, &code_address)?;
    }
    Ok((code_address, hash, delegation.is_some()))
}

/// `delegatecall`: `code_address`'s code with the frame's caller, value and account; no value
/// moves.
pub(crate) fn delegatecall<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let gas = U256(frame.pop()?);
    let code_address = masked_address(&frame.pop()?);
    let words = pop_ranges(frame)?;
    let ranges = ranges::<F>(frame, &words)?;
    let is_cold = !is_warm::<F, H>(host, &code_address);
    let access = access_cost::<F>(is_cold);
    frame.check_gas(access.saturating_add(ranges.memory_cost))?;
    if is_cold {
        warm::<F, H>(host, &code_address);
    }
    let mut extra = access;
    let (code_address, code_hash, delegation) =
        delegated_code::<F, H>(frame, host, &code_address, &mut extra, ranges.memory_cost)?;
    let (cost, child_gas) = gas::message_call_gas::<F>(
        &U256::ZERO,
        &gas,
        frame.gas_left(),
        ranges.memory_cost,
        extra,
    );
    frame.charge(cost.saturating_add(ranges.memory_cost))?;
    let reservoir = frame.with_meter(GasMeter::drain_state_gas_reservoir);
    frame.memory_mut_ref().grow(ranges.end);
    let (value, caller, to) = (frame.value, frame.caller, frame.address);
    generic_call::<F, H>(
        frame,
        host,
        Call {
            gas: child_gas,
            reservoir,
            value,
            caller,
            to,
            code_address,
            code_hash,
            transfer: false,
            is_static: false,
            disable_precompiles: delegation,
            ranges,
            new_account_charged: false,
            insufficient_balance: false,
        },
    )
}

/// `staticcall`: the child and everything it calls cannot write.
pub(crate) fn staticcall<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let gas = U256(frame.pop()?);
    let to = masked_address(&frame.pop()?);
    let words = pop_ranges(frame)?;
    let ranges = ranges::<F>(frame, &words)?;
    let is_cold = !is_warm::<F, H>(host, &to);
    let access = access_cost::<F>(is_cold);
    frame.check_gas(access.saturating_add(ranges.memory_cost))?;
    if is_cold {
        warm::<F, H>(host, &to);
    }
    let mut extra = access;
    let (code_address, code_hash, delegation) =
        delegated_code::<F, H>(frame, host, &to, &mut extra, ranges.memory_cost)?;
    let (cost, child_gas) = gas::message_call_gas::<F>(
        &U256::ZERO,
        &gas,
        frame.gas_left(),
        ranges.memory_cost,
        extra,
    );
    frame.charge(cost.saturating_add(ranges.memory_cost))?;
    let reservoir = frame.with_meter(GasMeter::drain_state_gas_reservoir);
    frame.memory_mut_ref().grow(ranges.end);
    let caller = frame.address;
    generic_call::<F, H>(
        frame,
        host,
        Call {
            gas: child_gas,
            reservoir,
            value: U256::ZERO,
            caller,
            to,
            code_address,
            code_hash,
            transfer: true,
            is_static: true,
            disable_precompiles: delegation,
            ranges,
            new_account_charged: false,
            insufficient_balance: false,
        },
    )
}

/// BPO2's `access_delegation`: `address`'s code read and, for a delegation, the delegate
/// warmed and its code read, all before any charge, `gas` left for the delegate's access.
/// `address` is warm ([`cold_call_short_of_gas`] takes the other case). Returns the account
/// whose code runs, that code's hash, whether it is a delegate, and the delegate's access cost.
fn access_delegation<F: Fork, H: Host>(
    host: &mut H,
    address: &Address,
    gas: u64,
) -> Result<(Address, B256, bool, u64), Halt> {
    let hash = host.account(address).map_err(Halt::Abort)?.code_hash;
    let delegate = crate::delegation::delegated_address(host.code(&hash).map_err(Halt::Abort)?);
    match delegate {
        None => Ok((*address, hash, false, 0)),
        Some(delegate) => access_delegate::<F, H>(host, &delegate, gas),
    }
}

/// [`access_delegation`]'s delegate: warmed when `gas` covers a cold access, then read. Out of
/// line, as few calls go to a delegated account.
#[inline(never)]
fn access_delegate<F: Fork, H: Host>(
    host: &mut H,
    delegate: &Address,
    gas: u64,
) -> Result<(Address, B256, bool, u64), Halt> {
    let cost = access::<F, H>(host, delegate, gas);
    let paid = gas >= F::GAS_COLD_ACCOUNT_ACCESS;
    let hash = read_before_charge::<F, H>(host, delegate, paid)?.code_hash;
    host.code(&hash).map_err(Halt::Abort)?;
    Ok((*delegate, hash, true, cost))
}

/// An account BPO2 reads before the charge that pays for it. The overlay keeps the read only
/// when the account is warm by then: `paid` (its frame had the gas for a cold access, which
/// warmed it) or warm before. An account read cold by a frame that cannot pay fails the charge,
/// and is read without a trace, so the halt keeps nothing no gas paid for.
fn read_before_charge<F: Fork, H: Host>(
    host: &mut H,
    address: &Address,
    paid: bool,
) -> Result<Account, Halt> {
    let read = if paid || is_warm::<F, H>(host, address) {
        host.account(address)
    } else {
        host.account_uncached(address)
    };
    read.map_err(Halt::Abort)
}

/// A BPO2 call to a cold `address` by a frame that cannot pay a cold access, which fails its
/// charge: the reads the spec makes first ([`access_delegation`], and `address` again for its
/// liveness when `value` moves), without a trace, then the failure. Out of line, as few frames
/// come to a call this short of gas.
#[cold]
#[inline(never)]
fn cold_call_short_of_gas<F: Fork, H: Host>(host: &mut H, address: &Address, value: bool) -> Step {
    let hash = read_before_charge::<F, H>(host, address, false)?.code_hash;
    if let Some(delegate) =
        crate::delegation::delegated_address(host.code(&hash).map_err(Halt::Abort)?)
    {
        let hash = read_before_charge::<F, H>(host, &delegate, false)?.code_hash;
        host.code(&hash).map_err(Halt::Abort)?;
    }
    if value {
        read_before_charge::<F, H>(host, address, false)?;
    }
    Err(OUT_OF_GAS)
}

/// BPO2's `call`: the target warmed and read (its delegate too), its creation priced when value
/// would revive it, then one charge, then the static check for a call that moves value. A
/// memory range no gas can pay for fails at the charge, after the reads, as the spec's
/// unbounded integers make it.
pub(crate) fn call_reading_first<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let gas = U256(frame.pop()?);
    let to = masked_address(&frame.pop()?);
    let value = U256(frame.pop()?);
    let words = pop_ranges(frame)?;
    let ranges = ranges::<F>(frame, &words);
    let gas_left = frame.gas_left();
    if gas_left < F::GAS_COLD_ACCOUNT_ACCESS && !is_warm::<F, H>(host, &to) {
        return cold_call_short_of_gas::<F, H>(host, &to, !value.is_zero());
    }
    let mut access = access::<F, H>(host, &to, gas_left);
    let (code_address, code_hash, delegated, delegate_cost) =
        access_delegation::<F, H>(host, &to, gas_left.saturating_sub(access))?;
    access += delegate_cost;
    let create = if value.is_zero() || is_alive(host, &to)? {
        0
    } else {
        F::GAS_NEW_ACCOUNT
    };
    let transfer = if value.is_zero() {
        0
    } else {
        F::GAS_CALL_VALUE
    };
    let ranges = ranges?;
    let (cost, child_gas) = gas::message_call_gas::<F>(
        &value,
        &gas,
        frame.gas_left(),
        ranges.memory_cost,
        access + create + transfer,
    );
    frame.charge(cost.saturating_add(ranges.memory_cost))?;
    if frame.is_static && !value.is_zero() {
        return Err(WRITE_IN_STATIC_CONTEXT);
    }
    frame.memory_mut_ref().grow(ranges.end);
    let balance = host.account(&frame.address).map_err(Halt::Abort)?.balance;
    let caller = frame.address;
    generic_call::<F, H>(
        frame,
        host,
        Call {
            gas: child_gas,
            reservoir: 0,
            value,
            caller,
            to,
            code_address,
            code_hash,
            transfer: true,
            is_static: false,
            disable_precompiles: delegated,
            ranges,
            new_account_charged: false,
            insufficient_balance: balance < value,
        },
    )
}

/// BPO2's `callcode`, `delegatecall` and `staticcall`, which differ only in what they pop and
/// the call they set up: `code_address` warmed and read (its delegate too), then one charge of
/// the access, the transfer for a CALLCODE with value, the forwarded gas and the memory.
fn delegating_call_reading_first<F: Fork, H: Host>(
    frame: &mut Frame<'_>,
    host: &mut H,
    kind: CallKind,
) -> Step {
    let gas = U256(frame.pop()?);
    let address = masked_address(&frame.pop()?);
    let value = match kind {
        CallKind::CallCode => U256(frame.pop()?),
        CallKind::DelegateCall | CallKind::StaticCall => U256::ZERO,
    };
    let words = pop_ranges(frame)?;
    let ranges = ranges::<F>(frame, &words);
    let gas_left = frame.gas_left();
    if gas_left < F::GAS_COLD_ACCOUNT_ACCESS && !is_warm::<F, H>(host, &address) {
        return cold_call_short_of_gas::<F, H>(host, &address, false);
    }
    let mut extra = access::<F, H>(host, &address, gas_left);
    let (code_address, code_hash, delegated, delegate_cost) =
        access_delegation::<F, H>(host, &address, gas_left.saturating_sub(extra))?;
    extra += delegate_cost;
    if !value.is_zero() {
        extra += F::GAS_CALL_VALUE;
    }
    let ranges = ranges?;
    let (cost, child_gas) =
        gas::message_call_gas::<F>(&value, &gas, frame.gas_left(), ranges.memory_cost, extra);
    frame.charge(cost.saturating_add(ranges.memory_cost))?;
    frame.memory_mut_ref().grow(ranges.end);
    let (value, caller, to, insufficient_balance) = match kind {
        CallKind::CallCode => {
            let balance = host.account(&frame.address).map_err(Halt::Abort)?.balance;
            (value, frame.address, frame.address, balance < value)
        }
        CallKind::DelegateCall => (frame.value, frame.caller, frame.address, false),
        CallKind::StaticCall => (U256::ZERO, frame.address, address, false),
    };
    generic_call::<F, H>(
        frame,
        host,
        Call {
            gas: child_gas,
            reservoir: 0,
            value,
            caller,
            to,
            code_address,
            code_hash,
            transfer: !matches!(kind, CallKind::DelegateCall),
            is_static: matches!(kind, CallKind::StaticCall),
            disable_precompiles: delegated,
            ranges,
            new_account_charged: false,
            insufficient_balance,
        },
    )
}

#[derive(Clone, Copy)]
enum CallKind {
    CallCode,
    DelegateCall,
    StaticCall,
}

/// BPO2's `callcode`.
pub(crate) fn callcode_reading_first<F: Fork, H: Host>(
    frame: &mut Frame<'_>,
    host: &mut H,
) -> Step {
    delegating_call_reading_first::<F, H>(frame, host, CallKind::CallCode)
}

/// BPO2's `delegatecall`.
pub(crate) fn delegatecall_reading_first<F: Fork, H: Host>(
    frame: &mut Frame<'_>,
    host: &mut H,
) -> Step {
    delegating_call_reading_first::<F, H>(frame, host, CallKind::DelegateCall)
}

/// BPO2's `staticcall`.
pub(crate) fn staticcall_reading_first<F: Fork, H: Host>(
    frame: &mut Frame<'_>,
    host: &mut H,
) -> Step {
    delegating_call_reading_first::<F, H>(frame, host, CallKind::StaticCall)
}

/// `compute_contract_address`: `keccak256(rlp([sender, nonce]))[12:]`.
pub(crate) fn contract_address(
    sender: &Address,
    nonce: &U256,
    keccak256: impl Fn(&[u8]) -> B256,
) -> Address {
    // A list of a 20-byte string and an integer of at most 32 bytes: a payload of at most 54
    // bytes, so a one-byte list header.
    let mut encoding = [0u8; 1 + 21 + 33];
    encoding[1] = 0x80 + 20;
    encoding[2..22].copy_from_slice(&sender.0);
    let digits = nonce.to_be_bytes();
    let digits = digits
        .get(32 - nonce.byte_len().min(32)..)
        .unwrap_or_default();
    let mut len = 22;
    match digits {
        [] => {
            encoding[len] = 0x80;
            len += 1;
        }
        [digit] if *digit < 0x80 => {
            encoding[len] = *digit;
            len += 1;
        }
        _ => {
            encoding[len] = 0x80 + digits.len() as u8;
            encoding[len + 1..len + 1 + digits.len()].copy_from_slice(digits);
            len += 1 + digits.len();
        }
    }
    encoding[0] = 0xc0 + (len - 1) as u8;
    address_of_hash(&keccak256(&encoding[..len]))
}

/// `compute_create2_contract_address`: `keccak256(0xff ‖ sender ‖ salt ‖ keccak256(initcode))
/// [12:]`.
pub(crate) fn create2_address(
    sender: &Address,
    salt: &B256,
    init_code: &[u8],
    keccak256: impl Fn(&[u8]) -> B256,
) -> Address {
    let mut preimage = [0u8; 1 + 20 + 32 + 32];
    preimage[0] = 0xff;
    preimage[1..21].copy_from_slice(&sender.0);
    preimage[21..53].copy_from_slice(&salt.0);
    preimage[53..].copy_from_slice(&keccak256(init_code).0);
    address_of_hash(&keccak256(&preimage))
}

fn address_of_hash(hash: &B256) -> Address {
    let mut address = [0u8; 20];
    address.copy_from_slice(&hash.0[12..]);
    Address(address)
}

/// The memory range a CREATE reads its initcode from, charged with the access, the initcode's
/// words and `per_word` more gas a word (CREATE2's hashing): its offset and size.
fn charge_create<F: Fork>(
    frame: &mut Frame<'_>,
    offset: &Word,
    size: &Word,
    per_word: u64,
) -> Result<(usize, usize), Halt> {
    let end = memory::range_end(offset, size)?;
    let memory_cost = frame
        .memory_ref()
        .expansion_cost(end, F::GAS_MEMORY_PER_WORD)?;
    // A nonzero size passed `range_end`, so it fits in 64 bits.
    let size = if end == 0 { 0 } else { size[0] };
    let words = size.div_ceil(32);
    let cost = F::GAS_CREATE_ACCESS
        .saturating_add(memory_cost)
        .saturating_add(F::GAS_CODE_INIT_PER_WORD.saturating_mul(words))
        .saturating_add(per_word.saturating_mul(words));
    frame.charge(cost)?;
    if size > F::MAX_INIT_CODE_SIZE as u64 {
        return Err(OUT_OF_GAS);
    }
    frame.memory_mut_ref().grow(end);
    if end == 0 {
        return Ok((0, 0));
    }
    Ok((offset[0] as usize, size as usize))
}

/// `create`: the address from the frame's nonce.
pub(crate) fn create<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    if frame.is_static {
        return Err(WRITE_IN_STATIC_CONTEXT);
    }
    let endowment = U256(frame.pop()?);
    let offset = frame.pop()?;
    let size = frame.pop()?;
    let init = charge_create::<F>(frame, &offset, &size, 0)?;
    let nonce = host.account(&frame.address).map_err(Halt::Abort)?.nonce;
    let address = contract_address(&frame.address, &nonce, |data| host.keccak256(data));
    generic_create::<F, H>(frame, host, endowment, address, init)
}

/// `create2`: the address from a salt and the initcode's hash.
pub(crate) fn create2<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    if frame.is_static {
        return Err(WRITE_IN_STATIC_CONTEXT);
    }
    let endowment = U256(frame.pop()?);
    let offset = frame.pop()?;
    let size = frame.pop()?;
    let salt = B256(U256(frame.pop()?).to_be_bytes());
    let init = charge_create::<F>(frame, &offset, &size, F::GAS_KECCAK256_PER_WORD)?;
    let init_code = frame
        .memory()
        .get(init.0..init.0.saturating_add(init.1))
        .ok_or(OUT_OF_GAS)?;
    let address = create2_address(&frame.address, &salt, init_code, |data| {
        host.keccak256(data)
    });
    generic_create::<F, H>(frame, host, endowment, address, init)
}

/// `generic_create` up to the dispatch: the return data emptied; the aborts that charge nothing
/// (a balance short of the endowment, a nonce at 2^64 - 1, the depth limit); the new address
/// warmed and, if not alive, its state gas charged; all but a 64th of the gas withheld; a
/// collision then keeps the withheld gas and only bumps the nonce. Otherwise the child is left
/// for the frame stack, with the reservoir and the creator's nonce bumped.
fn generic_create<F: Fork, H: Host>(
    frame: &mut Frame<'_>,
    host: &mut H,
    endowment: U256,
    address: Address,
    init: (usize, usize),
) -> Step {
    frame.return_data.clear();
    let creator = frame.address;
    let sender = host.account(&creator).map_err(Halt::Abort)?;
    if sender.balance < endowment
        || sender.nonce == U256::from_u64(u64::MAX)
        || frame.depth + 1 > STACK_DEPTH_LIMIT
    {
        frame.push([0; 4])?;
        frame.pc += 1;
        return Ok(());
    }
    warm::<F, H>(host, &address);
    let new_account_charged = !is_alive(host, &address)?;
    if new_account_charged {
        frame.charge_state_gas(F::STATE_GAS_NEW_ACCOUNT)?;
    }
    let gas = frame.with_meter(GasMeter::withhold_create_gas);
    // `account_deployable`.
    let target = host.account(&address).map_err(Halt::Abort)?;
    if target.nonce != U256::ZERO || target.code_hash != KECCAK_EMPTY {
        host.increment_nonce(&creator).map_err(Halt::Abort)?;
        frame.push([0; 4])?;
        frame.pc += 1;
        return Ok(());
    }
    let reservoir = frame.with_meter(GasMeter::drain_state_gas_reservoir);
    host.increment_nonce(&creator).map_err(Halt::Abort)?;
    frame.pending = Some(Pending {
        gas,
        reservoir,
        value: endowment,
        caller: creator,
        target: address,
        is_static: false,
        new_account_charged,
        kind: PendingKind::Create { init },
    });
    frame.pc += 1;
    Err(Halt::Child)
}

/// `selfdestruct` (EIP-6780, EIP-8246): the whole balance to the beneficiary, the account
/// scheduled for clearing only if this transaction created it, and the frame halts. A
/// beneficiary that is not alive costs a write and a new account when there is a balance to
/// move; execution gas is charged before state gas.
pub(crate) fn selfdestruct<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    if frame.is_static {
        return Err(WRITE_IN_STATIC_CONTEXT);
    }
    let beneficiary = masked_address(&frame.pop()?);
    let is_cold = !is_warm::<F, H>(host, &beneficiary);
    let mut gas_cost = F::GAS_SELFDESTRUCT;
    if is_cold {
        gas_cost += F::GAS_COLD_ACCOUNT_ACCESS;
    }
    frame.check_gas(gas_cost)?;
    if is_cold {
        warm::<F, H>(host, &beneficiary);
    }
    let originator = frame.address;
    let creates_beneficiary = !is_alive(host, &beneficiary)?
        && !host
            .account(&originator)
            .map_err(Halt::Abort)?
            .balance
            .is_zero();
    let (state_gas, write_gas) = if creates_beneficiary {
        (F::STATE_GAS_NEW_ACCOUNT, F::GAS_ACCOUNT_WRITE)
    } else {
        (0, 0)
    };
    frame.charge(gas_cost + write_gas)?;
    frame.charge_state_gas(state_gas)?;
    let balance = host.account(&originator).map_err(Halt::Abort)?.balance;
    host.transfer(&originator, &beneficiary, balance)
        .map_err(Halt::Abort)?;
    if F::TRANSFER_LOGS && beneficiary != originator {
        host.transfer_log(&originator, &beneficiary, &balance);
    }
    if host.is_created(&originator) {
        host.schedule_deletion(&originator);
    }
    Err(Halt::Stop)
}

/// BPO2's `selfdestruct`: the beneficiary warmed and read, and the originator's balance read
/// when the beneficiary is not alive, before the charge; then the static check; the balance
/// moves, and a contract created in this transaction loses what it holds (the burn) and is
/// scheduled for destruction (EIP-6780).
pub(crate) fn selfdestruct_reading_first<F: Fork, H: Host>(
    frame: &mut Frame<'_>,
    host: &mut H,
) -> Step {
    let beneficiary = masked_address(&frame.pop()?);
    let mut gas_cost = F::GAS_SELFDESTRUCT;
    let paid = frame.gas_left() >= F::GAS_COLD_ACCOUNT_ACCESS;
    if !is_warm::<F, H>(host, &beneficiary) {
        // Warmed only when the frame can pay the cold access, as `access` does.
        if paid {
            warm::<F, H>(host, &beneficiary);
        }
        gas_cost += F::GAS_COLD_ACCOUNT_ACCESS;
    }
    let originator = frame.address;
    if read_before_charge::<F, H>(host, &beneficiary, paid)? == EMPTY_ACCOUNT
        && !host
            .account(&originator)
            .map_err(Halt::Abort)?
            .balance
            .is_zero()
    {
        gas_cost += F::GAS_NEW_ACCOUNT;
    }
    frame.charge(gas_cost)?;
    if frame.is_static {
        return Err(WRITE_IN_STATIC_CONTEXT);
    }
    let balance = host.account(&originator).map_err(Halt::Abort)?.balance;
    host.transfer(&originator, &beneficiary, balance)
        .map_err(Halt::Abort)?;
    if host.is_created(&originator) {
        host.set_balance(&originator, U256::ZERO)
            .map_err(Halt::Abort)?;
        host.schedule_deletion(&originator);
    }
    Err(Halt::Stop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::{Crypto, HostCrypto};

    fn keccak256(data: &[u8]) -> B256 {
        HostCrypto.keccak256(data)
    }

    use crate::code::Code;
    use crate::environment::{BlockEnv, NO_BLOCK, NO_TX, TxEnv};
    use crate::fork::Amsterdam;
    use crate::interpreter::{Message, Pool};
    use crate::state::{Account, Fatal};
    use alloc::collections::BTreeMap;

    /// Accounts by address and nothing else: enough for the CALL and CREATE handlers. With
    /// `in_place`, every call is made in place and returns it, its request kept in `made`. With
    /// `empty_code`, that hash and no other is the empty code's.
    #[derive(Default)]
    struct Accounts {
        accounts: BTreeMap<Address, Account>,
        warm: alloc::vec::Vec<Address>,
        in_place: Option<Step>,
        made: Option<Pending>,
        empty_code: Option<B256>,
    }

    impl Host for Accounts {
        const STATE: bool = true;

        type Slot = ();

        fn slot(&mut self, _: &Address, _: &B256) {}

        fn is_slot_warm(&mut self, _: &()) -> bool {
            false
        }

        fn slot_is_warm(&self, _: &Address, _: &B256) -> bool {
            false
        }

        fn is_account_warm(&self, address: &Address) -> bool {
            self.warm.contains(address)
        }

        fn warm_slot(&mut self, _: &()) {}

        fn storage(&mut self, _: &()) -> Result<U256, Fatal> {
            Ok(U256::ZERO)
        }

        fn storage_original(&mut self, _: &()) -> Result<U256, Fatal> {
            Ok(U256::ZERO)
        }

        fn set_storage(&mut self, _: &(), _: U256) {}

        fn transient(&mut self, _: &Address, _: &B256) -> U256 {
            U256::ZERO
        }

        fn set_transient(&mut self, _: &Address, _: &B256, _: U256) {}

        fn warm_account(&mut self, address: &Address) -> bool {
            let cold = !self.warm.contains(address);
            if cold {
                self.warm.push(*address);
            }
            cold
        }

        fn account(&mut self, address: &Address) -> Result<Account, Fatal> {
            Ok(self.accounts.get(address).copied().unwrap_or(EMPTY_ACCOUNT))
        }

        fn code(&mut self, _: &B256) -> Result<&[u8], Fatal> {
            Ok(&[])
        }

        fn increment_nonce(&mut self, address: &Address) -> Result<(), Fatal> {
            let account = self.accounts.entry(*address).or_insert(EMPTY_ACCOUNT);
            account.nonce = account.nonce.wrapping_add(U256::ONE);
            Ok(())
        }

        fn transfer(&mut self, _: &Address, _: &Address, _: U256) -> Result<(), Fatal> {
            Ok(())
        }

        fn transfer_log(&mut self, _: &Address, _: &Address, _: &U256) {}

        fn set_balance(&mut self, _: &Address, _: U256) -> Result<(), Fatal> {
            Ok(())
        }

        fn is_created(&self, _: &Address) -> bool {
            false
        }

        fn schedule_deletion(&mut self, _: &Address) {}

        fn keccak256(&self, data: &[u8]) -> B256 {
            HostCrypto.keccak256(data)
        }

        fn log(&mut self, _: &Address, _: &[B256], _: &[u8]) {}

        fn block(&self) -> &BlockEnv<'_> {
            &NO_BLOCK
        }

        fn tx(&self) -> &TxEnv<'_> {
            &NO_TX
        }

        fn call_in_place<F: Fork>(&mut self, frame: &mut Frame<'_>) -> Option<Step> {
            let step = self.in_place?;
            self.made = frame.pending.take();
            Some(step)
        }

        fn is_empty_code(&self, code_hash: &B256) -> bool {
            *code_hash == self.empty_code.unwrap_or(KECCAK_EMPTY)
        }
    }

    const RUNNING: Address = Address([0xaa; 20]);
    const OTHER: Address = Address([0xbb; 20]);

    fn funded() -> Accounts {
        let funded = Account {
            nonce: U256::ONE,
            balance: U256::from_u64(10),
            code_hash: KECCAK_EMPTY,
        };
        let mut host = Accounts::default();
        host.accounts.insert(RUNNING, funded);
        host.accounts.insert(OTHER, funded);
        host
    }

    fn word(value: u64) -> Word {
        [value, 0, 0, 0]
    }

    /// A CALL of `OTHER` with 5,000 gas and one wei, at `depth`: its result and the frame.
    fn call_at(depth: usize, frame: &mut Frame<'_>, host: &mut Accounts) -> Step {
        frame.depth = depth;
        let other = crate::environment::address_word(&OTHER);
        for operand in [
            word(0),
            word(0),
            word(0),
            word(0),
            word(1),
            other,
            word(5_000),
        ] {
            frame.push(operand).unwrap();
        }
        call::<Amsterdam, Accounts>(frame, host)
    }

    #[test]
    fn at_the_depth_limit_a_call_and_a_create_spawn_nothing() {
        let code = Code::new(&[]);
        let mut pool = Pool::default();
        let message = Message {
            caller: Address::ZERO,
            target: RUNNING,
            value: U256::ZERO,
            data: &[],
            is_static: false,
        };
        let new_frame = |pool: &mut Pool| {
            Frame::for_message(&code, GasMeter::new(100_000, 50), message, pool.take())
        };

        // Depth 1,024: the call pays its access and value, then gives back the grant with its
        // stipend and the reservoir, and pushes 0 (`generic_call`'s abort).
        let mut frame = new_frame(&mut pool);
        let mut host = funded();
        frame.return_data.extend([1, 2, 3]);
        assert_eq!(call_at(STACK_DEPTH_LIMIT, &mut frame, &mut host), Ok(()));
        assert_eq!(frame.stack(), &[[0; 4]]);
        assert_eq!(frame.gas_left(), 100_000 - 3_000 - 11_300 + 2_300);
        assert_eq!(frame.meter().state_gas_left, 50);
        assert!(frame.pending.is_none() && frame.return_data.is_empty());

        // One level higher the child is left for the frame stack, with all but a 64th.
        let mut frame = new_frame(&mut pool);
        assert_eq!(
            call_at(STACK_DEPTH_LIMIT - 1, &mut frame, &mut funded()),
            Err(Halt::Child)
        );
        let pending = frame.pending.unwrap();
        assert_eq!((pending.gas, pending.reservoir), (5_000 + 2_300, 50));
        assert_eq!(frame.meter().state_gas_left, 0);

        // CREATE at depth 1,024: its own 12,000 is charged, nothing for the child, and 0 pushed.
        let mut frame = new_frame(&mut pool);
        frame.depth = STACK_DEPTH_LIMIT;
        for operand in [word(0), word(0), word(0)] {
            frame.push(operand).unwrap();
        }
        let mut host = funded();
        assert_eq!(create::<Amsterdam, Accounts>(&mut frame, &mut host), Ok(()));
        assert_eq!(frame.stack(), &[[0; 4]]);
        assert_eq!(frame.gas_left(), 100_000 - 12_000);
        assert_eq!(host.accounts[&RUNNING].nonce, U256::ONE);
    }

    #[test]
    fn a_call_made_in_place_is_asked_for_after_every_charge_and_goes_on_from_the_host() {
        let code = Code::new(&[]);
        let mut pool = Pool::default();
        let message = Message {
            caller: Address::ZERO,
            target: RUNNING,
            value: U256::ZERO,
            data: &[],
            is_static: false,
        };
        let new_frame = |pool: &mut Pool| {
            Frame::for_message(&code, GasMeter::new(100_000, 50), message, pool.take())
        };
        let in_place = |step: Step| {
            let mut host = funded();
            host.in_place = Some(step);
            host
        };

        // The host gets the request with every charge made, and the frame goes on after CALL.
        let mut frame = new_frame(&mut pool);
        let mut host = in_place(Ok(()));
        assert_eq!(call_at(0, &mut frame, &mut host), Ok(()));
        let made = host.made.unwrap();
        assert_eq!(
            (made.gas, made.reservoir, made.value, made.target),
            (5_000 + 2_300, 50, U256::ONE, OTHER)
        );
        assert_eq!(frame.pc, 1);
        assert_eq!(frame.gas_left(), 100_000 - 3_000 - 11_300 - 5_000);
        assert!(frame.pending.is_none());

        // The host's halt is the frame's.
        let mut frame = new_frame(&mut pool);
        assert_eq!(
            call_at(0, &mut frame, &mut in_place(Err(OUT_OF_GAS))),
            Err(OUT_OF_GAS)
        );

        // A child with code is never offered: it takes a frame.
        let mut frame = new_frame(&mut pool);
        let mut host = in_place(Ok(()));
        host.accounts.get_mut(&OTHER).unwrap().code_hash = B256([0x11; 32]);
        assert_eq!(call_at(0, &mut frame, &mut host), Err(Halt::Child));
        assert_eq!(host.made, None);
        assert_eq!(frame.pending.map(|pending| pending.target), Some(OTHER));

        // The aborts that spawn no child never reach the host: the depth limit, and a balance
        // short of the value.
        let mut frame = new_frame(&mut pool);
        let mut host = in_place(Ok(()));
        assert_eq!(call_at(STACK_DEPTH_LIMIT, &mut frame, &mut host), Ok(()));
        assert_eq!((host.made, frame.stack()), (None, &[[0; 4]][..]));
        let mut frame = new_frame(&mut pool);
        let mut host = in_place(Ok(()));
        host.accounts.get_mut(&RUNNING).unwrap().balance = U256::ZERO;
        assert_eq!(call_at(0, &mut frame, &mut host), Ok(()));
        assert_eq!((host.made, frame.stack()), (None, &[[0; 4]][..]));
    }

    #[test]
    fn the_host_tells_which_children_have_no_code() {
        let code = Code::new(&[]);
        let mut pool = Pool::default();
        let message = Message {
            caller: Address::ZERO,
            target: RUNNING,
            value: U256::ZERO,
            data: &[],
            is_static: false,
        };
        let new_frame = |pool: &mut Pool| {
            Frame::for_message(&code, GasMeter::new(100_000, 50), message, pool.take())
        };
        let marked = B256([0x11; 32]);
        let host_with = |empty_code: B256, other_code: B256| {
            let mut host = funded();
            host.in_place = Some(Ok(()));
            host.empty_code = Some(empty_code);
            host.accounts.get_mut(&OTHER).unwrap().code_hash = other_code;
            host
        };

        // A child whose code the host calls empty is offered, whatever its hash.
        let mut frame = new_frame(&mut pool);
        let mut host = host_with(marked, marked);
        assert_eq!(call_at(0, &mut frame, &mut host), Ok(()));
        assert_eq!(host.made.map(|made| made.target), Some(OTHER));

        // And one it does not is left for a frame, even at KECCAK_EMPTY.
        let mut frame = new_frame(&mut pool);
        let mut host = host_with(marked, KECCAK_EMPTY);
        assert_eq!(call_at(0, &mut frame, &mut host), Err(Halt::Child));
        assert_eq!(host.made, None);
        assert_eq!(frame.pending.map(|pending| pending.target), Some(OTHER));
    }

    fn address(hex: &str) -> Address {
        Address::from_slice(&primitives::hex::decode(hex).unwrap()).unwrap()
    }

    #[test]
    fn contract_addresses_follow_the_spec_encoding() {
        // `compute_contract_address` as the spec computes it, for nonces of every RLP shape:
        // zero (0x80), one byte below 0x80, one byte from 0x80, and longer.
        let sender = address("6ac7ea33f8831ea9dcc53393aaa88b25a785dbf0");
        for (nonce, expected) in [
            (0u64, "cd234a471b72ba2f1ccf0a70fcaba648a5eecd8d"),
            (1, "343c43a37d37dff08ae8c4a11544c718abb4fcf8"),
            (2, "f778b86fa74e846c4f0a1fbd1335fe81c00a0c91"),
            (3, "fffd933a0bc612844eaf0c6fe3e5b8e9b6c1d19c"),
        ] {
            assert_eq!(
                contract_address(&sender, &U256::from_u64(nonce), keccak256),
                address(expected),
                "{nonce}"
            );
        }
        // Wider nonces: keccak256(rlp([sender, nonce])) written out by hand.
        for nonce in [0x7fu64, 0x80, 0xff, 0x100, 0xffff_ffff, u64::MAX - 1] {
            let digits: Vec<u8> = nonce
                .to_be_bytes()
                .into_iter()
                .skip_while(|byte| *byte == 0)
                .collect();
            let mut payload = vec![0x94];
            payload.extend_from_slice(&sender.0);
            if digits.len() == 1 && digits[0] < 0x80 {
                payload.push(digits[0]);
            } else {
                payload.push(0x80 + digits.len() as u8);
                payload.extend_from_slice(&digits);
            }
            let mut encoding = vec![0xc0 + payload.len() as u8];
            encoding.extend_from_slice(&payload);
            let hash = HostCrypto.keccak256(&encoding);
            assert_eq!(
                contract_address(&sender, &U256::from_u64(nonce), keccak256),
                address_of_hash(&hash),
                "{nonce:#x}"
            );
        }
    }

    #[test]
    fn create2_addresses_follow_eip_1014() {
        // EIP-1014's examples 0, 1 and 4.
        let cases: [(&str, [u8; 32], &[u8], &str); 3] = [
            (
                "0000000000000000000000000000000000000000",
                [0; 32],
                &[0x00],
                "4d1a2e2bb4f88f0250f26ffff098b0b30b26bf38",
            ),
            (
                "deadbeef00000000000000000000000000000000",
                [0; 32],
                &[0x00],
                "b928f69bb1d91cd65274e3c79d8986362984fda3",
            ),
            (
                "0000000000000000000000000000000000000000",
                [0; 32],
                &[],
                "e33c0c7f7df4809055c3eba6c09cfe4baf1bd9e0",
            ),
        ];
        for (sender, salt, init_code, expected) in cases {
            assert_eq!(
                create2_address(&address(sender), &B256(salt), init_code, keccak256),
                address(expected)
            );
        }
    }
}
