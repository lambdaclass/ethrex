//! Builders shared by the stateless tests: witness headers field by field, a header chain, and
//! an input that passes every check up to execution, from which each test breaks one.

// Each test target that includes this module uses a different part of it.
#![allow(dead_code)]

#[path = "../../../ssz/tests/support/mod.rs"]
pub mod support;

use crypto::{Crypto, HostCrypto};
use primitives::rlp;
pub use support::Shape;

pub const PARENT_HASH: usize = 0;
pub const STATE_ROOT: usize = 3;
pub const NUMBER: usize = 8;
pub const GAS_LIMIT: usize = 9;
pub const GAS_USED: usize = 10;
pub const TIMESTAMP: usize = 11;
pub const BASE_FEE_PER_GAS: usize = 15;
pub const BLOB_GAS_USED: usize = 17;
pub const EXCESS_BLOB_GAS: usize = 18;
pub const SLOT_NUMBER: usize = 22;

/// A header's fields as the payloads of its RLP strings, in `blocks.py:Header` order: 23 for
/// Amsterdam, the first 21 for BPO5. Integers are minimal big-endian digits; a test widens one
/// by writing more digits.
#[derive(Clone, Debug)]
pub struct TestHeader {
    pub fields: Vec<Vec<u8>>,
}

pub fn int(value: u128) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let start = bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(bytes.len());
    bytes[start..].to_vec()
}

impl TestHeader {
    pub fn amsterdam() -> Self {
        let fields = vec![
            vec![0x11; 32],    // parent_hash
            vec![0x1d; 32],    // ommers_hash
            vec![0x22; 20],    // coinbase
            vec![0x33; 32],    // state_root
            vec![0x44; 32],    // transactions_root
            vec![0x55; 32],    // receipt_root
            vec![0; 256],      // bloom
            int(0),            // difficulty
            int(99),           // number
            int(30_000_000),   // gas_limit
            int(15_000_000),   // gas_used
            int(1000),         // timestamp
            b"extra".to_vec(), // extra_data
            vec![0x66; 32],    // prev_randao
            vec![0; 8],        // nonce
            int(7),            // base_fee_per_gas
            vec![0x77; 32],    // withdrawals_root
            int(0),            // blob_gas_used
            int(0),            // excess_blob_gas
            vec![0x88; 32],    // parent_beacon_block_root
            vec![0x99; 32],    // requests_hash
            vec![0xaa; 32],    // block_access_list_hash
            int(5),            // slot_number
        ];
        Self { fields }
    }

    pub fn bpo5() -> Self {
        let mut header = Self::amsterdam();
        header.fields.truncate(21);
        header
    }

    pub fn set(mut self, field: usize, value: Vec<u8>) -> Self {
        self.fields[field] = value;
        self
    }

    pub fn encode(&self) -> Vec<u8> {
        let payload: usize = self.fields.iter().map(|field| rlp::bytes_len(field)).sum();
        let mut out = Vec::new();
        rlp::write_list_header(&mut out, payload);
        for field in &self.fields {
            rlp::write_bytes(&mut out, field);
        }
        out
    }
}

/// Encodes `headers` oldest first, each naming the hash of the one before it as its parent.
pub fn chain(headers: Vec<TestHeader>) -> Vec<Vec<u8>> {
    let mut encoded: Vec<Vec<u8>> = Vec::new();
    for header in headers {
        let header = match encoded.last() {
            Some(previous) => header.set(PARENT_HASH, HostCrypto.keccak256(previous).0.to_vec()),
            None => header,
        };
        encoded.push(header.encode());
    }
    encoded
}

/// A little-endian SSZ uint256.
pub fn uint256_le(value: u128) -> [u8; 32] {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(&value.to_le_bytes());
    bytes
}

/// An input whose payload follows the last of `headers` and passes every check before
/// execution: the guest stops it at [`stateless::Stage::Execution`]. The parent's state is
/// empty, so its state trie decodes without a witness node.
pub fn passing_shape(mut headers: Vec<TestHeader>) -> Shape {
    if let Some(parent) = headers.last_mut() {
        parent.fields[STATE_ROOT] = trie::EMPTY_TRIE_ROOT.0.to_vec();
    }
    let headers = chain(headers);
    let mut shape = Shape {
        parent_hash: HostCrypto.keccak256(headers.last().unwrap()).0,
        block_number: 100,
        gas_limit: 30_000_000,
        gas_used: 21_000,
        timestamp: 1012,
        base_fee_per_gas: uint256_le(7),
        blob_gas_used: 0,
        excess_blob_gas: 0,
        headers,
        ..Shape::default()
    };
    seal(&mut shape);
    shape
}

pub fn passing_input() -> Shape {
    passing_shape(vec![TestHeader::amsterdam(), TestHeader::amsterdam()])
}

/// Sets the payload's block hash to the hash of the header it implies, so a test can change
/// any other field and still pass the block-hash check. A payload with an empty transaction
/// implies no header (the spec's trie refuses an empty value) and keeps its block hash.
pub fn seal(shape: &mut Shape) {
    let body = shape.body();
    let input = ssz::decode_stateless_input(&body).expect("the shape decodes");
    if let Some(header) = stateless::block::rebuild_header(&input.new_payload_request, &HostCrypto)
    {
        shape.block_hash = HostCrypto.keccak256(&header).0;
    }
}

/// The guest's output and stage for `shape`.
pub fn run(shape: &Shape) -> ([u8; 43], stateless::Stage) {
    stateless::run_with_stage(&shape.input(), &HostCrypto)
}
