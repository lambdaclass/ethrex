//! SLOAD, SSTORE, TLOAD and TSTORE (`vm/instructions/storage.py`):
//! EIP-2929 access costs, EIP-2200's stipend sentry, EIP-3529 refunds and EIP-8037's state gas
//! for a slot set from zero.
//!
//! Each reads state only where the spec does, after the checks it makes first: SLOAD after its
//! access charge, SSTORE after the sentry, so a frame that halts on gas never records the read
//! in the block access list. BPO2's SSTORE ([`sstore_reading_first`]) reads its slot before its
//! charge and its static check (`bpo2/vm/instructions/storage.py`), which the witness must then
//! hold.

use primitives::{Address, B256, U256};

use crate::fork::Fork;
use crate::interpreter::{Exception, Frame, Halt, Host, OUT_OF_GAS, Step, Word};

const WRITE_IN_STATIC_CONTEXT: Halt = Halt::Exception(Exception::WriteInStaticContext);

fn slot(word: Word) -> B256 {
    B256(U256(word).to_be_bytes())
}

/// `sload`.
pub(crate) fn sload<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let key = slot(frame.pop()?);
    if frame.gas_left() < F::GAS_COLD_STORAGE_ACCESS && cold_slot(host, &frame.address, &key) {
        return Err(OUT_OF_GAS);
    }
    let slot = host.slot(&frame.address, &key);
    let value = load_slot::<F, H>(host, &slot, |cost| frame.charge(cost))?;
    frame.push(value.0)?;
    frame.pc += 1;
    Ok(())
}

/// `sload`'s accesses of a slot [`Host::slot`] looked up: the warm charge, or the cold one with
/// the slot warmed first, through `charge`, then the read. [`sload`] and SLOAD's in-line arm in
/// the interpreter both run it, so the sequence and its order live here once.
#[inline(always)]
pub(crate) fn load_slot<F: Fork, H: Host>(
    host: &mut H,
    slot: &H::Slot,
    mut charge: impl FnMut(u64) -> Step,
) -> Result<U256, Halt> {
    if host.is_slot_warm(slot) {
        charge(F::GAS_WARM_ACCESS)?;
    } else {
        host.warm_slot(slot);
        charge(F::GAS_COLD_STORAGE_ACCESS)?;
    }
    host.storage(slot).map_err(Halt::Abort)
}

/// Whether a slot a frame cannot pay a cold access for is cold, and halts it: told apart from a
/// warm one without the lookup, which would add an entry that no gas pays for and the halt
/// keeps. Out of line, as few frames come to an access this short of gas.
#[cold]
#[inline(never)]
fn cold_slot<H: Host>(host: &H, address: &Address, key: &B256) -> bool {
    !host.slot_is_warm(address, key)
}

/// `sstore`.
pub(crate) fn sstore<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    if frame.is_static {
        return Err(WRITE_IN_STATIC_CONTEXT);
    }
    let key = slot(frame.pop()?);
    let new_value = U256(frame.pop()?);
    // The stipend sentry below fails at this gas whatever the slot's warmth; checked before the
    // lookup, which would add an entry the halt keeps.
    if frame.gas_left() < F::GAS_WARM_ACCESS.max(F::GAS_CALL_STIPEND + 1) {
        return Err(OUT_OF_GAS);
    }
    let slot = host.slot(&frame.address, &key);

    let is_cold = !host.is_slot_warm(&slot);
    let mut gas_cost = if is_cold {
        F::GAS_COLD_STORAGE_ACCESS
    } else {
        F::GAS_WARM_ACCESS
    };
    if frame.gas_left() < gas_cost.max(F::GAS_CALL_STIPEND + 1) {
        return Err(OUT_OF_GAS);
    }
    if is_cold {
        host.warm_slot(&slot);
    }
    let original = host.storage_original(&slot).map_err(Halt::Abort)?;
    let current = host.storage(&slot).map_err(Halt::Abort)?;

    let mut meter = frame.meter();
    let moved_from_original = original == current && current != new_value;
    if moved_from_original {
        gas_cost += F::GAS_STORAGE_WRITE;
    }
    if current != new_value {
        if !original.is_zero() && !current.is_zero() && new_value.is_zero() {
            meter.refund_counter = meter.refund_counter.saturating_add(F::REFUND_STORAGE_CLEAR);
        }
        if !original.is_zero() && current.is_zero() {
            meter.refund_counter = meter.refund_counter.saturating_sub(F::REFUND_STORAGE_CLEAR);
        }
        if original == new_value {
            meter.refund_counter = meter
                .refund_counter
                .saturating_add(F::GAS_STORAGE_WRITE as i64);
        }
    }
    let state_gas = if moved_from_original && original.is_zero() {
        F::STATE_GAS_STORAGE_SET
    } else {
        0
    };
    // A slot set and then cleared within the transaction refills the state gas it was
    // charged, before this write's own charges.
    if current != new_value && original == new_value && original.is_zero() {
        meter.credit_state_gas_refund(F::STATE_GAS_STORAGE_SET);
    }
    // Execution gas before state gas, so an execution-gas shortfall leaves the reservoir as
    // it was.
    let charged = meter
        .charge_gas(gas_cost)
        .and_then(|()| meter.charge_state_gas(state_gas));
    frame.set_meter(meter);
    charged.map_err(|_| OUT_OF_GAS)?;
    host.set_storage(&slot, new_value);
    frame.pc += 1;
    Ok(())
}

/// BPO2's `sstore` (`bpo2/vm/instructions/storage.py`): after the pops and the stipend sentry
/// the original and current values are read, then the access and EIP-2200's write cost are
/// priced and the refunds adjusted, then the charge, and only then the static check.
pub(crate) fn sstore_reading_first<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let key = slot(frame.pop()?);
    let new_value = U256(frame.pop()?);
    if frame.gas_left() <= F::GAS_CALL_STIPEND {
        return Err(OUT_OF_GAS);
    }
    let slot = host.slot(&frame.address, &key);
    let original = host.storage_original(&slot).map_err(Halt::Abort)?;
    let current = host.storage(&slot).map_err(Halt::Abort)?;

    let mut gas_cost = 0;
    if !host.is_slot_warm(&slot) {
        host.warm_slot(&slot);
        gas_cost += F::GAS_COLD_STORAGE_ACCESS;
    }
    if original == current && current != new_value {
        gas_cost += if original.is_zero() {
            F::GAS_STORAGE_SET
        } else {
            F::GAS_COLD_STORAGE_WRITE.saturating_sub(F::GAS_COLD_STORAGE_ACCESS)
        };
    } else {
        gas_cost += F::GAS_WARM_ACCESS;
    }

    let mut meter = frame.meter();
    if current != new_value {
        if !original.is_zero() && !current.is_zero() && new_value.is_zero() {
            meter.refund_counter = meter.refund_counter.saturating_add(F::REFUND_STORAGE_CLEAR);
        }
        if !original.is_zero() && current.is_zero() {
            meter.refund_counter = meter.refund_counter.saturating_sub(F::REFUND_STORAGE_CLEAR);
        }
        if original == new_value {
            let restored = if original.is_zero() {
                F::GAS_STORAGE_SET.saturating_sub(F::GAS_WARM_ACCESS)
            } else {
                F::GAS_COLD_STORAGE_WRITE
                    .saturating_sub(F::GAS_COLD_STORAGE_ACCESS)
                    .saturating_sub(F::GAS_WARM_ACCESS)
            };
            meter.refund_counter = meter.refund_counter.saturating_add(restored as i64);
        }
    }
    let charged = meter.charge_gas(gas_cost);
    frame.set_meter(meter);
    charged.map_err(|_| OUT_OF_GAS)?;
    if frame.is_static {
        return Err(WRITE_IN_STATIC_CONTEXT);
    }
    host.set_storage(&slot, new_value);
    frame.pc += 1;
    Ok(())
}

/// `tload` (EIP-1153).
pub(crate) fn tload<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    let key = slot(frame.pop()?);
    frame.charge(F::GAS_TLOAD)?;
    let value = host.transient(&frame.address, &key);
    frame.push(value.0)?;
    frame.pc += 1;
    Ok(())
}

/// `tstore` (EIP-1153).
pub(crate) fn tstore<F: Fork, H: Host>(frame: &mut Frame<'_>, host: &mut H) -> Step {
    if frame.is_static {
        return Err(WRITE_IN_STATIC_CONTEXT);
    }
    let key = slot(frame.pop()?);
    let value = U256(frame.pop()?);
    frame.charge(F::GAS_TSTORE)?;
    host.set_transient(&frame.address, &key, value);
    frame.pc += 1;
    Ok(())
}
