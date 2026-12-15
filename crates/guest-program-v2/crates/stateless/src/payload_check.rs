//! The `payload-test` guest's run (`bin/zisk`): a full 0x1401 input through the guest's own
//! decoder, its root, and whether the 21-field header the payload implies (BPO2's
//! `blocks.py:Header`, no `block_access_list_hash` or `slot_number`) hashes to its
//! `block_hash`. The host runs the same function on the same inputs, so its outputs are the
//! ones the ZisK guest must match.

use crypto::Crypto;
use evm::fork::Bpo2;
use ssz::PayloadFork;

use crate::{Schema, block};

/// The root, then 1 when the rebuilt header hashes to `block_hash`, 0 when it does not or the
/// payload implies no header (an empty transaction).
pub const CHECK_SIZE: usize = 33;

/// The last byte when the input is not a decodable 0x1401 input; the root is then zero.
pub const NOT_DECODED: u8 = 2;

pub fn check_payload<C: Crypto>(input: &[u8], crypto: &C) -> [u8; CHECK_SIZE] {
    let mut out = [0u8; CHECK_SIZE];
    let decoded = input
        .split_first_chunk::<2>()
        .filter(|(schema_id, _)| u16::from_be_bytes(**schema_id) == <Bpo2 as Schema>::ID)
        .and_then(|(_, body)| ssz::decode_stateless_input_as(body, PayloadFork::ElectraFulu).ok());
    let (root, verdict) = match decoded {
        None => (primitives::B256::ZERO, NOT_DECODED),
        Some(decoded) => {
            let request = &decoded.new_payload_request;
            let root = ssz::new_payload_request_root(request, crypto);
            let matches = block::rebuild_header(request, crypto).is_some_and(|header| {
                crypto.keccak256(&header) == request.execution_payload.block_hash
            });
            (root, u8::from(matches))
        }
    };
    for (slot, byte) in out.iter_mut().zip(root.0.into_iter().chain([verdict])) {
        *slot = byte;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::HostCrypto;
    use ssz::encode::Input;

    fn input(fork: PayloadFork, schema_id: [u8; 2]) -> Vec<u8> {
        [&schema_id[..], &Input::empty(fork).body()].concat()
    }

    #[test]
    fn only_a_decodable_bpo2_input_is_checked() {
        let crypto = HostCrypto;
        for not_bpo2 in [
            Vec::new(),
            Vec::from([0x14]),
            input(PayloadFork::ElectraFulu, [0x15, 0x01]),
            input(PayloadFork::Gloas, [0x14, 0x01]),
            input(PayloadFork::ElectraFulu, [0x14, 0x02]),
        ] {
            let out = check_payload(&not_bpo2, &crypto);
            assert_eq!(out[..32], [0; 32]);
            assert_eq!(out[32], NOT_DECODED);
        }
        let out = check_payload(&input(PayloadFork::ElectraFulu, [0x14, 0x01]), &crypto);
        assert_ne!(out[..32], [0; 32]);
        // A zero block hash is no header's hash.
        assert_eq!(out[32], 0);
    }

    #[test]
    fn a_sealed_payload_matches_and_any_change_does_not() {
        let crypto = HostCrypto;
        let mut values = Input::empty(PayloadFork::ElectraFulu);
        values.payload.transactions = Vec::from([Vec::from([0x02, 0xc0])]);
        let body = values.body();
        let decoded = ssz::decode_stateless_input_as(&body, PayloadFork::ElectraFulu).unwrap();
        let header = block::rebuild_header(&decoded.new_payload_request, &crypto).unwrap();
        values.payload.block_hash = crypto.keccak256(&header).0;
        let sealed = [&[0x14, 0x01][..], &values.body()].concat();
        assert_eq!(check_payload(&sealed, &crypto)[32], 1);
        values.payload.gas_used = 1;
        let changed = [&[0x14, 0x01][..], &values.body()].concat();
        assert_eq!(check_payload(&changed, &crypto)[32], 0);
        // An empty transaction implies no header.
        values.payload.transactions = Vec::from([Vec::new()]);
        let empty = [&[0x14, 0x01][..], &values.body()].concat();
        assert_eq!(check_payload(&empty, &crypto)[32], 0);
    }
}
