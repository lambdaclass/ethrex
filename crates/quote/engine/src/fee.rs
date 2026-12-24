//! Fees that only the pool's own contracts can tell.
//!
//! Slipstream pools ask their factory for the fee on every swap, and the factory asks a contract
//! that the exchange can replace. The usual one follows how far the price has moved lately, so
//! the fee changes with every block even if nobody trades.

use crate::QuoteError;
use bytes::Bytes;
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_common::{
    Address, U256,
    types::{BlockHeader, GenericTransaction, TxKind},
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::Store;
use ethrex_vm::{Evm, ExecutionResult, backends::ExecutionGasCap};
use std::sync::Arc;

/// Selector of `fee()`.
const FEE: [u8; 4] = [0xdd, 0xca, 0x3f, 0x43];
/// A few reads and some arithmetic.
const GAS: u64 = 1_000_000;
/// Seconds between blocks.
const SLOT: u64 = 12;

/// What each pool will charge in the block after `head`, the first a trader can still reach.
/// `None` for a pool that does not say.
pub(crate) fn next(
    store: &Store,
    head: &BlockHeader,
    pools: &[Address],
) -> Result<Vec<Option<u32>>, QuoteError> {
    if pools.is_empty() {
        return Ok(Vec::new());
    }
    let db = StoreVmDatabase::new(store.clone(), head.clone())
        .map_err(|_| QuoteError::StateUnavailable(head.number))?;
    let mut vm = Evm::new_for_l1(db, Arc::new(NativeCrypto));
    let block = BlockHeader {
        number: head.number + 1,
        timestamp: head.timestamp + SLOT,
        parent_hash: head.hash(),
        ..head.clone()
    };
    let mut ask = |pool: &Address| {
        let call = GenericTransaction {
            to: TxKind::Call(*pool),
            input: Bytes::from_static(&FEE),
            gas: Some(GAS),
            ..Default::default()
        };
        match vm.simulate_tx_from_generic(&call, &block, ExecutionGasCap::Lifted) {
            Ok(ExecutionResult::Success { output, .. }) if output.len() == 32 => {
                u32::try_from(U256::from_big_endian(&output)).ok()
            }
            _ => None,
        }
    };
    Ok(pools.iter().map(&mut ask).collect())
}
