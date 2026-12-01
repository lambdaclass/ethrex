//! The witness header chain (`stateless.py:validate_headers`, `_decode_header`).

use alloc::vec::Vec;

use crypto::Crypto;
use primitives::rlp::{DecodeError, Decoder};
use primitives::{B256, U256};
use ssz::VarList;

use crate::uint::Uint;

/// The fields of a witness header that validation reads. Decoding checks every field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header<'a> {
    pub parent_hash: B256,
    pub state_root: B256,
    pub number: Uint<'a>,
    pub gas_limit: Uint<'a>,
    pub gas_used: Uint<'a>,
    pub timestamp: U256,
    pub base_fee_per_gas: Uint<'a>,
    pub blob_gas_used: u64,
    pub excess_blob_gas: u64,
}

/// An Amsterdam header (`blocks.py:Header`, 23 fields) or, failing that, a BPO5 header
/// (`bpo5/blocks.py:Header`, the same first 21 fields). Each field has its type's width
/// (`blocks.py`): `difficulty`, `number`, `gas_limit`, `gas_used` and `base_fee_per_gas` are
/// unbounded, `timestamp` is at most 32 bytes, `blob_gas_used`, `excess_blob_gas` and
/// `slot_number` at most 8. A header that is neither shape fails both decodes, as in the spec.
pub fn decode_header(encoded: &[u8]) -> Result<Header<'_>, DecodeError> {
    let mut outer = Decoder::new(encoded);
    let mut fields = outer.list()?;
    outer.finish()?;
    let parent_hash = B256(*fields.fixed_bytes::<32>()?);
    fields.fixed_bytes::<32>()?; // ommers_hash
    fields.fixed_bytes::<20>()?; // coinbase
    let state_root = B256(*fields.fixed_bytes::<32>()?);
    fields.fixed_bytes::<32>()?; // transactions_root
    fields.fixed_bytes::<32>()?; // receipt_root
    fields.fixed_bytes::<256>()?; // bloom
    Uint::decode(&mut fields)?; // difficulty
    let number = Uint::decode(&mut fields)?;
    let gas_limit = Uint::decode(&mut fields)?;
    let gas_used = Uint::decode(&mut fields)?;
    let timestamp = fields.u256()?;
    fields.bytes()?; // extra_data
    fields.fixed_bytes::<32>()?; // prev_randao
    fields.fixed_bytes::<8>()?; // nonce
    let base_fee_per_gas = Uint::decode(&mut fields)?;
    fields.fixed_bytes::<32>()?; // withdrawals_root
    let blob_gas_used = fields.u64()?;
    let excess_blob_gas = fields.u64()?;
    fields.fixed_bytes::<32>()?; // parent_beacon_block_root
    fields.fixed_bytes::<32>()?; // requests_hash
    // The two lengths differ, so at most one of the spec's decodes can succeed: 21 fields
    // are a BPO5 header, anything more must be exactly Amsterdam's last two.
    if !fields.is_empty() {
        fields.fixed_bytes::<32>()?; // block_access_list_hash
        fields.u64()?; // slot_number
    }
    fields.finish()?;
    Ok(Header {
        parent_hash,
        state_root,
        number,
        gas_limit,
        gas_used,
        timestamp,
        base_fee_per_gas,
        blob_gas_used,
        excess_blob_gas,
    })
}

/// The chain context the witness headers give (`fork.py:ChainContext`).
#[derive(Debug)]
pub struct HeaderChain<'a> {
    /// The last witness header: the parent (`stateless.py:verify_stateless_new_payload`).
    pub parent: Header<'a>,
    /// `keccak256` of each raw header, oldest first.
    pub block_hashes: Vec<B256>,
}

impl HeaderChain<'_> {
    /// `keccak256(rlp(parent))`: the parent's raw bytes, which strict decoding makes its only
    /// encoding, so the spec's `keccak256(rlp(parent_header))` is this hash.
    pub fn parent_hash(&self) -> Option<&B256> {
        self.block_hashes.last()
    }
}

/// Decodes and hashes every header, used or not, and checks that each names the one before
/// it as its parent. `None` when a header does not decode, the chain breaks or the list is
/// empty. SSZ already bounds the list at 256 headers.
pub fn validate_headers<'a, C: Crypto>(
    headers: &VarList<'a>,
    crypto: &C,
) -> Option<HeaderChain<'a>> {
    crypto::profile_scope!(WitnessHeaders);
    let mut block_hashes = Vec::with_capacity(headers.len());
    let mut parent = None;
    for encoded in headers.iter() {
        let header = decode_header(encoded).ok()?;
        if let Some(previous) = block_hashes.last()
            && header.parent_hash != *previous
        {
            return None;
        }
        block_hashes.push(crypto.keccak256(encoded));
        parent = Some(header);
    }
    Some(HeaderChain {
        parent: parent?,
        block_hashes,
    })
}
