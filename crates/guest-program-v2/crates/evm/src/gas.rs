//! Gas outside the interpreter loop (`vm/gas.py`, `transactions.py`): the EIP-8037 two-pool
//! meter of a frame (`GasMeter`), a transaction's intrinsic cost and calldata floor (EIP-2780,
//! EIP-7623, EIP-7976, EIP-7981), the split of its gas into an execution grant and a state
//! reservoir (EIP-8037), its settlement (EIP-7778) and the blob gas price.
//!
//! Under BPO2's rules the same meter runs with no reservoir: every state-gas constant is
//! zero there, so its state charges are no-ops and a transaction's whole grant is execution gas.
//!
//! Every quantity a transaction can reach fits in 64 bits: a gas limit is below 2^32
//! (`TX_MAX_TOTAL_GAS_LIMIT`) and a state-gas refund only returns what a charge took. The sums
//! still saturate, so no input can wrap them.

use primitives::uint::Wide;
use primitives::{Address, U256};

use crate::fork::Fork;
use crate::transaction::Transaction;

/// An execution or state charge the meter cannot pay: `OutOfGasError`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfGas;

/// `vm/gas.py:GasMeter`: a frame's execution gas and its state-gas reservoir.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GasMeter {
    pub gas_left: u64,
    pub state_gas_left: u64,
    /// The reservoir a rollback refills to.
    pub state_gas_baseline: u64,
    /// Refunds owed at the end of the transaction; a frame's own count may go negative.
    pub refund_counter: i64,
    /// Execution gas that paid state charges once the reservoir was empty.
    pub state_gas_spilled: u64,
    /// Spill that a commit made non-refillable.
    pub state_gas_committed_spill: u64,
}

impl GasMeter {
    /// A frame with `gas_left` execution gas and a reservoir of `state_gas`.
    pub fn new(gas_left: u64, state_gas: u64) -> Self {
        Self {
            gas_left,
            state_gas_left: state_gas,
            state_gas_baseline: state_gas,
            ..Self::default()
        }
    }

    /// `charge_gas_from_meter`.
    pub fn charge_gas(&mut self, amount: u64) -> Result<(), OutOfGas> {
        self.gas_left = self.gas_left.checked_sub(amount).ok_or(OutOfGas)?;
        Ok(())
    }

    /// `charge_state_gas_from_meter`: the reservoir first, then execution gas as spill.
    pub fn charge_state_gas(&mut self, amount: u64) -> Result<(), OutOfGas> {
        if self.state_gas_left >= amount {
            self.state_gas_left -= amount;
            return Ok(());
        }
        let remainder = amount - self.state_gas_left;
        if self.gas_left < remainder {
            return Err(OutOfGas);
        }
        self.state_gas_left = 0;
        self.gas_left -= remainder;
        self.state_gas_spilled = self.state_gas_spilled.saturating_add(remainder);
        Ok(())
    }

    /// `commit_state_gas`: the state charged so far stays charged through a later rollback.
    pub fn commit_state_gas(&mut self) {
        self.state_gas_committed_spill = self
            .state_gas_committed_spill
            .saturating_add(self.state_gas_spilled);
        self.state_gas_baseline = self.state_gas_left;
        self.state_gas_spilled = 0;
    }

    /// `restore_state_gas`, on a revert or a halt: the spill back to execution gas, the
    /// reservoir back to its baseline, the refunds dropped.
    pub fn restore_state_gas(&mut self) {
        self.gas_left = self.gas_left.saturating_add(self.state_gas_spilled);
        self.state_gas_spilled = 0;
        self.state_gas_left = self.state_gas_baseline;
        self.refund_counter = 0;
    }

    /// `restore_state_gas_to_entry`, when a failure before dispatch also undoes the commits.
    pub fn restore_state_gas_to_entry(&mut self, reservoir: u64) {
        self.gas_left = self
            .gas_left
            .saturating_add(self.state_gas_spilled)
            .saturating_add(self.state_gas_committed_spill);
        self.state_gas_spilled = 0;
        self.state_gas_committed_spill = 0;
        self.state_gas_left = reservoir;
        self.state_gas_baseline = reservoir;
    }

    /// `credit_state_gas_refund`: the pool charged last is credited first.
    pub fn credit_state_gas_refund(&mut self, amount: u64) {
        let from_gas_left = amount.min(self.state_gas_spilled);
        self.gas_left = self.gas_left.saturating_add(from_gas_left);
        self.state_gas_spilled -= from_gas_left;
        self.state_gas_left = self.state_gas_left.saturating_add(amount - from_gas_left);
    }

    /// `forfeit_remaining_gas`, after an exceptional halt.
    pub fn forfeit_remaining_gas(&mut self) {
        self.gas_left = 0;
    }

    /// `withhold_create_gas`: all but one 64th of the execution gas, taken for a CREATE's
    /// child.
    pub fn withhold_create_gas(&mut self) -> u64 {
        let child = max_message_call_gas(self.gas_left);
        self.gas_left -= child;
        child
    }

    /// `drain_state_gas_reservoir`: the whole reservoir, taken for a child (no 63/64 rule for
    /// state gas).
    pub fn drain_state_gas_reservoir(&mut self) -> u64 {
        core::mem::take(&mut self.state_gas_left)
    }

    /// `restore_child_gas`: a child that never ran gives both grants back untouched.
    pub fn restore_child_gas(&mut self, gas: u64, state_gas_reservoir: u64) {
        self.gas_left = self.gas_left.saturating_add(gas);
        self.state_gas_left = self.state_gas_left.saturating_add(state_gas_reservoir);
    }

    /// `incorporate_child`'s gas: what the child gives back, whatever its fate (a failed child
    /// has settled already), and on success `repay_state_gas_spill`.
    pub fn incorporate_child(&mut self, child: &GasMeter, succeeded: bool) {
        self.gas_left = self.gas_left.saturating_add(child.gas_left);
        self.state_gas_left = self.state_gas_left.saturating_add(child.state_gas_left);
        self.state_gas_spilled = self
            .state_gas_spilled
            .saturating_add(child.state_gas_spilled);
        self.refund_counter = self.refund_counter.saturating_add(child.refund_counter);
        if succeeded {
            let repayment = self.state_gas_left.min(self.state_gas_spilled);
            self.gas_left = self.gas_left.saturating_add(repayment);
            self.state_gas_left -= repayment;
            self.state_gas_spilled -= repayment;
        }
    }

    /// `tx_state_gas_used`: negative when refunds credited more than the charges took.
    pub fn tx_state_gas_used(&self, reservoir: u64) -> i64 {
        let used = i128::from(reservoir) - i128::from(self.state_gas_left)
            + i128::from(self.state_gas_spilled)
            + i128::from(self.state_gas_committed_spill);
        i64::try_from(used).unwrap_or(if used < 0 { i64::MIN } else { i64::MAX })
    }
}

/// `max_message_call_gas`: the most a call may forward, all but one 64th (EIP-150).
pub fn max_message_call_gas(gas: u64) -> u64 {
    gas - gas / 64
}

/// `calculate_message_call_gas`: the CALL family's cost (`extra` and the forwarded gas) and the
/// child's gas (the forwarded gas plus the stipend when `value` moves). `requested` is the
/// popped gas operand; `memory_cost` and `extra` are what the formula leaves out of the gas it
/// forwards from. A shortfall charges the requested gas as is, which the caller cannot pay.
pub fn message_call_gas<F: Fork>(
    value: &U256,
    requested: &U256,
    gas_left: u64,
    memory_cost: u64,
    extra: u64,
) -> (u64, u64) {
    let stipend = if value.is_zero() {
        0
    } else {
        F::GAS_CALL_STIPEND
    };
    let requested = requested.to_u64().unwrap_or(u64::MAX);
    let Some(available) = gas_left.checked_sub(memory_cost.saturating_add(extra)) else {
        return (
            requested.saturating_add(extra),
            requested.saturating_add(stipend),
        );
    };
    let gas = requested.min(max_message_call_gas(available));
    (gas + extra, gas + stipend)
}

/// `transactions.py:IntrinsicGasCost`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntrinsicGas {
    pub execution: u64,
    pub calldata_floor: u64,
}

/// `calculate_intrinsic_cost`: Amsterdam's (`(tx, sender)`, EIP-2780, 7623, 7702, 7976, 7981,
/// 3860) or, without [`Fork::TOP_FRAME_CHARGES`], BPO2's (`(tx)`, EIP-7623, 7702, 3860).
pub fn intrinsic_cost<F: Fork>(tx: &Transaction<'_>, sender: &Address) -> IntrinsicGas {
    if F::TOP_FRAME_CHARGES {
        top_frame_intrinsic_cost::<F>(tx, sender)
    } else {
        flat_intrinsic_cost::<F>(tx)
    }
}

/// The calldata's zero bytes, which `calculate_intrinsic_cost` prices apart. Calldata too short
/// to hold a word past its unaligned head, an empty transfer's above all, is counted in place;
/// longer calldata goes out of line, so the word loop's registers do not weigh on the
/// transaction's own code.
fn zero_bytes(data: &[u8]) -> u64 {
    if data.len() < 16 {
        return data.iter().filter(|byte| **byte == 0).count() as u64;
    }
    zero_bytes_by_word(data)
}

/// [`zero_bytes`] of calldata of any length. The bytes before the first 8-aligned address and
/// after the last whole word go one at a time; the words in between are read whole. In
/// `((word & LOW) + LOW) | word`, bit 7 of each byte is set exactly when the byte is nonzero, by
/// its own high bit or by the carry out of its low seven bits, and no carry crosses into the
/// next byte. With the low bits set as well, a word's popcount is 56 plus its nonzero bytes, so
/// 64 minus it is its zero bytes.
#[inline(never)]
fn zero_bytes_by_word(data: &[u8]) -> u64 {
    const LOW: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    let (head, rest) = data.split_at(data.as_ptr().align_offset(8).min(data.len()));
    let (words, tail) = rest.as_chunks::<8>();
    let set: u64 = words
        .iter()
        .map(|word| {
            let word = u64::from_ne_bytes(*word);
            u64::from((((word & LOW) + LOW) | word | LOW).count_ones())
        })
        .sum();
    let outside = head.iter().chain(tail).filter(|byte| **byte == 0).count() as u64;
    outside + 64 * words.len() as u64 - set
}

/// BPO2's `calculate_intrinsic_cost(tx)`: `TX_BASE`, the calldata's tokens, a creation and its
/// initcode, the access list and 25,000 per authorization; the floor is `TX_BASE` and the
/// tokens at the floor price (EIP-7623).
fn flat_intrinsic_cost<F: Fork>(tx: &Transaction<'_>) -> IntrinsicGas {
    let len = tx.data.len() as u64;
    let zeros = zero_bytes(tx.data);
    let tokens = zeros.saturating_add((len - zeros).saturating_mul(4));
    let create_cost = match tx.to {
        None => F::GAS_CREATE_ACCESS
            .saturating_add(F::GAS_CODE_INIT_PER_WORD.saturating_mul(len.div_ceil(32))),
        Some(_) => 0,
    };
    let mut access_list_cost = 0u64;
    for access in tx.access_list() {
        let keys = access.keys.len() as u64;
        access_list_cost = access_list_cost
            .saturating_add(F::TX_ACCESS_LIST_ADDRESS)
            .saturating_add(keys.saturating_mul(F::TX_ACCESS_LIST_STORAGE_KEY));
    }
    let auth_cost = F::EXECUTION_PER_AUTH_BASE_COST.saturating_mul(tx.authorizations.len() as u64);
    IntrinsicGas {
        execution: F::TX_BASE
            .saturating_add(tokens.saturating_mul(F::TX_DATA_TOKEN_STANDARD))
            .saturating_add(create_cost)
            .saturating_add(access_list_cost)
            .saturating_add(auth_cost),
        calldata_floor: F::TX_BASE.saturating_add(tokens.saturating_mul(F::TX_DATA_TOKEN_FLOOR)),
    }
}

/// Amsterdam's `calculate_intrinsic_cost(tx, sender)`.
fn top_frame_intrinsic_cost<F: Fork>(tx: &Transaction<'_>, sender: &Address) -> IntrinsicGas {
    let len = tx.data.len() as u64;
    let zeros = zero_bytes(tx.data);
    let tokens = zeros.saturating_add((len - zeros).saturating_mul(4));
    let data_cost = tokens.saturating_mul(F::TX_DATA_TOKEN_STANDARD);

    let (recipient_execution_gas, init_code_gas) = match tx.to {
        None => (
            F::GAS_CREATE_ACCESS,
            F::GAS_CODE_INIT_PER_WORD.saturating_mul(len.div_ceil(32)),
        ),
        Some(to) if to == *sender => (0, 0),
        Some(_) if tx.value.is_zero() => (F::GAS_COLD_ACCOUNT_ACCESS, 0),
        Some(_) => (F::GAS_COLD_ACCOUNT_ACCESS + F::TX_VALUE_COST, 0),
    };

    let (mut access_list_cost, mut access_list_tokens) = (0u64, 0u64);
    for access in tx.access_list() {
        let keys = access.keys.len() as u64;
        access_list_cost = access_list_cost
            .saturating_add(F::TX_ACCESS_LIST_ADDRESS)
            .saturating_add(keys.saturating_mul(F::TX_ACCESS_LIST_STORAGE_KEY));
        access_list_tokens = access_list_tokens
            .saturating_add(F::ACCESS_LIST_ADDRESS_FLOOR_TOKENS)
            .saturating_add(keys.saturating_mul(F::ACCESS_LIST_STORAGE_KEY_FLOOR_TOKENS));
    }
    let access_list_data_cost = access_list_tokens.saturating_mul(F::TX_DATA_TOKEN_FLOOR);
    let auth_cost = F::EXECUTION_PER_AUTH_BASE_COST.saturating_mul(tx.authorizations.len() as u64);

    let base_execution_gas = F::TX_BASE + recipient_execution_gas;
    let floor_tokens = len.saturating_mul(F::TX_DATA_TOKEN_STANDARD);
    IntrinsicGas {
        execution: base_execution_gas
            .saturating_add(init_code_gas)
            .saturating_add(data_cost)
            .saturating_add(access_list_cost)
            .saturating_add(access_list_data_cost)
            .saturating_add(auth_cost),
        calldata_floor: base_execution_gas
            .saturating_add(floor_tokens.saturating_mul(F::TX_DATA_TOKEN_FLOOR))
            .saturating_add(access_list_data_cost),
    }
}

/// `allocate_evm_gas`: the execution grant, capped so intrinsic and execution gas together stay
/// within `TX_MAX_GAS_LIMIT`, and the state reservoir that holds the rest. `validate_transaction`
/// has checked `intrinsic.execution <= min(gas, TX_MAX_GAS_LIMIT)`.
pub fn allocate_evm_gas<F: Fork>(gas: u64, intrinsic: &IntrinsicGas) -> (u64, u64) {
    let evm_gas = gas.saturating_sub(intrinsic.execution);
    let budget = F::TX_MAX_GAS_LIMIT.saturating_sub(intrinsic.execution);
    let execution = budget.min(evm_gas);
    (execution, evm_gas - execution)
}

/// `TransactionGasSettlement`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settlement {
    /// Charged to the sender, after the refund and the floor.
    pub gas_used: u64,
    /// Returned to the sender.
    pub gas_left: u64,
    /// The block's execution-gas count: before refunds (EIP-7778), with the floor.
    pub execution_gas_used: u64,
    pub state_gas_used: u64,
}

/// `settle_transaction_gas`; without [`Fork::BLOCK_GAS_BEFORE_REFUNDS`], BPO2's settlement in
/// `process_transaction`, where the block counts what the sender pays. `None` where the spec's
/// `Uint` arithmetic would go below zero, which a meter that only moved gas between its pools
/// never reaches.
pub fn settle_transaction_gas<F: Fork>(
    gas: u64,
    calldata_floor: u64,
    meter: &GasMeter,
    state_gas_used: i64,
) -> Option<Settlement> {
    let before_refund = gas
        .checked_sub(meter.gas_left)?
        .checked_sub(meter.state_gas_left)?;
    let refund_counter = u64::try_from(meter.refund_counter).ok()?;
    let refund = (before_refund / 5).min(refund_counter);
    let gas_used = (before_refund - refund).max(calldata_floor);
    let state_gas_used = u64::try_from(state_gas_used.max(0)).ok()?;
    let execution_gas_used = if F::BLOCK_GAS_BEFORE_REFUNDS {
        before_refund
            .checked_sub(state_gas_used)?
            .max(calldata_floor)
    } else {
        gas_used
    };
    Some(Settlement {
        gas_used,
        gas_left: gas.checked_sub(gas_used)?,
        execution_gas_used,
        state_gas_used,
    })
}

const BLOB_MIN_GASPRICE: u64 = 1;

/// `calculate_blob_gas_price(excess_blob_gas)`, that is `taylor_exponential(1, excess,
/// BLOB_BASE_FEE_UPDATE_FRACTION)`, when it is at most `bound`; `None` when it is more. The
/// spec's integers are unbounded, so a parent with a huge excess makes it compute a number of
/// billions of bits; stopping once the sum passes the bound keeps every intermediate within
/// 512 bits and the loop to a few hundred rounds.
pub fn blob_gas_price_up_to<F: Fork>(excess_blob_gas: u64, bound: U256) -> Option<U256> {
    let denominator = F::BLOB_BASE_FEE_UPDATE_FRACTION;
    // The sum before the final division by the denominator, once it is past this, gives a
    // price past the bound.
    let limit = Wide::from_u256(bound)
        .checked_add(Wide::from_u64(1))?
        .checked_mul_u64(denominator)?;
    let mut output = Wide::ZERO;
    let mut accumulated = Wide::from_u64(BLOB_MIN_GASPRICE * denominator);
    let mut i = 1u64;
    while accumulated != Wide::ZERO {
        output = output.checked_add(accumulated)?;
        if output >= limit {
            return None;
        }
        // accumulated <= output < limit < 2^281, so the product stays below 2^345.
        accumulated = accumulated
            .checked_mul_u64(excess_blob_gas)?
            .checked_div_u64(denominator.checked_mul(i)?)?;
        i = i.checked_add(1)?;
    }
    output.checked_div_u64(denominator)?.to_u256()
}

/// `calculate_blob_gas_price(excess_blob_gas)`, or `None` when it does not fit in 256 bits.
pub fn blob_base_fee<F: Fork>(excess_blob_gas: u64) -> Option<U256> {
    blob_gas_price_up_to::<F>(excess_blob_gas, U256::MAX)
}

/// `check_max_fee_per_blob_gas` on the block's blob gas price, [`blob_base_fee`] of its excess
/// blob gas, computed once per block: the price when `cap` covers it, `None` when it does not.
/// That is [`blob_gas_price_up_to`] of the same excess and `cap`, without its series for every
/// blob transaction: a price past 2^256 (`None`) is past any 256-bit cap.
pub fn blob_gas_price_within(blob_base_fee: Option<U256>, cap: U256) -> Option<U256> {
    blob_base_fee.filter(|price| *price <= cap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fork::{Amsterdam, Bpo2};
    use crate::transaction::decode_transaction;
    use primitives::hex;

    #[test]
    fn state_charges_spill_into_execution_gas_and_refunds_return_it_first() {
        let mut meter = GasMeter::new(1_000, 300);
        meter.charge_state_gas(200).unwrap();
        assert_eq!((meter.state_gas_left, meter.gas_left), (100, 1_000));
        // 100 from the reservoir, 150 spilled from execution gas.
        meter.charge_state_gas(250).unwrap();
        assert_eq!(
            (
                meter.state_gas_left,
                meter.gas_left,
                meter.state_gas_spilled
            ),
            (0, 850, 150)
        );
        // Neither pool can pay 851: nothing moves.
        assert_eq!(meter.charge_state_gas(851), Err(OutOfGas));
        assert_eq!((meter.gas_left, meter.state_gas_spilled), (850, 150));
        // A refund of 200 returns the 150 spilled to execution gas, the rest to the reservoir.
        meter.credit_state_gas_refund(200);
        assert_eq!(
            (
                meter.gas_left,
                meter.state_gas_spilled,
                meter.state_gas_left
            ),
            (1_000, 0, 50)
        );
        assert_eq!(meter.tx_state_gas_used(300), 250);
    }

    #[test]
    fn rollbacks_refill_to_the_baseline_and_a_commit_moves_it() {
        let mut meter = GasMeter::new(1_000, 100);
        meter.charge_state_gas(150).unwrap();
        meter.refund_counter = 7;
        meter.restore_state_gas();
        assert_eq!(meter, GasMeter::new(1_000, 100));

        meter.charge_state_gas(150).unwrap();
        meter.commit_state_gas();
        assert_eq!(
            (meter.state_gas_baseline, meter.state_gas_committed_spill),
            (0, 50)
        );
        meter.charge_state_gas(30).unwrap();
        meter.restore_state_gas();
        // The committed charge stays: 950 left, the reservoir at its new baseline.
        assert_eq!((meter.gas_left, meter.state_gas_left), (950, 0));
        assert_eq!(meter.tx_state_gas_used(100), 150);
        meter.restore_state_gas_to_entry(100);
        assert_eq!(meter, GasMeter::new(1_000, 100));
        meter.forfeit_remaining_gas();
        assert_eq!(meter.gas_left, 0);
        assert_eq!(meter.charge_gas(1), Err(OutOfGas));
    }

    #[test]
    fn settlement_caps_the_refund_and_keeps_pre_refund_block_gas() {
        // 100,000 gas, 40,000 left, nothing in the reservoir: 60,000 used before the refund.
        let mut meter = GasMeter::new(40_000, 0);
        meter.refund_counter = 50_000;
        let settled = settle_transaction_gas::<Amsterdam>(100_000, 21_000, &meter, 0).unwrap();
        assert_eq!(
            settled,
            Settlement {
                gas_used: 48_000,
                gas_left: 52_000,
                execution_gas_used: 60_000,
                state_gas_used: 0,
            }
        );
        // The floor binds both the sender's charge and the block's count; state gas used
        // leaves the execution count.
        let settled = settle_transaction_gas::<Amsterdam>(100_000, 70_000, &meter, 20_000).unwrap();
        assert_eq!(
            (
                settled.gas_used,
                settled.execution_gas_used,
                settled.state_gas_used
            ),
            (70_000, 70_000, 20_000)
        );
        // Negative state gas used counts as none.
        let settled = settle_transaction_gas::<Amsterdam>(100_000, 0, &meter, -5).unwrap();
        assert_eq!(
            (settled.state_gas_used, settled.execution_gas_used),
            (0, 60_000)
        );
        meter.refund_counter = -1;
        assert_eq!(
            settle_transaction_gas::<Amsterdam>(100_000, 0, &meter, 0),
            None
        );
    }

    #[test]
    fn the_split_caps_execution_gas_and_reserves_the_rest() {
        let intrinsic = IntrinsicGas {
            execution: 21_000,
            calldata_floor: 21_000,
        };
        assert_eq!(
            allocate_evm_gas::<Amsterdam>(100_000, &intrinsic),
            (79_000, 0)
        );
        assert_eq!(
            allocate_evm_gas::<Amsterdam>(30_000_000, &intrinsic),
            (16_777_216 - 21_000, 30_000_000 - 16_777_216)
        );
    }

    /// The spec's `calculate_intrinsic_cost` on the transactions below, as the spec computes it.
    #[test]
    fn intrinsic_costs_follow_the_spec() {
        // A type-1 call with value 1 to another account, empty data and access list: 12,000 +
        // 3,000 + 6,000.
        let access_list = hex::decode(
            "01f86101800a82520894f36afef4dcb45e52f80cb039335952f77cec89600180c001a0eb0e841c47\
             f5ea439262342842b25c0e8163ef8e547693ece5eac3236e8a43b0a002dfafe5c1fbbd7c939e8f0abb\
             0b1b5aa374a6abbed4574bde94cbe1c651aeab",
        )
        .unwrap();
        let tx = decode_transaction(&access_list).unwrap();
        let sender = Address([0xf6; 20]);
        assert_eq!(
            intrinsic_cost::<Amsterdam>(&tx, &sender),
            IntrinsicGas {
                execution: 21_000,
                calldata_floor: 21_000,
            }
        );
        // The same transaction to its own sender pays neither recipient part.
        let to = tx.to.unwrap();
        assert_eq!(
            intrinsic_cost::<Amsterdam>(&tx, &to),
            IntrinsicGas {
                execution: 12_000,
                calldata_floor: 12_000,
            }
        );
        // A set-code call with value 1 and one authorization: 21,000 + 7,816.
        let set_code = hex::decode(
            "04f8c101808007830105be94ffc67f2969f9d462fd69c1d08c291c85e3cc6f510180c0f85cf85a8094\
             37f536464af59c8d7358cae965f92cbeadd58dcb8080a098fdfb9ec8c8c8623b69ddab7200807c162d\
             96f3aea8bbc90efde835d3124b45a016c9583c90239b89125630a90c376019ee41b115a9f1a06f1da9\
             f9cbb07a5d9080a08a010c9f3cddefbef1b7831e76506d634524dd5e494d4a777a9514d4e46d62fba0\
             38ed6b801db29c32e8a07874bf2b70889a0a3c92912bdf020eb65606ceab7591",
        )
        .unwrap();
        let tx = decode_transaction(&set_code).unwrap();
        assert_eq!(
            intrinsic_cost::<Amsterdam>(&tx, &sender),
            IntrinsicGas {
                execution: 28_816,
                calldata_floor: 21_000,
            }
        );
    }

    /// `calculate_intrinsic_cost`'s count, one byte at a time.
    fn zero_bytes_one_by_one(data: &[u8]) -> u64 {
        data.iter().filter(|byte| **byte == 0).count() as u64
    }

    /// Nonzero bytes with the high bit alone, the low bits alone, both, and the lowest bit.
    const NONZERO: [u8; 4] = [0x80, 0x7f, 0xff, 0x01];

    /// Every pattern of zero and nonzero bytes over 16 positions, from each of the 8 offsets of
    /// an aligned address, so that each pattern lands on the head, a whole word and the tail.
    #[test]
    fn zero_bytes_counts_every_pattern_at_every_alignment() {
        let mut buffer = [0u8; 48];
        let aligned = buffer.as_ptr().align_offset(8);
        for shift in 0..8 {
            let start = aligned + shift;
            for mask in 0..1u32 << 16 {
                for (position, byte) in buffer[start..start + 16].iter_mut().enumerate() {
                    *byte = if mask >> position & 1 == 0 {
                        0
                    } else {
                        NONZERO[(position + mask as usize) % 4]
                    };
                }
                let data = &buffer[start..start + 16];
                let expected = zero_bytes_one_by_one(data);
                let counts = (zero_bytes(data), zero_bytes_by_word(data));
                assert_eq!(counts, (expected, expected), "{shift} {mask:#x}");
            }
        }
    }

    /// Every length from empty to five words, from each offset of an aligned address, on bytes
    /// that are zero about a third of the time, through [`zero_bytes`] and straight through the
    /// word loop.
    #[test]
    fn zero_bytes_counts_every_length_at_every_alignment() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let buffer: Vec<u8> = (0..64)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                match state >> 61 {
                    0..=2 => 0,
                    bits => NONZERO[bits as usize % 4],
                }
            })
            .collect();
        let aligned = buffer.as_ptr().align_offset(8);
        assert_eq!((zero_bytes(&[]), zero_bytes_by_word(&[])), (0, 0));
        for shift in 0..8 {
            for len in 0..=40 {
                let data = &buffer[aligned + shift..aligned + shift + len];
                let expected = zero_bytes_one_by_one(data);
                let counts = (zero_bytes(data), zero_bytes_by_word(data));
                assert_eq!(counts, (expected, expected), "{shift} {len}");
            }
        }
        let zeros = [0u8; 40];
        let ones = [0xffu8; 40];
        for len in 0..=40 {
            let all = len as u64;
            let counts = (zero_bytes(&zeros[..len]), zero_bytes_by_word(&zeros[..len]));
            assert_eq!(counts, (all, all));
            let counts = (zero_bytes(&ones[..len]), zero_bytes_by_word(&ones[..len]));
            assert_eq!(counts, (0, 0));
        }
    }

    /// BPO2's `calculate_intrinsic_cost(tx)` on the same transactions and on a creation with
    /// calldata and an access list, as the spec computes it.
    #[test]
    fn bpo2_intrinsic_costs_follow_the_spec() {
        let sender = Address([0xf6; 20]);
        for (raw, execution, calldata_floor) in [
            // A type-1 call with value: TX_BASE alone, whatever the value or the recipient.
            (
                "01f86101800a82520894f36afef4dcb45e52f80cb039335952f77cec89600180c001a0eb0e841c47\
                 f5ea439262342842b25c0e8163ef8e547693ece5eac3236e8a43b0a002dfafe5c1fbbd7c939e8f0abb\
                 0b1b5aa374a6abbed4574bde94cbe1c651aeab",
                21_000,
                21_000,
            ),
            // A set-code call with one authorization: 25,000 for it.
            (
                "04f8c101808007830105be94ffc67f2969f9d462fd69c1d08c291c85e3cc6f510180c0f85cf85a8094\
                 37f536464af59c8d7358cae965f92cbeadd58dcb8080a098fdfb9ec8c8c8623b69ddab7200807c162d\
                 96f3aea8bbc90efde835d3124b45a016c9583c90239b89125630a90c376019ee41b115a9f1a06f1da9\
                 f9cbb07a5d9080a08a010c9f3cddefbef1b7831e76506d634524dd5e494d4a777a9514d4e46d62fba0\
                 38ed6b801db29c32e8a07874bf2b70889a0a3c92912bdf020eb65606ceab7591",
                46_000,
                21_000,
            ),
            // A creation of 2 zero and 43 nonzero bytes (174 tokens) with one address and two
            // keys: 21,000 + 696 + 32,000 + 4 + 6,200, and a floor of 21,000 + 1,740.
            (
                "02f8980180010a830186a08080ad0000010203ffffffffffffffffffffffffffffffffffffffffff\
                 fffffffffffffffffffffffffffffffffffffff85bf8599411111111111111111111111111111111\
                 11111111f842a00000000000000000000000000000000000000000000000000000000000000000a0\
                 0101010101010101010101010101010101010101010101010101010101010101800101",
                59_900,
                22_740,
            ),
        ] {
            let raw = hex::decode(raw).unwrap();
            let tx = decode_transaction(&raw).unwrap();
            assert_eq!(
                intrinsic_cost::<Bpo2>(&tx, &sender),
                IntrinsicGas {
                    execution,
                    calldata_floor,
                }
            );
        }
    }

    #[test]
    fn bpo2_settlement_counts_the_block_after_refunds() {
        // BPO2's `process_transaction`: the block adds what the sender pays, after the refund
        // and the floor, not Amsterdam's pre-refund count.
        let mut meter = GasMeter::new(40_000, 0);
        meter.refund_counter = 50_000;
        let settled = settle_transaction_gas::<Bpo2>(100_000, 21_000, &meter, 0).unwrap();
        assert_eq!(
            settled,
            Settlement {
                gas_used: 48_000,
                gas_left: 52_000,
                execution_gas_used: 48_000,
                state_gas_used: 0,
            }
        );
        let settled = settle_transaction_gas::<Bpo2>(100_000, 70_000, &meter, 0).unwrap();
        assert_eq!(
            (settled.gas_used, settled.execution_gas_used),
            (70_000, 70_000)
        );
    }

    #[test]
    fn blob_gas_price_stops_at_the_bound() {
        assert_eq!(
            blob_gas_price_up_to::<Amsterdam>(0, U256::MAX),
            Some(U256::ONE)
        );
        assert_eq!(
            blob_gas_price_up_to::<Amsterdam>(100_000_000, U256::MAX),
            Some(U256::from_u64(0x1459))
        );
        assert_eq!(blob_gas_price_up_to::<Amsterdam>(u64::MAX, U256::MAX), None);
    }

    /// Admission's check on the block's price is the series up to the transaction's cap, in both
    /// forks: on excesses from 0 to past the one where the price leaves 256 bits, each with caps
    /// at, just below and just above its price.
    #[test]
    fn the_block_price_within_a_cap_is_the_series_up_to_it() {
        fn check<F: Fork>() {
            // The largest excess whose price fits in 256 bits: the price grows with the excess.
            let (mut fits, mut past) = (0u64, u64::MAX);
            while past - fits > 1 {
                let middle = fits + (past - fits) / 2;
                if blob_base_fee::<F>(middle).is_some() {
                    fits = middle;
                } else {
                    past = middle;
                }
            }
            let mut excesses = vec![0, 1, 1_000_000, 100_000_000, 400_000_000, fits, past];
            excesses.extend((0..20).map(|i| i * (fits / 20)));
            excesses.extend([past.saturating_add(1), u64::MAX - 1, u64::MAX]);
            for excess in excesses {
                let price = blob_base_fee::<F>(excess);
                let mut caps = vec![U256::ZERO, U256::ONE, U256::MAX];
                if let Some(price) = price {
                    caps.extend(price.checked_sub(U256::ONE));
                    caps.push(price);
                    caps.extend(price.checked_add(U256::ONE));
                }
                for cap in caps {
                    assert_eq!(
                        blob_gas_price_within(price, cap),
                        blob_gas_price_up_to::<F>(excess, cap),
                        "excess {excess}, cap {cap:?}"
                    );
                }
            }
            assert!(blob_base_fee::<F>(fits).is_some() && blob_base_fee::<F>(past).is_none());
        }
        check::<Amsterdam>();
        check::<Bpo2>();
    }

    #[test]
    fn a_child_takes_all_but_a_64th_and_the_whole_reservoir() {
        let mut meter = GasMeter::new(6_400, 500);
        assert_eq!(meter.withhold_create_gas(), 6_300);
        assert_eq!(meter.drain_state_gas_reservoir(), 500);
        assert_eq!((meter.gas_left, meter.state_gas_left), (100, 0));
        meter.restore_child_gas(6_300, 500);
        assert_eq!((meter.gas_left, meter.state_gas_left), (6_400, 500));

        // `calculate_message_call_gas`: CALL passes no memory or extra cost; the stipend comes
        // with value only.
        let value = U256::ONE;
        let all = U256::MAX;
        assert_eq!(
            message_call_gas::<Amsterdam>(&value, &all, 6_400, 0, 0),
            (6_300, 6_300 + 2_300)
        );
        assert_eq!(
            message_call_gas::<Amsterdam>(&U256::ZERO, &U256::from_u64(10), 6_400, 0, 0),
            (10, 10)
        );
        // CALLCODE, DELEGATECALL and STATICCALL forward from what memory and extra leave.
        assert_eq!(
            message_call_gas::<Amsterdam>(&U256::ZERO, &all, 6_400 + 164, 64, 100),
            (6_300 + 100, 6_300)
        );
        // Short of memory and extra: the requested gas is charged as is.
        assert_eq!(
            message_call_gas::<Amsterdam>(&value, &U256::from_u64(5), 100, 64, 100),
            (105, 2_305)
        );
        assert_eq!(
            message_call_gas::<Amsterdam>(&value, &all, 100, 64, 100).0,
            u64::MAX
        );
    }

    #[test]
    fn a_child_gives_its_gas_back_and_a_successful_one_repays_the_spill() {
        // The parent spilled 300 into execution gas; the child refunded 500 into its reservoir.
        let mut parent = GasMeter::new(1_000, 0);
        parent.state_gas_spilled = 300;
        parent.refund_counter = 5;
        let child = GasMeter {
            gas_left: 50,
            state_gas_left: 500,
            state_gas_baseline: 0,
            refund_counter: -2,
            state_gas_spilled: 0,
            state_gas_committed_spill: 0,
        };
        let mut failed = parent;
        failed.incorporate_child(&child, false);
        assert_eq!(
            (
                failed.gas_left,
                failed.state_gas_left,
                failed.state_gas_spilled,
                failed.refund_counter
            ),
            (1_050, 500, 300, 3)
        );
        parent.incorporate_child(&child, true);
        assert_eq!(
            (
                parent.gas_left,
                parent.state_gas_left,
                parent.state_gas_spilled
            ),
            (1_350, 200, 0)
        );
    }
}
