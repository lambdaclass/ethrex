//! What a schema id selects (`stateless_guest.py:deserialize_stateless_input` for 0x1501,
//! eth-act's `StatelessInputElectraFulu` for 0x1401): the shape of the request in the body, how
//! the witness read caches are sized, and how the block executes. Everything between them, the
//! header chain, the block the payload implies, header validation, the witness index and the
//! state trie, is Amsterdam's stateless procedure for both schema ids, so `crate::run` picks one
//! instantiation at entry and never checks the fork again.

use crypto::Crypto;
use evm::execution::BlockEnv;
use evm::fork::{Amsterdam, Bpo2, Fork};
use evm::state::{Diff, State};
use primitives::{B256, U256};
use ssz::{ExecutionPayload, PayloadFork, StatelessInput};
use trie::{WitnessBounds, WitnessState};

use crate::{Stage, block, execution};

/// How a block sizes the witness tables and its read caches before it runs: each table is
/// presized once from the block and grows past it, leaving the slot's width a dead slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Presize {
    /// Accounts and storage keys the block reads: the read caches' entries.
    pub accounts: usize,
    pub slots: usize,
    /// The most entries each witness table is presized for, whatever duplicates it carries.
    pub witness: WitnessBounds,
}

/// The witness entries a path the block walks may add: the heap budget allows a path of at
/// most 12 nodes, and its leaf an entry of its own.
const ENTRIES_PER_PATH: usize = 13;

/// The witness bounds of a block that walks `paths` trie paths with gas limit `gas_limit`:
/// [`ENTRIES_PER_PATH`] node entries a path, and a code for each item's 2,000 gas, since every
/// distinct code takes an account access or a transaction.
fn witness_bounds(paths: usize, gas_limit: u64) -> WitnessBounds {
    WitnessBounds {
        nodes: paths.saturating_mul(ENTRIES_PER_PATH),
        codes: per_item(u128::from(gas_limit)),
    }
}

/// The accounts a BPO2 block's state table and read cache are presized for, past what a
/// usual mainnet block touches. A table that fills grows by placing every
/// entry again at each doubling, which a presize spares; a block that touches more still grows
/// past it. 4,096 table slots of 8 bytes (32 KiB) a table.
const BPO2_ACCOUNTS: usize = 2_048;

/// The slots a BPO2 block's state table and read cache are presized for, past what a usual
/// mainnet block touches: 16,384 table slots of 8 bytes (128 KiB) a table.
const BPO2_SLOTS: usize = 8_192;

/// `gas / 2000`, the items `gas` pays for.
fn per_item(gas: u128) -> usize {
    usize::try_from(gas / u128::from(block::BLOCK_ACCESS_LIST_ITEM_GAS)).unwrap_or(usize::MAX)
}

/// A schema id's fork: its execution rules ([`Fork`]) and what the stateless procedure needs
/// of it besides.
pub trait Schema: Fork + Sized {
    /// `(ProtocolFork << 8) | 0x01`: big-endian in front of the SSZ body, little-endian in the
    /// output (`stateless_guest.py:serialize_stateless_output`).
    const ID: u16;
    /// The shape of the body's `NewPayloadRequest`.
    const PAYLOAD: PayloadFork;

    /// The block's presize; no schema goes without one, since a witness table sized from its
    /// entries alone lets duplicate entries reserve a slot each.
    fn presize(payload: &ExecutionPayload<'_>) -> Presize;

    /// Everything the block's state transition does from its block environment on, over the
    /// witness pre-state whose state trie is decoded: execution under this fork's rules, the
    /// post-state root and the comparisons that end it (`fork.py:execute_block`; BPO2:
    /// `bpo2/fork.py:state_transition` over Amsterdam's witness state). `requests_hash` is the
    /// payload's, `presize` this schema's.
    fn execute<'a, C: Crypto>(
        input: &StatelessInput<'a>,
        block_hashes: &[B256],
        pre_state: WitnessState<'a>,
        presize: Presize,
        requests_hash: &B256,
        crypto: &C,
        on_diff: impl FnOnce(&Diff<'_>),
    ) -> Result<(), Stage> {
        let request = &input.new_payload_request;
        let payload = &request.execution_payload;
        // The block environment. Execution decodes each payload transaction again, one at a
        // time, as `apply_body` does, and keeps of each only what gas pays for (`execution`):
        // the payload has no limit on its transaction count.
        let env = BlockEnv {
            chain_id: U256::from_u64(input.chain_id),
            coinbase: payload.fee_recipient,
            number: payload.block_number,
            timestamp: payload.timestamp,
            prev_randao: payload.prev_randao,
            gas_limit: payload.gas_limit,
            base_fee_per_gas: payload.base_fee_per_gas,
            excess_blob_gas: payload.excess_blob_gas,
            blob_base_fee: evm::gas::blob_base_fee::<Self>(payload.excess_blob_gas),
            slot_number: payload.slot_number,
            block_hashes,
        };
        let mut state = State::new(pre_state, presize.accounts, presize.slots);
        let output =
            execution::apply_body::<Self, _, _>(&mut state, &env, request, input.chain_id, crypto)?;
        // The post-state root from the block diff (`compute_state_root`), before any
        // comparison (`fork.py:execute_block`).
        on_diff(&state.diff());
        let state_root = state
            .post_state_root(crypto)
            .map_err(|_| Stage::PostStateRoot)?;
        execution::check_outputs::<Self>(&output, payload, requests_hash, &state_root)
    }
}

/// `stateless.py:STATELESS_INPUT_SCHEMA_ID`, Amsterdam's (`fork.py:execute_block`).
impl Schema for Amsterdam {
    const ID: u16 = 0x1501;
    const PAYLOAD: PayloadFork = PayloadFork::Gloas;

    /// The accounts and storage keys the payload's block access list names: a valid block's
    /// execution reads exactly these, and walks a path for each, at most the list's item
    /// limit together.
    fn presize(payload: &ExecutionPayload<'_>) -> Presize {
        let (accounts, slots) =
            block::access_list_counts(payload.block_access_list, payload.gas_limit);
        let items = accounts
            .saturating_add(slots)
            .min(per_item(u128::from(payload.gas_limit)));
        Presize {
            accounts,
            slots,
            witness: witness_bounds(items, payload.gas_limit),
        }
    }
}

/// eth-act's BPO2 schema id (`ProtocolFork::BPO2`, `stateless-validator-common`) and BPO2's
/// block (`bpo2/fork.py:state_transition`).
impl Schema for Bpo2 {
    const ID: u16 = 0x1401;
    const PAYLOAD: PayloadFork = PayloadFork::ElectraFulu;

    /// A BPO2 payload names none of the state its block touches, so the state's tables and the
    /// read caches are presized for [`BPO2_ACCOUNTS`] accounts and [`BPO2_SLOTS`] slots,
    /// whatever the payload claims. Its paths are what its gas can read: a slot for each 2,000
    /// gas through an access list, and BPO2 counts a block's gas after refunds, which buy at
    /// most a quarter more.
    fn presize(payload: &ExecutionPayload<'_>) -> Presize {
        let paths = per_item(u128::from(payload.gas_limit) * 5 / 4);
        Presize {
            accounts: BPO2_ACCOUNTS,
            slots: BPO2_SLOTS,
            witness: witness_bounds(paths, payload.gas_limit),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_ids_are_fork_index_and_revision() {
        // `ProtocolFork` indices: bpo2 0x14, amsterdam 0x15; revision 0x01.
        assert_eq!(<Amsterdam as Schema>::ID, (0x15 << 8) | 0x01);
        assert_eq!(<Bpo2 as Schema>::ID, (0x14 << 8) | 0x01);
        assert_eq!(<Amsterdam as Schema>::PAYLOAD, PayloadFork::Gloas);
        assert_eq!(<Bpo2 as Schema>::PAYLOAD, PayloadFork::ElectraFulu);
    }
}
