//! The block a payload implies (`execution_engine/validation_helpers.py:_payload_header`,
//! `_payload_block`; `new_payload.py:is_valid_block_hash`, `is_valid_versioned_hashes`;
//! `fork.py:execute_block`'s block size check).
//!
//! The payload's lists have no count limit, so nothing here keeps anything per transaction or
//! per withdrawal: each is read in place through the SSZ views, the roots stream over the
//! `rlp(index)` keys, and the transactions decoded for the versioned hashes are dropped one by
//! one. Nothing is copied whole either: a transaction longer than `trie::STREAMED_VALUE`
//! (4 KiB) is hashed into its leaf where it lies, and each request list is hashed after its
//! type byte where it lies (`Crypto::keccak256_parts`, `sha256_parts`). Every buffer is
//! allocated once at its final size, never grown, because ZisK's bump allocator never frees.
//! The heap spent is therefore a constant, whatever the counts and the sizes: per root, a node
//! buffer of at most about 4.7 KiB (a branch holding a value of up to 4 KiB) and at most about
//! 25 KiB of task and reference stacks; the rebuilt header, under 1 KiB; nothing for the
//! requests hash.

use alloc::vec::Vec;

use crypto::Crypto;
use primitives::{B256, rlp};
use ssz::decode::WITHDRAWAL_SIZE;
use ssz::{
    ExecutionPayload, ExecutionRequests, FixedList, NewPayloadRequest, PayloadFork, VarList,
};

use crate::requests::{
    BUILDER_DEPOSIT_REQUEST_TYPE, BUILDER_EXIT_REQUEST_TYPE, CONSOLIDATION_REQUEST_TYPE,
    DEPOSIT_REQUEST_TYPE, RequestsHash, WITHDRAWAL_REQUEST_TYPE,
};
use crate::transaction::decode_blob_hashes;

/// `EMPTY_OMMER_HASH = keccak256(rlp.encode([]))`.
pub const EMPTY_OMMER_HASH: B256 = B256([
    0x1d, 0xcc, 0x4d, 0xe8, 0xde, 0xc7, 0x5d, 0x7a, 0xab, 0x85, 0xb5, 0x67, 0xb6, 0xcc, 0xd4, 0x1a,
    0xd3, 0x12, 0x45, 0x1b, 0x94, 0x8a, 0x74, 0x13, 0xf0, 0xa1, 0x42, 0xfd, 0x40, 0xd4, 0x93, 0x47,
]);

/// `MAX_BLOCK_SIZE - SAFETY_MARGIN` (`fork.py`).
pub const MAX_RLP_BLOCK_SIZE: usize = 10_485_760 - 2_097_152;

const WITHDRAWAL_RLP_MAX: usize = 1 + 9 + 9 + 21 + 9;

/// `GAS_BLOCK_ACCESS_LIST_ITEM`: a valid block's access list holds at most `gas_limit / 2000`
/// accounts and storage keys together (`validate_block_access_list_gas_limit`).
pub(crate) const BLOCK_ACCESS_LIST_ITEM_GAS: u64 = 2000;

/// The most entries a count may size a cache for: the list and the gas limit are the input's,
/// so without a ceiling a crafted chain could make the guest reserve hundreds of MiB before
/// execution paid for one read. 2^16 covers a 131M-gas block's item limit; reads past it grow
/// the caches as they happen.
const MAX_PRESIZED_ENTRIES: usize = 1 << 16;

/// The accounts and the storage keys, changed or read, that a payload's block access list
/// `bal` names, each at most the EIP-7928 item limit of `gas_limit`, counted without keeping
/// anything. A valid
/// block's execution reads exactly these, so they size the witness read caches once. Counting
/// stops at the first item that does not decode; such a block fails at the access-list check
/// after it executed, its caches grown past the count.
pub fn access_list_counts(bal: &[u8], gas_limit: u64) -> (usize, usize) {
    crypto::profile_scope!(Bal);
    let limit = usize::try_from(gas_limit / BLOCK_ACCESS_LIST_ITEM_GAS)
        .unwrap_or(usize::MAX)
        .min(MAX_PRESIZED_ENTRIES);
    let (mut accounts, mut slots) = (0usize, 0usize);
    let Ok(mut list) = rlp::Decoder::new(bal).list() else {
        return (0, 0);
    };
    while !list.is_empty() && accounts < limit && slots < limit {
        let Ok(mut account) = list.list() else {
            break;
        };
        accounts += 1;
        if account.skip().is_err() {
            break;
        }
        // storage_changes, then storage_reads.
        for _ in 0..2 {
            let Ok(mut keys) = account.list() else {
                break;
            };
            while !keys.is_empty() && slots < limit && keys.skip().is_ok() {
                slots += 1;
            }
        }
    }
    (accounts, slots)
}

/// `b"" in payload.transactions` (`new_payload.py:execute_new_payload_request`).
pub fn has_empty_transaction(transactions: &VarList<'_>) -> bool {
    crypto::profile_scope!(BlockReconstruction);
    transactions.iter().any(<[u8]>::is_empty)
}

/// `rlp.encode(_payload_header(...))`: the header the payload implies, with the transactions
/// and withdrawals roots, the requests hash and the BAL hash computed from it.
/// An Amsterdam request implies `blocks.py`'s 23 fields; an Electra/Fulu one (0x1401) implies
/// `bpo2/blocks.py`'s 21, the same fields without `block_access_list_hash` and `slot_number`
/// (`bpo2/blocks.py:Header`). `None` where the spec's `_payload_header` raises.
pub fn rebuild_header<C: Crypto>(request: &NewPayloadRequest<'_>, crypto: &C) -> Option<Vec<u8>> {
    let requests_hash = requests_hash(&request.execution_requests, crypto);
    rebuild_header_with(request, &requests_hash, crypto)
}

/// [`rebuild_header`] with the payload's [`requests_hash`] computed by the caller, which
/// compares it with the executed requests' hash after execution.
pub fn rebuild_header_with<C: Crypto>(
    request: &NewPayloadRequest<'_>,
    requests_hash: &B256,
    crypto: &C,
) -> Option<Vec<u8>> {
    crypto::profile_scope!(BlockReconstruction);
    let payload = &request.execution_payload;
    let transactions_root = transactions_root(&payload.transactions, crypto)?;
    let withdrawals_root = withdrawals_root(payload, crypto)?;
    let block_access_list_hash = match request.fork {
        PayloadFork::Gloas => Some(crypto.keccak256(payload.block_access_list)),
        PayloadFork::ElectraFulu => None,
    };
    let base_fee_per_gas = payload.base_fee_per_gas;

    let hash_len = rlp::bytes_len(&[0; 32]);
    let mut payload_len = hash_len // parent_hash
        + hash_len // ommers_hash
        + rlp::bytes_len(&payload.fee_recipient.0)
        + hash_len // state_root
        + hash_len // transactions_root
        + hash_len // receipt_root
        + rlp::bytes_len(payload.logs_bloom)
        + rlp::u64_len(0) // difficulty
        + rlp::u64_len(payload.block_number)
        + rlp::u64_len(payload.gas_limit)
        + rlp::u64_len(payload.gas_used)
        + rlp::u64_len(payload.timestamp)
        + rlp::bytes_len(payload.extra_data)
        + hash_len // prev_randao
        + rlp::bytes_len(&[0; 8]) // nonce
        + rlp::u256_len(&base_fee_per_gas)
        + hash_len // withdrawals_root
        + rlp::u64_len(payload.blob_gas_used)
        + rlp::u64_len(payload.excess_blob_gas)
        + hash_len // parent_beacon_block_root
        + hash_len; // requests_hash
    if block_access_list_hash.is_some() {
        payload_len += hash_len // block_access_list_hash
            + rlp::u64_len(payload.slot_number);
    }
    let mut out = Vec::with_capacity(rlp::list_len(payload_len));
    rlp::write_list_header(&mut out, payload_len);
    rlp::write_bytes(&mut out, &payload.parent_hash.0);
    rlp::write_bytes(&mut out, &EMPTY_OMMER_HASH.0);
    rlp::write_bytes(&mut out, &payload.fee_recipient.0);
    rlp::write_bytes(&mut out, &payload.state_root.0);
    rlp::write_bytes(&mut out, &transactions_root.0);
    rlp::write_bytes(&mut out, &payload.receipts_root.0);
    rlp::write_bytes(&mut out, payload.logs_bloom);
    rlp::write_u64(&mut out, 0);
    rlp::write_u64(&mut out, payload.block_number);
    rlp::write_u64(&mut out, payload.gas_limit);
    rlp::write_u64(&mut out, payload.gas_used);
    rlp::write_u64(&mut out, payload.timestamp);
    rlp::write_bytes(&mut out, payload.extra_data);
    rlp::write_bytes(&mut out, &payload.prev_randao.0);
    rlp::write_bytes(&mut out, &[0; 8]);
    rlp::write_u256(&mut out, &base_fee_per_gas);
    rlp::write_bytes(&mut out, &withdrawals_root.0);
    rlp::write_u64(&mut out, payload.blob_gas_used);
    rlp::write_u64(&mut out, payload.excess_blob_gas);
    rlp::write_bytes(&mut out, &request.parent_beacon_block_root.0);
    rlp::write_bytes(&mut out, &requests_hash.0);
    if let Some(block_access_list_hash) = block_access_list_hash {
        rlp::write_bytes(&mut out, &block_access_list_hash.0);
        rlp::write_u64(&mut out, payload.slot_number);
    }
    Some(out)
}

/// The unsecured trie of `rlp(i) -> transactions[i]`, over the raw payload bytes.
pub fn transactions_root<C: Crypto>(transactions: &VarList<'_>, crypto: &C) -> Option<B256> {
    trie::index_root(transactions.len(), |index| transactions.get(index), crypto)
}

/// The unsecured trie of `rlp(i) -> rlp(withdrawals[i])`.
pub fn withdrawals_root<C: Crypto>(payload: &ExecutionPayload<'_>, crypto: &C) -> Option<B256> {
    let withdrawals = &payload.withdrawals;
    trie::index_root(
        withdrawals.len(),
        |index| withdrawals.get(index).map(WithdrawalRlp::new),
        crypto,
    )
}

/// `rlp.encode(withdrawal)`, `[index, validator_index, address, amount]`, in a buffer of its
/// own: the payload is at most 48 bytes, so the list header is one byte.
struct WithdrawalRlp {
    bytes: [u8; WITHDRAWAL_RLP_MAX],
    len: usize,
}

impl WithdrawalRlp {
    fn new(withdrawal: &[u8; WITHDRAWAL_SIZE]) -> Self {
        let (index, validator_index, address, amount) = withdrawal_fields(withdrawal);
        let payload_len = rlp::u64_len(index)
            + rlp::u64_len(validator_index)
            + rlp::bytes_len(address)
            + rlp::u64_len(amount);
        let mut encoded = Self {
            bytes: [0; WITHDRAWAL_RLP_MAX],
            len: 0,
        };
        encoded.push(0xc0 + payload_len as u8);
        encoded.push_u64(index);
        encoded.push_u64(validator_index);
        encoded.push(0x80 + 20);
        address.iter().for_each(|byte| encoded.push(*byte));
        encoded.push_u64(amount);
        encoded
    }

    fn push(&mut self, byte: u8) {
        if let Some(slot) = self.bytes.get_mut(self.len) {
            *slot = byte;
            self.len += 1;
        }
    }

    fn push_u64(&mut self, value: u64) {
        let digits = value.to_be_bytes();
        let digits = digits
            .get((value.leading_zeros() / 8) as usize..)
            .unwrap_or_default();
        match digits {
            [] => self.push(0x80),
            [digit] if *digit < 0x80 => self.push(*digit),
            _ => {
                self.push(0x80 + digits.len() as u8);
                digits.iter().for_each(|digit| self.push(*digit));
            }
        }
    }
}

impl AsRef<[u8]> for WithdrawalRlp {
    fn as_ref(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or_default()
    }
}

/// A withdrawal's SSZ fields: index, validator index, address, amount (Gwei).
pub(crate) fn withdrawal_fields(withdrawal: &[u8; WITHDRAWAL_SIZE]) -> (u64, u64, &[u8; 20], u64) {
    let (index, rest) = withdrawal
        .split_first_chunk::<8>()
        .unwrap_or((&[0; 8], &[]));
    let (validator_index, rest) = rest.split_first_chunk::<8>().unwrap_or((&[0; 8], &[]));
    let (address, rest) = rest.split_first_chunk::<20>().unwrap_or((&[0; 20], &[]));
    let amount = rest.first_chunk::<8>().unwrap_or(&[0; 8]);
    (
        u64::from_le_bytes(*index),
        u64::from_le_bytes(*validator_index),
        address,
        u64::from_le_bytes(*amount),
    )
}

/// `compute_requests_hash(encode_execution_requests(requests))`: the sha256 of the
/// concatenated sha256 of `type ‖ items` for each non-empty list, in type order. Each list is
/// hashed where it lies in the input, after its type byte, so no list is copied. An
/// Electra/Fulu request has no builder lists, so its hash covers types 0x00..0x02
/// (`bpo2/requests.py`).
pub fn requests_hash<C: Crypto>(requests: &ExecutionRequests<'_>, crypto: &C) -> B256 {
    crypto::profile_scope!(BlockReconstruction);
    let lists: [(u8, &[u8]); 5] = [
        (DEPOSIT_REQUEST_TYPE, requests.deposits.as_bytes()),
        (WITHDRAWAL_REQUEST_TYPE, requests.withdrawals.as_bytes()),
        (
            CONSOLIDATION_REQUEST_TYPE,
            requests.consolidations.as_bytes(),
        ),
        (
            BUILDER_DEPOSIT_REQUEST_TYPE,
            requests.builder_deposits.as_bytes(),
        ),
        (BUILDER_EXIT_REQUEST_TYPE, requests.builder_exits.as_bytes()),
    ];
    // `encode_execution_requests` leaves an empty list out, as the hash does. A fixed-size
    // container's SSZ is its bytes as they sit in the list.
    let mut hash = RequestsHash::new();
    for (request_type, items) in lists {
        hash.add(request_type, items, crypto);
    }
    hash.finish(crypto)
}

/// `is_valid_versioned_hashes`: every payload transaction decodes, and the blob transactions'
/// versioned hashes, concatenated in transaction order, equal the request's exactly.
/// Each transaction is decoded, compared and dropped before the next, so a false verdict may
/// come before the later transactions are decoded; any failure is the same `false`.
pub fn transactions_match_versioned_hashes(
    transactions: &VarList<'_>,
    versioned_hashes: &FixedList<'_, 32>,
) -> bool {
    crypto::profile_scope!(BlockReconstruction);
    let mut expected = versioned_hashes.iter();
    for raw in transactions.iter() {
        let Ok(blob_hashes) = decode_blob_hashes(raw) else {
            return false;
        };
        for hash in blob_hashes.hashes() {
            if expected.next() != Some(hash) {
                return false;
            }
        }
    }
    expected.next().is_none()
}

/// `len(rlp.encode(block)) <= MAX_RLP_BLOCK_SIZE` (`fork.py:execute_block`).
pub fn block_fits(header_len: usize, payload: &ExecutionPayload<'_>) -> bool {
    crypto::profile_scope!(BlockReconstruction);
    block_rlp_len(header_len, payload) <= MAX_RLP_BLOCK_SIZE
}

/// `len(rlp.encode(block))` for the block `_payload_block` builds, without encoding it:
/// `[header, transactions, [], withdrawals]`, where a legacy transaction is its own RLP list
/// and a typed one an RLP string of its bytes.
pub fn block_rlp_len(header_len: usize, payload: &ExecutionPayload<'_>) -> usize {
    let mut transactions_len = 0usize;
    for raw in payload.transactions.iter() {
        let encoded = match raw.first() {
            Some(0xc0..) => raw.len(),
            _ => rlp::bytes_len(raw),
        };
        transactions_len = transactions_len.saturating_add(encoded);
    }
    let mut withdrawals_len = 0usize;
    for withdrawal in payload.withdrawals.iter() {
        withdrawals_len = withdrawals_len.saturating_add(WithdrawalRlp::new(withdrawal).len);
    }
    let block_payload = header_len
        .saturating_add(list_len(transactions_len))
        .saturating_add(rlp::list_len(0)) // ommers
        .saturating_add(list_len(withdrawals_len));
    list_len(block_payload)
}

/// `rlp::list_len`, saturating instead of wrapping on lengths no input can reach.
fn list_len(payload_len: usize) -> usize {
    rlp::header_len(payload_len).saturating_add(payload_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use primitives::rlp::{write_bytes, write_list_header};

    fn list(items: &[Vec<u8>]) -> Vec<u8> {
        let payload: Vec<u8> = items.concat();
        let mut out = Vec::new();
        write_list_header(&mut out, payload.len());
        out.extend(payload);
        out
    }

    fn bytes(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_bytes(&mut out, payload);
        out
    }

    /// `[address, storage_changes, storage_reads, balance, nonce, code changes]` with
    /// `changed` slots of one change each and `read` slots.
    fn account(byte: u8, changed: u8, read: u8) -> Vec<u8> {
        let change = |slot: u8| list(&[bytes(&[slot]), list(&[list(&[bytes(&[1]), bytes(&[9])])])]);
        let changes: Vec<Vec<u8>> = (0..changed).map(change).collect();
        let reads: Vec<Vec<u8>> = (0..read).map(|slot| bytes(&[slot])).collect();
        list(&[
            bytes(&[byte; 20]),
            list(&changes),
            list(&reads),
            list(&[]),
            list(&[]),
            list(&[]),
        ])
    }

    #[test]
    fn access_list_counts_name_accounts_and_both_kinds_of_slots() {
        let bal = list(&[account(1, 2, 3), account(2, 0, 0), account(3, 1, 0)]);
        assert_eq!(access_list_counts(&bal, 60_000_000), (3, 6));
        // The item limit caps the counts: 10,000 gas allows 5 items, and the first account's
        // five slots reach it.
        assert_eq!(access_list_counts(&bal, 10_000), (1, 5));
        assert_eq!(access_list_counts(&bal, 1_999), (0, 0));
        // A gas limit past the ceiling counts no further than the ceiling.
        let many = list(&[account(1, 0, 200), account(2, 0, 200)]);
        assert_eq!(access_list_counts(&many, u64::MAX), (2, 400));
        let reads: Vec<Vec<u8>> = (0..MAX_PRESIZED_ENTRIES + 5).map(|_| bytes(&[7])).collect();
        let crafted = list(&[list(&[
            bytes(&[1; 20]),
            list(&[]),
            list(&reads),
            list(&[]),
            list(&[]),
            list(&[]),
        ])]);
        assert_eq!(
            access_list_counts(&crafted, u64::MAX),
            (1, MAX_PRESIZED_ENTRIES)
        );
        // Counting stops at what does not decode, and a non-list names nothing.
        let broken = list(&[account(1, 1, 1), vec![0x81, 0x00]]);
        assert_eq!(access_list_counts(&broken, 60_000_000), (1, 2));
        assert_eq!(access_list_counts(&[0x80], 60_000_000), (0, 0));
        assert_eq!(access_list_counts(&[], 60_000_000), (0, 0));
    }
}
