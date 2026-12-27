//! EIP-7702 delegations (`vm/eoa_delegation.py`): the delegation indicator, the authorizations a
//! set-code transaction applies before its frame (charged at the top frame in Amsterdam, refunded
//! in part in BPO2), and the resolution of a call target's code.

use crypto::Crypto;
use primitives::{Address, HashTable, U256};

use crate::fork::Fork;
use crate::gas::GasMeter;
use crate::state::{Account, EMPTY_ACCOUNT, Fatal, State, StateSource};
use crate::transaction::{Authorization, Transaction, recover_authority};

/// `EOA_DELEGATION_MARKER`.
pub const DELEGATION_MARKER: [u8; 3] = [0xef, 0x01, 0x00];
/// `EOA_DELEGATED_CODE_LENGTH`.
pub const DELEGATED_CODE_LENGTH: usize = 23;

/// `get_delegated_code_address`: the address a delegation indicator points at, `None` for any
/// other code (`is_valid_delegation` is whether this is `Some`).
pub fn delegated_address(code: &[u8]) -> Option<Address> {
    let (marker, address) = code.split_first_chunk::<3>()?;
    if *marker != DELEGATION_MARKER || code.len() != DELEGATED_CODE_LENGTH {
        return None;
    }
    Address::from_slice(address)
}

/// How applying the authorizations ended, short of a fatal error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    Done,
    /// An execution or state charge ran out: the caller rolls back and halts the top frame.
    OutOfGas,
}

/// `set_delegation`: validates and applies each authorization in order, charging the
/// state-dependent costs to the top frame's `meter` (a new authority account, the first write
/// to an authority whose write the transaction did not already pay, a net-new delegation
/// indicator). Each recovered authority is warmed as the spec's returned set warms it.
/// `paid_writes` holds `accounts_with_paid_writes` and gains each authority charged here.
#[allow(clippy::too_many_arguments)]
pub fn set_delegation<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    meter: &mut GasMeter,
    tx: &Transaction<'_>,
    chain_id: &U256,
    paid_writes: &mut HashTable<Address, ()>,
    crypto: &C,
) -> Result<Applied, Fatal> {
    let mut delegation_set_for: HashTable<Address, ()> =
        HashTable::with_capacity(tx.authorizations.len());
    for authorization in tx.authorization_list() {
        let Some((authority, account)) =
            validate_authorization::<F, S, C>(state, &authorization, chain_id, crypto)?
        else {
            continue;
        };

        if account.is_none() && meter.charge_state_gas(F::STATE_GAS_NEW_ACCOUNT).is_err() {
            return Ok(Applied::OutOfGas);
        }
        if !paid_writes.contains_key(&authority) {
            if meter.charge_gas(F::GAS_ACCOUNT_WRITE).is_err() {
                return Ok(Applied::OutOfGas);
            }
            paid_writes.insert(authority, ());
        }
        let before = state
            .pre_transaction_account(&authority, crypto)?
            .unwrap_or(EMPTY_ACCOUNT);
        let delegated_before_tx = delegated_address(state.code(&before.code_hash)?).is_some();

        if authorization.address != Address::ZERO {
            if !delegated_before_tx
                && !delegation_set_for.contains_key(&authority)
                && meter.charge_state_gas(F::STATE_GAS_AUTH_BASE).is_err()
            {
                return Ok(Applied::OutOfGas);
            }
            delegation_set_for.insert(authority, ());
        }
        apply(state, &authority, &authorization.address, crypto)?;
    }
    Ok(Applied::Done)
}

/// BPO2's `set_delegation`: validates and applies each authorization in order, as
/// [`set_delegation`] does, but charges nothing; returns the refund of
/// [`Fork::REFUND_AUTH_EXISTING_ACCOUNT`] for each applied one whose authority exists.
pub fn set_delegation_refunding<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    tx: &Transaction<'_>,
    chain_id: &U256,
    crypto: &C,
) -> Result<i64, Fatal> {
    let mut refund = 0i64;
    for authorization in tx.authorization_list() {
        let Some((authority, account)) =
            validate_authorization::<F, S, C>(state, &authorization, chain_id, crypto)?
        else {
            continue;
        };

        if account.is_some() {
            refund = refund.saturating_add(F::REFUND_AUTH_EXISTING_ACCOUNT);
        }
        apply(state, &authority, &authorization.address, crypto)?;
    }
    Ok(refund)
}

/// `validate_authorization`: the authority of a tuple that passes every check, warmed, and its
/// account (`None` when absent); `None` for a tuple the transaction skips.
fn validate_authorization<'a, F: Fork, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    authorization: &Authorization<'_>,
    chain_id: &U256,
    crypto: &C,
) -> Result<Option<(Address, Option<Account>)>, Fatal> {
    if authorization.chain_id != *chain_id && !authorization.chain_id.is_zero() {
        return Ok(None);
    }
    if authorization.nonce == u64::MAX {
        return Ok(None);
    }
    let Some(authority) = recover_authority(authorization, crypto) else {
        return Ok(None);
    };
    if !F::is_precompile(&authority) {
        state.warm_account(&authority);
    }
    let account = state.account(&authority, crypto)?;
    let current = account.unwrap_or(EMPTY_ACCOUNT);
    let code = state.code(&current.code_hash)?;
    if !code.is_empty() && delegated_address(code).is_none() {
        return Ok(None);
    }
    if current.nonce != U256::from_u64(authorization.nonce) {
        return Ok(None);
    }
    Ok(Some((authority, account)))
}

/// The authorization's code set on `authority` (the indicator of `address`, or none for the
/// zero address) and its nonce bumped.
fn apply<'a, S: StateSource<'a>, C: Crypto>(
    state: &mut State<'a, S>,
    authority: &Address,
    address: &Address,
    crypto: &C,
) -> Result<(), Fatal> {
    let mut indicator = [0u8; DELEGATED_CODE_LENGTH];
    let code: &[u8] = if *address == Address::ZERO {
        &[]
    } else {
        let (marker, target) = indicator.split_at_mut(DELEGATION_MARKER.len());
        marker.copy_from_slice(&DELEGATION_MARKER);
        target.copy_from_slice(&address.0);
        &indicator
    };
    state.set_code(authority, code, crypto)?;
    state.increment_nonce(authority, crypto)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_23_byte_marked_code_delegates() {
        let mut code = DELEGATION_MARKER.to_vec();
        code.extend([0xab; 20]);
        assert_eq!(delegated_address(&code), Some(Address([0xab; 20])));
        code.push(0);
        assert_eq!(delegated_address(&code), None);
        code.truncate(22);
        assert_eq!(delegated_address(&code), None);
        let mut other = vec![0xef, 0x01, 0x01];
        other.extend([0xab; 20]);
        assert_eq!(delegated_address(&other), None);
        assert_eq!(delegated_address(&[]), None);
    }
}
