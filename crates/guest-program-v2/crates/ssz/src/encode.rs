//! The canonical SSZ encoding of a `StatelessInput`'s values, the decoder's inverse:
//! `Input::from_view(&decode_stateless_input_as(body, fork)?).body() == body` for every body the
//! decoder accepts. Tests build inputs with it, as the SSZ bodies fed to the guest; the guest
//! itself only decodes.

use alloc::vec::Vec;

use crate::decode::{
    BUILDER_DEPOSIT_REQUEST_SIZE, BUILDER_EXIT_REQUEST_SIZE, CONSOLIDATION_REQUEST_SIZE,
    DEPOSIT_REQUEST_SIZE, PayloadFork, StatelessInput, WITHDRAWAL_REQUEST_SIZE, WITHDRAWAL_SIZE,
};

/// An `ExecutionPayload`'s values. Under [`PayloadFork::ElectraFulu`] the payload has no
/// `block_access_list` or `slot_number`, so they are not encoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Payload {
    pub parent_hash: [u8; 32],
    pub fee_recipient: [u8; 20],
    pub state_root: [u8; 32],
    pub receipts_root: [u8; 32],
    pub logs_bloom: [u8; 256],
    pub prev_randao: [u8; 32],
    pub block_number: u64,
    pub gas_limit: u64,
    pub gas_used: u64,
    pub timestamp: u64,
    pub extra_data: Vec<u8>,
    /// Little-endian, SSZ's uint256.
    pub base_fee_per_gas: [u8; 32],
    pub block_hash: [u8; 32],
    pub transactions: Vec<Vec<u8>>,
    pub withdrawals: Vec<[u8; WITHDRAWAL_SIZE]>,
    pub blob_gas_used: u64,
    pub excess_blob_gas: u64,
    pub block_access_list: Vec<u8>,
    pub slot_number: u64,
}

impl Default for Payload {
    fn default() -> Self {
        Self {
            parent_hash: [0; 32],
            fee_recipient: [0; 20],
            state_root: [0; 32],
            receipts_root: [0; 32],
            logs_bloom: [0; 256],
            prev_randao: [0; 32],
            block_number: 0,
            gas_limit: 0,
            gas_used: 0,
            timestamp: 0,
            extra_data: Vec::new(),
            base_fee_per_gas: [0; 32],
            block_hash: [0; 32],
            transactions: Vec::new(),
            withdrawals: Vec::new(),
            blob_gas_used: 0,
            excess_blob_gas: 0,
            block_access_list: Vec::new(),
            slot_number: 0,
        }
    }
}

/// The request lists. Under [`PayloadFork::ElectraFulu`] the container has no builder lists, so
/// they are not encoded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Requests {
    pub deposits: Vec<[u8; DEPOSIT_REQUEST_SIZE]>,
    pub withdrawals: Vec<[u8; WITHDRAWAL_REQUEST_SIZE]>,
    pub consolidations: Vec<[u8; CONSOLIDATION_REQUEST_SIZE]>,
    pub builder_deposits: Vec<[u8; BUILDER_DEPOSIT_REQUEST_SIZE]>,
    pub builder_exits: Vec<[u8; BUILDER_EXIT_REQUEST_SIZE]>,
}

/// A `StatelessInput`'s values, its request in `fork`'s shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Input {
    pub fork: PayloadFork,
    pub payload: Payload,
    pub versioned_hashes: Vec<[u8; 32]>,
    pub parent_beacon_block_root: [u8; 32],
    pub requests: Requests,
    pub state: Vec<Vec<u8>>,
    pub codes: Vec<Vec<u8>>,
    pub headers: Vec<Vec<u8>>,
    pub chain_id: u64,
}

impl Input {
    /// An input with every field zero or empty.
    pub fn empty(fork: PayloadFork) -> Self {
        Self {
            fork,
            payload: Payload::default(),
            versioned_hashes: Vec::new(),
            parent_beacon_block_root: [0; 32],
            requests: Requests::default(),
            state: Vec::new(),
            codes: Vec::new(),
            headers: Vec::new(),
            chain_id: 0,
        }
    }

    /// The values a decoded view holds.
    pub fn from_view(input: &StatelessInput<'_>) -> Self {
        let request = &input.new_payload_request;
        let view = &request.execution_payload;
        let requests = &request.execution_requests;
        let mut base_fee_per_gas = [0u8; 32];
        for (bytes, limb) in base_fee_per_gas
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(view.base_fee_per_gas.0)
        {
            *bytes = limb.to_le_bytes();
        }
        Self {
            fork: request.fork,
            payload: Payload {
                parent_hash: view.parent_hash.0,
                fee_recipient: view.fee_recipient.0,
                state_root: view.state_root.0,
                receipts_root: view.receipts_root.0,
                logs_bloom: *view.logs_bloom,
                prev_randao: view.prev_randao.0,
                block_number: view.block_number,
                gas_limit: view.gas_limit,
                gas_used: view.gas_used,
                timestamp: view.timestamp,
                extra_data: view.extra_data.to_vec(),
                base_fee_per_gas,
                block_hash: view.block_hash.0,
                transactions: view.transactions.iter().map(<[u8]>::to_vec).collect(),
                withdrawals: view.withdrawals.iter().copied().collect(),
                blob_gas_used: view.blob_gas_used,
                excess_blob_gas: view.excess_blob_gas,
                block_access_list: view.block_access_list.to_vec(),
                slot_number: view.slot_number,
            },
            versioned_hashes: request.versioned_hashes.iter().copied().collect(),
            parent_beacon_block_root: request.parent_beacon_block_root.0,
            requests: Requests {
                deposits: requests.deposits.iter().copied().collect(),
                withdrawals: requests.withdrawals.iter().copied().collect(),
                consolidations: requests.consolidations.iter().copied().collect(),
                builder_deposits: requests.builder_deposits.iter().copied().collect(),
                builder_exits: requests.builder_exits.iter().copied().collect(),
            },
            state: input.witness.state.iter().map(<[u8]>::to_vec).collect(),
            codes: input.witness.codes.iter().map(<[u8]>::to_vec).collect(),
            headers: input.witness.headers.iter().map(<[u8]>::to_vec).collect(),
            chain_id: input.chain_id,
        }
    }

    /// The SSZ body, without the schema id.
    pub fn body(&self) -> Vec<u8> {
        container(&[
            Part::Variable(self.new_payload_request()),
            Part::Variable(self.witness()),
            Part::Fixed(&self.chain_id.to_le_bytes()),
        ])
    }

    fn new_payload_request(&self) -> Vec<u8> {
        container(&[
            Part::Variable(self.execution_payload()),
            Part::Variable(self.versioned_hashes.as_flattened().to_vec()),
            Part::Fixed(&self.parent_beacon_block_root),
            Part::Variable(self.execution_requests()),
        ])
    }

    fn execution_payload(&self) -> Vec<u8> {
        let payload = &self.payload;
        let (block_number, gas_limit, gas_used, timestamp) = (
            payload.block_number.to_le_bytes(),
            payload.gas_limit.to_le_bytes(),
            payload.gas_used.to_le_bytes(),
            payload.timestamp.to_le_bytes(),
        );
        let (blob_gas_used, excess_blob_gas, slot_number) = (
            payload.blob_gas_used.to_le_bytes(),
            payload.excess_blob_gas.to_le_bytes(),
            payload.slot_number.to_le_bytes(),
        );
        let mut parts = Vec::from([
            Part::Fixed(&payload.parent_hash),
            Part::Fixed(&payload.fee_recipient),
            Part::Fixed(&payload.state_root),
            Part::Fixed(&payload.receipts_root),
            Part::Fixed(&payload.logs_bloom),
            Part::Fixed(&payload.prev_randao),
            Part::Fixed(&block_number),
            Part::Fixed(&gas_limit),
            Part::Fixed(&gas_used),
            Part::Fixed(&timestamp),
            Part::Variable(payload.extra_data.clone()),
            Part::Fixed(&payload.base_fee_per_gas),
            Part::Fixed(&payload.block_hash),
            Part::Variable(var_list(&payload.transactions)),
            Part::Variable(payload.withdrawals.as_flattened().to_vec()),
            Part::Fixed(&blob_gas_used),
            Part::Fixed(&excess_blob_gas),
        ]);
        if self.fork == PayloadFork::Gloas {
            parts.push(Part::Variable(payload.block_access_list.clone()));
            parts.push(Part::Fixed(&slot_number));
        }
        container(&parts)
    }

    fn execution_requests(&self) -> Vec<u8> {
        let requests = &self.requests;
        let mut parts = Vec::from([
            Part::Variable(requests.deposits.as_flattened().to_vec()),
            Part::Variable(requests.withdrawals.as_flattened().to_vec()),
            Part::Variable(requests.consolidations.as_flattened().to_vec()),
        ]);
        if self.fork == PayloadFork::Gloas {
            parts.push(Part::Variable(
                requests.builder_deposits.as_flattened().to_vec(),
            ));
            parts.push(Part::Variable(
                requests.builder_exits.as_flattened().to_vec(),
            ));
        }
        container(&parts)
    }

    fn witness(&self) -> Vec<u8> {
        container(&[
            Part::Variable(var_list(&self.state)),
            Part::Variable(var_list(&self.codes)),
            Part::Variable(var_list(&self.headers)),
        ])
    }
}

/// A container field: fixed-size bytes in place, or variable-size bytes behind an offset.
enum Part<'a> {
    Fixed(&'a [u8]),
    Variable(Vec<u8>),
}

const OFFSET_SIZE: usize = 4;

/// The fixed fields and offsets in order, then the variable fields.
fn container(parts: &[Part<'_>]) -> Vec<u8> {
    let fixed_size: usize = parts
        .iter()
        .map(|part| match part {
            Part::Fixed(bytes) => bytes.len(),
            Part::Variable(_) => OFFSET_SIZE,
        })
        .sum();
    let variable_size: usize = parts
        .iter()
        .map(|part| match part {
            Part::Fixed(_) => 0,
            Part::Variable(bytes) => bytes.len(),
        })
        .sum();
    let mut out = Vec::with_capacity(fixed_size + variable_size);
    let mut next = fixed_size;
    for part in parts {
        match part {
            Part::Fixed(bytes) => out.extend_from_slice(bytes),
            Part::Variable(bytes) => {
                out.extend_from_slice(&offset(next));
                next += bytes.len();
            }
        }
    }
    for part in parts {
        if let Part::Variable(bytes) = part {
            out.extend_from_slice(bytes);
        }
    }
    out
}

/// A list of variable-size elements: their offsets, then the elements.
fn var_list(items: &[Vec<u8>]) -> Vec<u8> {
    let table = items.len().saturating_mul(OFFSET_SIZE);
    let mut out = Vec::with_capacity(table + items.iter().map(Vec::len).sum::<usize>());
    let mut next = table;
    for item in items {
        out.extend_from_slice(&offset(next));
        next += item.len();
    }
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

/// An SSZ offset. Every offset in a body is below 2^32, the most a decoder can read.
fn offset(value: usize) -> [u8; OFFSET_SIZE] {
    u32::try_from(value).unwrap_or(u32::MAX).to_le_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::decode_stateless_input_as;

    fn rich(fork: PayloadFork) -> Input {
        let mut input = Input::empty(fork);
        input.payload.extra_data = Vec::from([1, 2, 3]);
        input.payload.transactions = Vec::from([Vec::from([0xaa; 40]), Vec::new()]);
        input.payload.withdrawals = Vec::from([[1; WITHDRAWAL_SIZE]]);
        input.payload.slot_number = 9;
        input.versioned_hashes = Vec::from([[2; 32]]);
        input.requests.deposits = Vec::from([[3; DEPOSIT_REQUEST_SIZE]]);
        input.requests.consolidations = Vec::from([[5; CONSOLIDATION_REQUEST_SIZE]; 2]);
        input.headers = Vec::from([Vec::from([7; 20])]);
        input.chain_id = 17;
        if fork == PayloadFork::Gloas {
            input.payload.block_access_list = Vec::from([0xcc; 5]);
            input.requests.builder_exits = Vec::from([[6; BUILDER_EXIT_REQUEST_SIZE]]);
        } else {
            input.payload.slot_number = 0;
        }
        input
    }

    #[test]
    fn both_shapes_round_trip_through_the_decoder() {
        for fork in [PayloadFork::ElectraFulu, PayloadFork::Gloas] {
            let input = rich(fork);
            let body = input.body();
            let decoded = decode_stateless_input_as(&body, fork).unwrap();
            assert_eq!(decoded.new_payload_request.fork, fork);
            assert_eq!(Input::from_view(&decoded), input, "{fork:?}");
        }
    }

    #[test]
    fn the_fixed_parts_are_the_schema_crates() {
        // 16 + 44 + payload + requests + 12 for an input with every list empty.
        assert_eq!(
            Input::empty(PayloadFork::ElectraFulu).body().len(),
            16 + 44 + 528 + 12 + 12
        );
        assert_eq!(
            Input::empty(PayloadFork::Gloas).body().len(),
            16 + 44 + 540 + 20 + 12
        );
    }

    #[test]
    fn fields_the_shape_lacks_are_not_encoded() {
        let mut input = Input::empty(PayloadFork::ElectraFulu);
        let plain = input.body();
        input.payload.block_access_list = Vec::from([1, 2]);
        input.payload.slot_number = 4;
        input.requests.builder_deposits = Vec::from([[1; BUILDER_DEPOSIT_REQUEST_SIZE]]);
        assert_eq!(input.body(), plain);
    }

    #[test]
    fn variable_lists_put_their_offsets_first() {
        let list = var_list(&[Vec::from([0xaa, 0xbb]), Vec::new(), Vec::from([0xcc])]);
        assert_eq!(
            list,
            [12, 0, 0, 0, 14, 0, 0, 0, 14, 0, 0, 0, 0xaa, 0xbb, 0xcc]
        );
        assert!(var_list(&[]).is_empty());
        assert_eq!(offset(usize::MAX), [0xff; 4]);
    }
}
