//! EIP-7685 requests (`requests.py`, `fork.py:process_general_purpose_requests`): the deposits
//! execution finds in the deposit contract's logs,
//! and the requests hash, of the payload's requests for the block hash and of the executed
//! requests for the check that ends execution.

use alloc::vec::Vec;

use crypto::Crypto;
use evm::logs::Logs;
use primitives::{Address, B256};

/// `DEPOSIT_CONTRACT_ADDRESS`, mainnet's deposit contract.
pub const DEPOSIT_CONTRACT_ADDRESS: Address = Address([
    0x00, 0x00, 0x00, 0x00, 0x21, 0x9a, 0xb5, 0x40, 0x35, 0x6c, 0xbb, 0x83, 0x9c, 0xbe, 0x05, 0x30,
    0x3d, 0x77, 0x05, 0xfa,
]);

/// Sepolia's deposit contract.
pub const SEPOLIA_DEPOSIT_CONTRACT_ADDRESS: Address = Address([
    0x7f, 0x02, 0xc3, 0xe3, 0xc9, 0x8b, 0x13, 0x30, 0x55, 0xb8, 0xb3, 0x48, 0xb2, 0xac, 0x62, 0x56,
    0x69, 0xed, 0x29, 0x5d,
]);

pub const SEPOLIA_CHAIN_ID: u64 = 11_155_111;

/// `DEPOSIT_EVENT_SIGNATURE_HASH`, `keccak256(b"DepositEvent(bytes,bytes,bytes,bytes,bytes)")`.
pub const DEPOSIT_EVENT_SIGNATURE_HASH: B256 = B256([
    0x64, 0x9b, 0xbc, 0x62, 0xd0, 0xe3, 0x13, 0x42, 0xaf, 0xea, 0x4e, 0x5c, 0xd8, 0x2d, 0x40, 0x49,
    0xe7, 0xe1, 0xee, 0x91, 0x2f, 0xc0, 0x88, 0x9a, 0xa7, 0x90, 0x80, 0x3b, 0xe3, 0x90, 0x38, 0xc5,
]);

pub const DEPOSIT_REQUEST_TYPE: u8 = 0x00;
pub const WITHDRAWAL_REQUEST_TYPE: u8 = 0x01;
pub const CONSOLIDATION_REQUEST_TYPE: u8 = 0x02;
pub const BUILDER_DEPOSIT_REQUEST_TYPE: u8 = 0x03;
pub const BUILDER_EXIT_REQUEST_TYPE: u8 = 0x04;

/// `pubkey ‖ withdrawal_credentials ‖ amount ‖ signature ‖ index`.
pub const DEPOSIT_DATA_SIZE: usize = 48 + 32 + 8 + 96 + 8;

const DEPOSIT_EVENT_LENGTH: usize = 576;

/// Each field's offset in the event data, which its head word names and where its length word
/// sits, and its length.
const DEPOSIT_FIELDS: [(usize, usize); 5] = [(160, 48), (256, 32), (320, 8), (384, 96), (512, 8)];

/// The least gas a deposit log costs: LOG1 with 576 bytes of data, 375 + 375 + 8 a byte.
const DEPOSIT_LOG_GAS: u64 = 375 + 375 + 8 * DEPOSIT_EVENT_LENGTH as u64;

/// The deposit contract whose logs are deposits on `chain_id`: the spec's mainnet address on
/// every chain but Sepolia, whose blocks carry deposits from its own contract: a deliberate
/// divergence from `requests.py`, which hardcodes the mainnet address, so that Sepolia blocks
/// validate.
pub fn deposit_contract_address(chain_id: u64) -> Address {
    if chain_id == SEPOLIA_CHAIN_ID {
        SEPOLIA_DEPOSIT_CONTRACT_ADDRESS
    } else {
        DEPOSIT_CONTRACT_ADDRESS
    }
}

/// The big-endian word at `offset` of `data` equals `value`: `Uint.from_be_bytes(data[offset:
/// offset + 32]) == value`.
fn word_is(data: &[u8], offset: usize, value: usize) -> bool {
    let Some(word) = data.get(offset..offset + 32) else {
        return false;
    };
    let (high, low) = word.split_at(24);
    high.iter().all(|byte| *byte == 0)
        && <[u8; 8]>::try_from(low).ok().map(u64::from_be_bytes) == Some(value as u64)
}

/// `extract_deposit_data`: the five fields of a `DepositEvent`'s data in the consensus layer's
/// order, or `None` where the spec raises: data of any length but 576 bytes, or a head offset
/// or a length word other than the fixed layout's.
pub fn extract_deposit_data(data: &[u8]) -> Option<[u8; DEPOSIT_DATA_SIZE]> {
    if data.len() != DEPOSIT_EVENT_LENGTH {
        return None;
    }
    for (head, (offset, _)) in DEPOSIT_FIELDS.iter().enumerate() {
        if !word_is(data, 32 * head, *offset) {
            return None;
        }
    }
    let mut out = [0u8; DEPOSIT_DATA_SIZE];
    let mut at = 0;
    for (offset, size) in DEPOSIT_FIELDS {
        if !word_is(data, offset, size) {
            return None;
        }
        out.get_mut(at..at + size)?
            .copy_from_slice(data.get(offset + 32..offset + 32 + size)?);
        at += size;
    }
    Some(out)
}

/// `parse_deposit_requests`, a transaction at a time: the deposits in the logs of each
/// receipt, in order. The spec walks the receipts after the withdrawals and raises at the
/// first malformed deposit; here a malformed one is remembered and reported when the spec
/// would find it, so a later transaction's failure keeps its own stage.
pub struct Deposits {
    contract: Address,
    data: Vec<u8>,
    malformed: bool,
}

impl Deposits {
    /// Sized for `payload_bytes`, the payload's deposits, which a valid block's execution
    /// produces exactly, but for no more than the deposit logs the block's `gas_limit` pays
    /// for: a crafted payload's list may be as long as the input. More deposits grow it.
    pub fn new(chain_id: u64, payload_bytes: usize, gas_limit: u64) -> Self {
        let affordable = usize::try_from(gas_limit / DEPOSIT_LOG_GAS)
            .unwrap_or(usize::MAX)
            .saturating_mul(DEPOSIT_DATA_SIZE);
        Self {
            contract: deposit_contract_address(chain_id),
            data: Vec::with_capacity(payload_bytes.min(affordable)),
            malformed: false,
        }
    }

    /// The deposits among one receipt's `logs`: every log of the deposit contract whose first
    /// topic is the deposit event's.
    pub fn add(&mut self, logs: &Logs) {
        crypto::profile_scope!(SystemCalls);
        if self.malformed {
            return;
        }
        let deposits = logs.iter().filter(|log| {
            log.address == self.contract
                && log.topics.first() == Some(&DEPOSIT_EVENT_SIGNATURE_HASH)
        });
        for log in deposits {
            match extract_deposit_data(log.data) {
                Some(deposit) => self.data.extend_from_slice(&deposit),
                None => {
                    self.malformed = true;
                    return;
                }
            }
        }
    }

    /// The concatenated deposits, or `None` when one was malformed.
    pub fn requests(&self) -> Option<&[u8]> {
        (!self.malformed).then_some(self.data.as_slice())
    }
}

/// `compute_requests_hash` of typed requests added in type order: the sha256 of the
/// concatenated sha256 of each `type ‖ data`, a request with no data left out (the spec
/// appends only non-empty requests). Nothing is copied: each request is hashed where it lies.
pub struct RequestsHash {
    hashes: [u8; 5 * 32],
    count: usize,
}

impl Default for RequestsHash {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestsHash {
    pub fn new() -> Self {
        Self {
            hashes: [0; 5 * 32],
            count: 0,
        }
    }

    pub fn add<C: Crypto>(&mut self, request_type: u8, data: &[u8], crypto: &C) {
        if data.is_empty() {
            return;
        }
        let hash = crypto.sha256_parts(&[&[request_type], data]);
        if let Some(slot) = self.hashes.get_mut(self.count * 32..(self.count + 1) * 32) {
            slot.copy_from_slice(&hash.0);
            self.count += 1;
        }
    }

    pub fn finish<C: Crypto>(&self, crypto: &C) -> B256 {
        crypto.sha256(self.hashes.get(..self.count * 32).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::HostCrypto;
    use primitives::hex;

    #[test]
    fn only_sepolia_switches_the_deposit_contract() {
        assert_eq!(
            deposit_contract_address(11_155_111),
            SEPOLIA_DEPOSIT_CONTRACT_ADDRESS
        );
        for chain_id in [0, 1, 2, 17_000, 560_048, 11_155_110, 11_155_112, u64::MAX] {
            assert_eq!(
                deposit_contract_address(chain_id),
                DEPOSIT_CONTRACT_ADDRESS,
                "{chain_id}"
            );
        }
        assert_eq!(
            hex::encode(&DEPOSIT_CONTRACT_ADDRESS.0),
            "00000000219ab540356cbb839cbe05303d7705fa"
        );
        assert_eq!(
            hex::encode(&SEPOLIA_DEPOSIT_CONTRACT_ADDRESS.0),
            "7f02c3e3c98b133055b8b348b2ac625669ed295d"
        );
    }

    #[test]
    fn the_event_signature_is_the_deposit_events() {
        assert_eq!(
            HostCrypto.keccak256(b"DepositEvent(bytes,bytes,bytes,bytes,bytes)"),
            DEPOSIT_EVENT_SIGNATURE_HASH
        );
    }

    /// The ABI encoding of `DepositEvent(pubkey, withdrawal_credentials, amount, signature,
    /// index)` with each field's bytes set to its own value.
    fn event() -> Vec<u8> {
        let mut data = vec![0u8; DEPOSIT_EVENT_LENGTH];
        let mut word = |offset: usize, value: usize| {
            data[offset + 24..offset + 32].copy_from_slice(&(value as u64).to_be_bytes());
        };
        for (head, (offset, size)) in DEPOSIT_FIELDS.iter().enumerate() {
            word(32 * head, *offset);
            word(*offset, *size);
        }
        for (field, (offset, size)) in DEPOSIT_FIELDS.iter().enumerate() {
            data[offset + 32..offset + 32 + size].fill(0xa0 + field as u8);
        }
        data
    }

    #[test]
    fn a_deposit_event_gives_its_fields_in_order() {
        let deposit = extract_deposit_data(&event()).unwrap();
        let mut expected = Vec::new();
        for (field, size) in [48, 32, 8, 96, 8].iter().enumerate() {
            expected.extend(vec![0xa0 + field as u8; *size]);
        }
        assert_eq!(deposit.to_vec(), expected);
    }

    #[test]
    fn every_deviation_from_the_layout_is_refused() {
        let good = event();
        assert_eq!(extract_deposit_data(&good[..575]), None);
        assert_eq!(
            extract_deposit_data(&[good.clone(), vec![0]].concat()),
            None
        );
        // Each head offset and each length word, one at a time, and a high byte of a word
        // whose low bytes are right.
        let mut words: Vec<usize> = (0..5).map(|head| 32 * head).collect();
        words.extend(DEPOSIT_FIELDS.iter().map(|(offset, _)| *offset));
        for offset in words {
            let mut bad = good.clone();
            bad[offset + 31] ^= 1;
            assert_eq!(extract_deposit_data(&bad), None, "low byte at {offset}");
            let mut bad = good.clone();
            bad[offset] = 1;
            assert_eq!(extract_deposit_data(&bad), None, "high byte at {offset}");
        }
        // The padding after each field is not checked.
        let mut padded = good.clone();
        padded[575] = 0xff;
        assert!(extract_deposit_data(&padded).is_some());
    }

    #[test]
    fn deposits_come_from_the_chains_contract_and_event_only() {
        let data = event();
        let mut logs = Logs::new();
        logs.push(
            DEPOSIT_CONTRACT_ADDRESS,
            &[DEPOSIT_EVENT_SIGNATURE_HASH],
            &data,
        );
        // Another topic, no topic, another contract: none is a deposit, whatever its data.
        logs.push(DEPOSIT_CONTRACT_ADDRESS, &[B256([1; 32])], &[]);
        logs.push(DEPOSIT_CONTRACT_ADDRESS, &[], &[]);
        logs.push(
            SEPOLIA_DEPOSIT_CONTRACT_ADDRESS,
            &[DEPOSIT_EVENT_SIGNATURE_HASH],
            &[],
        );
        let mut mainnet = Deposits::new(1, 0, 0);
        mainnet.add(&logs);
        mainnet.add(&logs);
        let one = extract_deposit_data(&data).unwrap();
        assert_eq!(mainnet.requests(), Some(&[one, one].concat()[..]));
        // On Sepolia the mainnet contract's log is ignored and Sepolia's malformed one counts.
        let mut sepolia = Deposits::new(SEPOLIA_CHAIN_ID, 0, 0);
        sepolia.add(&logs);
        assert_eq!(sepolia.requests(), None);
    }

    #[test]
    fn the_deposit_buffer_is_sized_for_what_the_gas_limit_can_log() {
        assert_eq!(DEPOSIT_LOG_GAS, 5_358);
        let payload = 1_000 * DEPOSIT_DATA_SIZE;
        // A payload list within what 60,000,000 gas can log (11,198 deposits) sizes it.
        assert_eq!(
            Deposits::new(1, payload, 60_000_000).data.capacity(),
            payload
        );
        // A longer list than the gas limit can log does not.
        let capped = Deposits::new(1, payload, 10 * DEPOSIT_LOG_GAS + 1);
        assert_eq!(capped.data.capacity(), 10 * DEPOSIT_DATA_SIZE);
        assert_eq!(Deposits::new(1, payload, u64::MAX).data.capacity(), payload);
    }

    #[test]
    fn the_requests_hash_skips_empty_requests() {
        let crypto = HostCrypto;
        let mut none = RequestsHash::new();
        none.add(DEPOSIT_REQUEST_TYPE, &[], &crypto);
        assert_eq!(none.finish(&crypto), crypto.sha256(&[]));
        let mut two = RequestsHash::new();
        two.add(DEPOSIT_REQUEST_TYPE, &[1, 2], &crypto);
        two.add(WITHDRAWAL_REQUEST_TYPE, &[], &crypto);
        two.add(CONSOLIDATION_REQUEST_TYPE, &[3], &crypto);
        let expected =
            crypto.sha256(&[crypto.sha256(&[0x00, 1, 2]).0, crypto.sha256(&[0x02, 3]).0].concat());
        assert_eq!(two.finish(&crypto), expected);
    }
}
