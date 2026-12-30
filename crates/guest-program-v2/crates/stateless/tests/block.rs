//! The block a payload implies (`validation_helpers.py`, `fork.py:execute_block`'s size check). The
//! roots, requests hashes, block hash and block size are the spec's
//! (`validation_helpers.py:_payload_header`, `_payload_block`,
//! `execution_engine/requests.py:encode_execution_requests`, `requests.py:compute_requests_hash`),
//! computed with execution-specs on the same payloads.

mod common;

use common::*;
use crypto::{Crypto, HostCrypto};
use primitives::hex;
use stateless::Stage;
use stateless::block;

fn pattern(seed: usize, size: usize) -> Vec<u8> {
    (0..size).map(|k| ((seed + k) % 256) as u8).collect()
}

fn hash(text: &str) -> primitives::B256 {
    primitives::B256::from_slice(&hex::decode(text).unwrap()).unwrap()
}

/// Request lists of `counts[t]` items for type `t`, item `i` of type `t` being
/// `pattern(16 * t + i, size)`.
fn requests_shape(counts: [usize; 5]) -> Shape {
    let items = |t: usize, size: usize| (0..counts[t]).map(|i| pattern(16 * t + i, size)).collect();
    Shape {
        deposits: items(0, 192),
        withdrawal_requests: items(1, 76),
        consolidations: items(2, 116),
        builder_deposits: items(3, 184),
        builder_exits: items(4, 68),
        ..Shape::default()
    }
}

#[test]
fn requests_hash_matches_the_spec() {
    let cases: [([usize; 5], &str); 4] = [
        (
            [0; 5],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            [1, 0, 0, 0, 0],
            "57ec8b4e78011d9ab87d162b0a63c6a902bcb72d70660d89909138ff2d52b001",
        ),
        (
            [2, 0, 1, 0, 1],
            "680d6475144912e95bf4553ba7746b5eaafc2d5fcefb26a4149ff12ebb773cf8",
        ),
        (
            [1, 2, 1, 1, 3],
            "360c11c729ecbbe2dbe93f0b770bfbf8835602b3fe7faaabe03bbebe4dde4aea",
        ),
    ];
    for (counts, expected) in cases {
        let body = requests_shape(counts).body();
        let input = ssz::decode_stateless_input(&body).unwrap();
        let requests = &input.new_payload_request.execution_requests;
        assert_eq!(
            block::requests_hash(requests, &HostCrypto),
            hash(expected),
            "{counts:?}"
        );
    }
}

/// The payload of the spec vector: a legacy and 132 typed transactions (index keys past 0x7f
/// and 0x80), four withdrawals, three request types, extra data and BAL bytes.
fn spec_payload() -> Shape {
    let mut transactions = vec![
        hex::decode("cb010a8252088005801b0102").unwrap(),
        [vec![2], pattern(0x40, 120)].concat(),
        [vec![1], pattern(0x90, 30)].concat(),
    ];
    transactions.extend((0..130).map(|i| [vec![3], pattern(i, 5 + i)].concat()));
    let withdrawal = |index: u64, validator: u64, address: Vec<u8>, amount: u64| {
        [
            index.to_le_bytes().to_vec(),
            validator.to_le_bytes().to_vec(),
            address,
            amount.to_le_bytes().to_vec(),
        ]
        .concat()
    };
    let mut withdrawals: Vec<Vec<u8>> = (0..3u64)
        .map(|n| withdrawal(1000 + n, 7 * n, pattern(n as usize, 20), n * (1 << 40) + 1))
        .collect();
    withdrawals.push(withdrawal(0, 0, vec![0; 20], 0));
    let mut base_fee = [0u8; 32];
    base_fee[0] = 3;
    base_fee[8] = 0x40;
    Shape {
        parent_hash: pattern(0x10, 32).try_into().unwrap(),
        fee_recipient: pattern(0x20, 20).try_into().unwrap(),
        state_root: pattern(0x30, 32).try_into().unwrap(),
        receipts_root: pattern(0x40, 32).try_into().unwrap(),
        logs_bloom: pattern(0x50, 256),
        prev_randao: pattern(0x60, 32).try_into().unwrap(),
        block_number: 12345,
        gas_limit: 36_000_000,
        gas_used: 1_234_567,
        timestamp: 1_700_000_000,
        extra_data: b"stateless".to_vec(),
        base_fee_per_gas: base_fee,
        block_hash: [0; 32],
        transactions,
        withdrawals,
        blob_gas_used: 1 << 17,
        excess_blob_gas: 5_000_000,
        block_access_list: vec![0xc0],
        slot_number: 98765,
        parent_beacon_block_root: pattern(0x70, 32).try_into().unwrap(),
        deposits: vec![pattern(1, 192)],
        consolidations: vec![pattern(2, 116), pattern(3, 116)],
        builder_exits: vec![pattern(4, 68)],
        chain_id: 1,
        ..Shape::default()
    }
}

#[test]
fn rebuilt_header_matches_the_spec() {
    let shape = spec_payload();
    let input_bytes = shape.input();
    assert_eq!(
        input_bytes.len(),
        11_173,
        "the shape is the spec vector's input"
    );
    let input = ssz::decode_stateless_input(&input_bytes[2..]).unwrap();
    let request = &input.new_payload_request;
    let payload = &request.execution_payload;
    assert_eq!(
        block::transactions_root(&payload.transactions, &HostCrypto),
        Some(hash(
            "f22992229940265a0f4e28b904446bc6add90ced202a4410378248295010620b"
        ))
    );
    assert_eq!(
        block::withdrawals_root(payload, &HostCrypto),
        Some(hash(
            "61c105fbd05d35f7e572fce74247c25e56f2a46967305f0d5828548950793887"
        ))
    );
    assert_eq!(
        block::requests_hash(&request.execution_requests, &HostCrypto),
        hash("e39e89db8c2f6287ef10f74687d2737d284d6832aed3749603288aefec2c1298")
    );
    let header = block::rebuild_header(request, &HostCrypto).unwrap();
    assert_eq!(header.len(), 672);
    assert_eq!(
        HostCrypto.keccak256(&header),
        hash("08f40e8a92f2d6c9b85081b2821bd63e0a91739fedfa43eea8ca4bfdf0b57992")
    );
    assert_eq!(block::block_rlp_len(header.len(), payload), 10_341);
}

#[test]
fn empty_payload_tries_have_the_empty_root() {
    let body = Shape::default().body();
    let input = ssz::decode_stateless_input(&body).unwrap();
    let payload = &input.new_payload_request.execution_payload;
    assert_eq!(
        block::transactions_root(&payload.transactions, &HostCrypto),
        Some(trie::EMPTY_TRIE_ROOT)
    );
    assert_eq!(
        block::withdrawals_root(payload, &HostCrypto),
        Some(trie::EMPTY_TRIE_ROOT)
    );
}

#[test]
fn payload_checks_stop_at_their_stage_in_spec_order() {
    let with = |change: &dyn Fn(&mut Shape), reseal: bool| {
        let mut shape = passing_input();
        change(&mut shape);
        if reseal {
            seal(&mut shape);
        }
        run(&shape).1
    };
    // The empty-transaction check comes before the block hash, which an empty transaction
    // leaves intact.
    assert_eq!(
        with(&|shape| shape.transactions = vec![vec![]], true),
        Stage::EmptyTransaction
    );
    assert_eq!(
        with(&|shape| shape.transactions = vec![vec![]], false),
        Stage::EmptyTransaction
    );
    // Any payload field the header commits to, unsealed.
    assert_eq!(
        with(&|shape| shape.slot_number += 1, false),
        Stage::BlockHash
    );
    assert_eq!(
        with(&|shape| shape.block_access_list = vec![0xc1, 0x80], false),
        Stage::BlockHash
    );
    assert_eq!(
        with(&|shape| shape.deposits = vec![vec![0; 192]], false),
        Stage::BlockHash
    );
    assert_eq!(
        with(&|shape| shape.parent_beacon_block_root[0] ^= 1, false),
        Stage::BlockHash
    );
    // Every transaction must decode, even when the block hash commits to it.
    assert_eq!(
        with(&|shape| shape.transactions = vec![vec![0x02]], true),
        Stage::VersionedHashes
    );
    assert_eq!(
        with(&|shape| shape.transactions = vec![vec![0xff, 0xc0]], true),
        Stage::VersionedHashes
    );
    // A wrong block hash is found before an undecodable transaction.
    assert_eq!(
        with(&|shape| shape.transactions = vec![vec![0x02]], false),
        Stage::BlockHash
    );
    assert_eq!(
        with(&|shape| shape.versioned_hashes = vec![vec![1; 32]], true),
        Stage::VersionedHashes
    );
    // The block size comes before header validation, which this payload also fails.
    let big = |shape: &mut Shape| {
        shape.transactions = vec![fee_market_with_data(&vec![0; block::MAX_RLP_BLOCK_SIZE])];
        shape.excess_blob_gas = 1;
    };
    assert_eq!(with(&big, true), Stage::BlockSize);
    let fits = |shape: &mut Shape| {
        shape.transactions = vec![fee_market_with_data(&vec![
            0;
            block::MAX_RLP_BLOCK_SIZE / 2
        ])];
        shape.excess_blob_gas = 1;
    };
    assert_eq!(with(&fits, true), Stage::HeaderValidation);
}

/// The spec vector's fee-market transaction with `data` in place of its empty data.
fn fee_market_with_data(data: &[u8]) -> Vec<u8> {
    use primitives::rlp;
    let head = hex::decode("0101010a82520894").unwrap(); // chain id .. gas, address header
    let address = pattern(1, 20);
    let tail = hex::decode("05").unwrap(); // value
    let rest = hex::decode("c0800102").unwrap(); // access list, y parity, r, s
    let payload = head.len() + address.len() + tail.len() + rlp::bytes_len(data) + rest.len();
    let mut out = vec![0x02];
    rlp::write_list_header(&mut out, payload);
    out.extend(&head);
    out.extend(&address);
    out.extend(&tail);
    rlp::write_bytes(&mut out, data);
    out.extend(&rest);
    stateless::transaction::decode_transaction(&out).expect("the transaction decodes");
    out
}

#[test]
fn block_size_counts_legacy_as_lists_and_typed_as_strings() {
    let legacy = hex::decode("cb010a8252088005801b0102").unwrap();
    let typed = [vec![2], pattern(0, 70_000)].concat();
    let shape = Shape {
        transactions: vec![legacy.clone(), typed.clone()],
        withdrawals: vec![vec![0; 44]],
        ..Shape::default()
    };
    let body = shape.body();
    let input = ssz::decode_stateless_input(&body).unwrap();
    let payload = &input.new_payload_request.execution_payload;
    // [header, [legacy, typed string], [], [[0, 0, 0x00 * 20, 0]]] with a 600-byte header.
    let transactions = legacy.len() + 4 + typed.len();
    let withdrawal = 1 + 1 + 1 + 21 + 1;
    let payload_len = 600 + (4 + transactions) + 1 + (1 + withdrawal);
    assert_eq!(block::block_rlp_len(600, payload), 4 + payload_len);
    assert!(block::block_fits(600, payload));
    let room = block::MAX_RLP_BLOCK_SIZE - (4 + payload_len);
    assert!(block::block_fits(600 + room, payload));
    assert!(!block::block_fits(600 + room + 1, payload));
}

#[test]
fn versioned_hashes_must_equal_the_blob_hashes_in_order() {
    // Blob transactions of the spec's decode vectors: hashes 01aa.. and 01bb..; and one
    // without blobs.
    let blob = hex::decode(&format!(
        "03f8670101010a825208940102030405060708090a0b0c0d0e0f10111213148080c003f842a001{}a001{}010102",
        "aa".repeat(31),
        "bb".repeat(31)
    ))
    .unwrap();
    let fee_market =
        hex::decode("02e20101010a825208940102030405060708090a0b0c0d0e0f10111213140580c0800102")
            .unwrap();
    let aa = [vec![1], vec![0xaa; 31]].concat();
    let bb = [vec![1], vec![0xbb; 31]].concat();
    let verdict = |transactions: Vec<Vec<u8>>, versioned: Vec<Vec<u8>>| {
        let shape = Shape {
            transactions,
            versioned_hashes: versioned,
            ..Shape::default()
        };
        let body = shape.body();
        let input = ssz::decode_stateless_input(&body).unwrap();
        let request = &input.new_payload_request;
        block::transactions_match_versioned_hashes(
            &request.execution_payload.transactions,
            &request.versioned_hashes,
        )
    };
    let two = || vec![blob.clone(), fee_market.clone(), blob.clone()];
    let all = vec![aa.clone(), bb.clone(), aa.clone(), bb.clone()];
    assert!(verdict(two(), all.clone()));
    assert!(verdict(vec![fee_market.clone()], vec![]));
    assert!(verdict(vec![], vec![]));
    assert!(!verdict(two(), all[..3].to_vec()));
    assert!(!verdict(two(), [all.clone(), vec![aa.clone()]].concat()));
    assert!(!verdict(
        two(),
        vec![bb.clone(), aa.clone(), aa.clone(), bb.clone()]
    ));
    assert!(!verdict(
        two(),
        vec![aa.clone(), bb.clone(), bb.clone(), aa.clone()]
    ));
    assert!(!verdict(two(), vec![]));
    assert!(!verdict(vec![fee_market.clone(), vec![0x05]], vec![]));
    // An undecodable transaction after the last blob hash still fails the check.
    assert!(!verdict(vec![blob.clone(), vec![0x02]], all[..2].to_vec()));
    assert!(!verdict(vec![fee_market], vec![aa]));
}
