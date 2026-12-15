//! A canonical encoder of `StatelessInput` for hand-built inputs, the decoder's inverse for
//! round trips, and the spec vectors of `tests/data/ssz-vectors.tsv`, whose expected outputs
//! are the execution spec's `run_stateless_guest` on each input.

// Each test target that includes this module uses a different part of it.
#![allow(dead_code)]

use primitives::hex;
use ssz::StatelessInput;

pub const SCHEMA_ID: [u8; 2] = [0x15, 0x01];

/// Every field of a `StatelessInput` in SSZ layout; fixed-size list elements are raw bytes.
#[derive(Clone)]
pub struct Shape {
    pub parent_hash: [u8; 32],
    pub fee_recipient: [u8; 20],
    pub state_root: [u8; 32],
    pub receipts_root: [u8; 32],
    pub logs_bloom: Vec<u8>,
    pub prev_randao: [u8; 32],
    pub block_number: u64,
    pub gas_limit: u64,
    pub gas_used: u64,
    pub timestamp: u64,
    pub extra_data: Vec<u8>,
    pub base_fee_per_gas: [u8; 32],
    pub block_hash: [u8; 32],
    pub transactions: Vec<Vec<u8>>,
    pub withdrawals: Vec<Vec<u8>>,
    pub blob_gas_used: u64,
    pub excess_blob_gas: u64,
    pub block_access_list: Vec<u8>,
    pub slot_number: u64,
    pub versioned_hashes: Vec<Vec<u8>>,
    pub parent_beacon_block_root: [u8; 32],
    pub deposits: Vec<Vec<u8>>,
    pub withdrawal_requests: Vec<Vec<u8>>,
    pub consolidations: Vec<Vec<u8>>,
    pub builder_deposits: Vec<Vec<u8>>,
    pub builder_exits: Vec<Vec<u8>>,
    pub state: Vec<Vec<u8>>,
    pub codes: Vec<Vec<u8>>,
    pub headers: Vec<Vec<u8>>,
    pub chain_id: u64,
}

impl Default for Shape {
    fn default() -> Self {
        Self {
            parent_hash: [0x11; 32],
            fee_recipient: [0x22; 20],
            state_root: [0x33; 32],
            receipts_root: [0x44; 32],
            logs_bloom: vec![0x55; 256],
            prev_randao: [0x66; 32],
            block_number: 1,
            gas_limit: 30_000_000,
            gas_used: 21_000,
            timestamp: 12,
            extra_data: Vec::new(),
            base_fee_per_gas: [7; 32],
            block_hash: [0x77; 32],
            transactions: Vec::new(),
            withdrawals: Vec::new(),
            blob_gas_used: 0,
            excess_blob_gas: 0,
            block_access_list: Vec::new(),
            slot_number: 5,
            versioned_hashes: Vec::new(),
            parent_beacon_block_root: [0x88; 32],
            deposits: Vec::new(),
            withdrawal_requests: Vec::new(),
            consolidations: Vec::new(),
            builder_deposits: Vec::new(),
            builder_exits: Vec::new(),
            state: Vec::new(),
            codes: Vec::new(),
            headers: Vec::new(),
            chain_id: 1,
        }
    }
}

pub enum Field {
    Fixed(Vec<u8>),
    Variable(Vec<u8>),
}

/// A container's canonical encoding: fixed fields and offsets in order, then the variable
/// fields.
pub fn container(fields: Vec<Field>) -> Vec<u8> {
    let fixed_size: usize = fields
        .iter()
        .map(|field| match field {
            Field::Fixed(bytes) => bytes.len(),
            Field::Variable(_) => 4,
        })
        .sum();
    let mut head: Vec<u8> = Vec::new();
    let mut tail: Vec<u8> = Vec::new();
    for field in fields {
        match field {
            Field::Fixed(bytes) => head.extend(bytes),
            Field::Variable(bytes) => {
                head.extend(offset(fixed_size + tail.len()));
                tail.extend(bytes);
            }
        }
    }
    head.extend(tail);
    head
}

/// A list of variable-size elements: offsets, then the elements.
pub fn var_list(items: &[Vec<u8>]) -> Vec<u8> {
    let mut head: Vec<u8> = Vec::new();
    let mut tail: Vec<u8> = Vec::new();
    for item in items {
        head.extend(offset(4 * items.len() + tail.len()));
        tail.extend(item);
    }
    head.extend(tail);
    head
}

pub fn offset(value: usize) -> [u8; 4] {
    u32::try_from(value).unwrap().to_le_bytes()
}

use Field::{Fixed, Variable};

impl Shape {
    pub fn payload(&self) -> Vec<u8> {
        container(vec![
            Fixed(self.parent_hash.to_vec()),
            Fixed(self.fee_recipient.to_vec()),
            Fixed(self.state_root.to_vec()),
            Fixed(self.receipts_root.to_vec()),
            Fixed(self.logs_bloom.clone()),
            Fixed(self.prev_randao.to_vec()),
            Fixed(self.block_number.to_le_bytes().to_vec()),
            Fixed(self.gas_limit.to_le_bytes().to_vec()),
            Fixed(self.gas_used.to_le_bytes().to_vec()),
            Fixed(self.timestamp.to_le_bytes().to_vec()),
            Variable(self.extra_data.clone()),
            Fixed(self.base_fee_per_gas.to_vec()),
            Fixed(self.block_hash.to_vec()),
            Variable(var_list(&self.transactions)),
            Variable(self.withdrawals.concat()),
            Fixed(self.blob_gas_used.to_le_bytes().to_vec()),
            Fixed(self.excess_blob_gas.to_le_bytes().to_vec()),
            Variable(self.block_access_list.clone()),
            Fixed(self.slot_number.to_le_bytes().to_vec()),
        ])
    }

    pub fn requests(&self) -> Vec<u8> {
        container(vec![
            Variable(self.deposits.concat()),
            Variable(self.withdrawal_requests.concat()),
            Variable(self.consolidations.concat()),
            Variable(self.builder_deposits.concat()),
            Variable(self.builder_exits.concat()),
        ])
    }

    pub fn new_payload_request(&self) -> Vec<u8> {
        container(vec![
            Variable(self.payload()),
            Variable(self.versioned_hashes.concat()),
            Fixed(self.parent_beacon_block_root.to_vec()),
            Variable(self.requests()),
        ])
    }

    pub fn witness(&self) -> Vec<u8> {
        container(vec![
            Variable(var_list(&self.state)),
            Variable(var_list(&self.codes)),
            Variable(var_list(&self.headers)),
        ])
    }

    /// The SSZ body, without the schema id.
    pub fn body(&self) -> Vec<u8> {
        container(vec![
            Variable(self.new_payload_request()),
            Variable(self.witness()),
            Fixed(self.chain_id.to_le_bytes().to_vec()),
        ])
    }

    pub fn input(&self) -> Vec<u8> {
        [SCHEMA_ID.to_vec(), self.body()].concat()
    }

    /// The values a decoded view holds, so `Shape::from_view(&decode(body)?).body() == body`
    /// is the spec's own canonicality check run in reverse.
    pub fn from_view(input: &StatelessInput<'_>) -> Self {
        let request = &input.new_payload_request;
        let payload = &request.execution_payload;
        let requests = &request.execution_requests;
        let mut base_fee_per_gas = [0u8; 32];
        for (bytes, limb) in base_fee_per_gas
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(payload.base_fee_per_gas.0)
        {
            *bytes = limb.to_le_bytes();
        }
        Self {
            parent_hash: payload.parent_hash.0,
            fee_recipient: payload.fee_recipient.0,
            state_root: payload.state_root.0,
            receipts_root: payload.receipts_root.0,
            logs_bloom: payload.logs_bloom.to_vec(),
            prev_randao: payload.prev_randao.0,
            block_number: payload.block_number,
            gas_limit: payload.gas_limit,
            gas_used: payload.gas_used,
            timestamp: payload.timestamp,
            extra_data: payload.extra_data.to_vec(),
            base_fee_per_gas,
            block_hash: payload.block_hash.0,
            transactions: payload.transactions.iter().map(<[u8]>::to_vec).collect(),
            withdrawals: payload.withdrawals.iter().map(|w| w.to_vec()).collect(),
            blob_gas_used: payload.blob_gas_used,
            excess_blob_gas: payload.excess_blob_gas,
            block_access_list: payload.block_access_list.to_vec(),
            slot_number: payload.slot_number,
            versioned_hashes: request
                .versioned_hashes
                .iter()
                .map(|h| h.to_vec())
                .collect(),
            parent_beacon_block_root: request.parent_beacon_block_root.0,
            deposits: requests.deposits.iter().map(|r| r.to_vec()).collect(),
            withdrawal_requests: requests.withdrawals.iter().map(|r| r.to_vec()).collect(),
            consolidations: requests.consolidations.iter().map(|r| r.to_vec()).collect(),
            builder_deposits: requests
                .builder_deposits
                .iter()
                .map(|r| r.to_vec())
                .collect(),
            builder_exits: requests.builder_exits.iter().map(|r| r.to_vec()).collect(),
            state: input.witness.state.iter().map(<[u8]>::to_vec).collect(),
            codes: input.witness.codes.iter().map(<[u8]>::to_vec).collect(),
            headers: input.witness.headers.iter().map(<[u8]>::to_vec).collect(),
            chain_id: input.chain_id,
        }
    }
}

/// Where each container starts in the body of a [`Shape`], for mutations.
pub struct Layout {
    pub new_payload_request: usize,
    pub execution_payload: usize,
    pub execution_requests: usize,
    pub witness: usize,
}

pub fn read_offset(body: &[u8], at: usize) -> usize {
    u32::from_le_bytes(body[at..at + 4].try_into().unwrap()) as usize
}

pub fn write_offset(body: &mut [u8], at: usize, value: usize) {
    body[at..at + 4].copy_from_slice(&offset(value));
}

impl Layout {
    pub fn of(body: &[u8]) -> Self {
        let new_payload_request = read_offset(body, 0);
        Self {
            new_payload_request,
            execution_payload: new_payload_request + read_offset(body, new_payload_request),
            execution_requests: new_payload_request + read_offset(body, new_payload_request + 40),
            witness: read_offset(body, 4),
        }
    }
}

pub struct Vector {
    pub name: String,
    pub input: Vec<u8>,
    pub output: Vec<u8>,
}

impl Vector {
    pub fn is_sentinel(&self) -> bool {
        self.output.iter().all(|byte| *byte == 0)
    }
}

/// The spec's verdicts on hand-built inputs and their mutations.
pub fn spec_vectors() -> Vec<Vector> {
    let vectors: Vec<Vector> = include_str!("../data/ssz-vectors.tsv")
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            assert_eq!(fields.len(), 3, "malformed vector line: {line}");
            Vector {
                name: fields[0].to_string(),
                input: hex::decode(fields[1]).expect("input hex"),
                output: hex::decode(fields[2]).expect("output hex"),
            }
        })
        .collect();
    assert!(vectors.len() > 100, "only {} vectors", vectors.len());
    for vector in &vectors {
        assert_eq!(vector.output.len(), 43, "{}", vector.name);
    }
    vectors
}
