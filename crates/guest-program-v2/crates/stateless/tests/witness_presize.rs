//! The witness tables' presize per schema: from the bound each schema computes from its block,
//! which copies of witness entries cannot raise. A copy carries its own bytes in the input, so a
//! presize from the entries counted alone would let copies reserve a slot each.

mod common;

use common::Shape;
use crypto::{Crypto, HostCrypto};
use evm::fork::{Amsterdam, Bpo2};
use primitives::rlp;
use primitives::{B256, HashTable};
use ssz::PayloadFork;
use stateless::{Presize, Schema};
use trie::{WitnessBounds, WitnessIndex};

fn bytes(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    rlp::write_bytes(&mut out, payload);
    out
}

fn list(items: &[Vec<u8>]) -> Vec<u8> {
    let payload = items.concat();
    let mut out = Vec::new();
    rlp::write_list_header(&mut out, payload.len());
    out.extend(payload);
    out
}

/// A block access list of `accounts` accounts, the first reading `slots` storage keys.
fn access_list(accounts: u8, slots: u8) -> Vec<u8> {
    let entries: Vec<Vec<u8>> = (0..accounts)
        .map(|account| {
            let reads: Vec<Vec<u8>> = if account == 0 {
                (0..slots).map(|slot| bytes(&[slot + 1])).collect()
            } else {
                Vec::new()
            };
            list(&[
                bytes(&[account + 1; 20]),
                list(&[]),
                list(&reads),
                list(&[]),
                list(&[]),
                list(&[]),
            ])
        })
        .collect();
    list(&entries)
}

/// What schema `S` presizes for `shape`'s block.
fn presize_of<S: Schema>(shape: &Shape) -> Presize {
    let body = shape.body();
    let input = ssz::decode_stateless_input_as(&body, PayloadFork::Gloas).unwrap();
    S::presize(&input.new_payload_request.execution_payload)
}

/// 40-byte entries, distinct by their first eight bytes.
fn entries(count: u64, tag: u8) -> Vec<Vec<u8>> {
    (0..count)
        .map(|i| {
            let mut entry = vec![tag; 40];
            entry[..8].copy_from_slice(&i.to_le_bytes());
            entry
        })
        .collect()
}

fn capacity_for(entries: usize) -> usize {
    HashTable::<B256, ()>::with_capacity(entries).capacity()
}

/// A witness of 20 distinct nodes and 20 distinct codes, each copied until both tables'
/// entries reach twice `bounds`, keeps each table presized at its bound, and every entry
/// resolves.
fn copies_stay_at_the_bounds(bounds: WitnessBounds) {
    assert_ne!(bounds, WitnessBounds::NONE, "the schema computed no bound");
    assert!(bounds.nodes > 0 && bounds.codes > 0);
    let nodes = entries(20, 0xee);
    let codes = entries(20, 0xcc);
    let copies = |table: &[Vec<u8>], bound: usize| -> Vec<Vec<u8>> {
        table.iter().cycle().take(2 * bound).cloned().collect()
    };
    let state = copies(&nodes, bounds.nodes);
    let code = copies(&codes, bounds.codes);
    let index = WitnessIndex::build_within(
        state.iter().map(Vec::as_slice),
        code.iter().map(Vec::as_slice),
        bounds,
        &HostCrypto,
    );
    assert_eq!(
        index.capacities(),
        (capacity_for(bounds.nodes), capacity_for(bounds.codes))
    );
    assert_eq!((index.node_count(), index.code_count()), (20, 20));
    for (node, code) in nodes.iter().zip(&codes) {
        assert_eq!(index.node(&HostCrypto.keccak256(node)), Some(&node[..]));
        assert_eq!(index.code(&HostCrypto.keccak256(code)), Some(&code[..]));
    }
}

#[test]
fn witness_presize_on_amsterdam_is_13_entries_a_block_access_list_item() {
    let shape = Shape {
        gas_limit: 2_000_000,
        block_access_list: access_list(3, 7),
        ..Shape::default()
    };
    let presize = presize_of::<Amsterdam>(&shape);
    assert_eq!((presize.accounts, presize.slots), (3, 7));
    assert_eq!(
        presize.witness,
        WitnessBounds {
            nodes: 13 * 10,
            codes: 1_000
        }
    );
    copies_stay_at_the_bounds(presize.witness);
}

#[test]
fn witness_presize_on_bpo2_is_13_entries_a_slot_its_gas_can_read() {
    // No access list: the paths are what 2,000 gas a slot, and a quarter more after refunds,
    // reads. The read caches take a constant presize, whatever the payload.
    let shape = Shape {
        gas_limit: 2_000_000,
        block_access_list: access_list(3, 7),
        ..Shape::default()
    };
    let presize = presize_of::<Bpo2>(&shape);
    assert_eq!((presize.accounts, presize.slots), (2_048, 8_192));
    assert_eq!(
        presize.witness,
        WitnessBounds {
            nodes: 13 * 1_250,
            codes: 1_000
        }
    );
    copies_stay_at_the_bounds(presize.witness);
    // A payload that claims far more gas presizes the read caches the same.
    let claimed = Shape {
        gas_limit: 1 << 40,
        gas_used: 1 << 40,
        ..Shape::default()
    };
    let presize = presize_of::<Bpo2>(&claimed);
    assert_eq!((presize.accounts, presize.slots), (2_048, 8_192));
}
