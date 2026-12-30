use crate::H256;
use bytes::Bytes;
use ethereum_types::Address;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode, error::RLPDecodeError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::error;

use super::{Bytes48, Log, Receipt};
use crate::constants::DEPOSIT_TOPIC;
use crate::serde_utils;

pub type Bytes32 = [u8; 32];
pub type Bytes96 = [u8; 96];
const DEPOSIT_TYPE: u8 = 0x00;
const WITHDRAWAL_TYPE: u8 = 0x01;
const CONSOLIDATION_TYPE: u8 = 0x02;
// EIP-8282 builder deposit/exit request types, per EELS amsterdam `requests.py`
// (BUILDER_DEPOSIT_REQUEST_TYPE = 0x03, BUILDER_EXIT_REQUEST_TYPE = 0x04).
const BUILDER_DEPOSIT_TYPE: u8 = 0x03;
const BUILDER_EXIT_TYPE: u8 = 0x04;

#[derive(Clone, Debug)]
pub struct EncodedRequests(pub Bytes);

impl EncodedRequests {
    pub fn is_empty(&self) -> bool {
        self.0.len() <= 1
    }
}

impl<'de> Deserialize<'de> for EncodedRequests {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        serde_utils::data::deserialize(deserializer).map(EncodedRequests)
    }
}

impl Serialize for EncodedRequests {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serde_utils::bytes::serialize(&self.0, serializer)
    }
}

impl RLPEncode for EncodedRequests {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        self.0.encode(buf)
    }
}

impl RLPDecode for EncodedRequests {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (bytes, rest) = RLPDecode::decode_unfinished(rlp)?;
        Ok((EncodedRequests(bytes), rest))
    }
}

/// Whether `log` makes an EIP-6110 deposit request: the deposit contract can emit other events.
pub fn is_deposit_event(log: &Log, deposit_contract_address: Address) -> bool {
    log.address == deposit_contract_address && log.topics.first() == Some(&*DEPOSIT_TOPIC)
}

#[derive(Clone, Debug)]
pub enum Requests {
    Deposit(Vec<Deposit>),
    Withdrawal(Vec<u8>),
    Consolidation(Vec<u8>),
    BuilderDeposit(Vec<u8>),
    BuilderExit(Vec<u8>),
}

impl Requests {
    pub fn encode(&self) -> EncodedRequests {
        let bytes: Vec<u8> = match self {
            Requests::Deposit(deposits) => {
                let deposit_data = deposits.iter().flat_map(|d| d.to_summarized_byte_array());
                std::iter::once(DEPOSIT_TYPE).chain(deposit_data).collect()
            }
            Requests::Withdrawal(data) => std::iter::once(WITHDRAWAL_TYPE)
                .chain(data.iter().cloned())
                .collect(),
            Requests::Consolidation(data) => std::iter::once(CONSOLIDATION_TYPE)
                .chain(data.iter().cloned())
                .collect(),
            Requests::BuilderDeposit(data) => std::iter::once(BUILDER_DEPOSIT_TYPE)
                .chain(data.iter().cloned())
                .collect(),
            Requests::BuilderExit(data) => std::iter::once(BUILDER_EXIT_TYPE)
                .chain(data.iter().cloned())
                .collect(),
        };

        EncodedRequests(Bytes::from(bytes))
    }

    /// Returns None if any of the deposit requests couldn't be parsed
    pub fn from_deposit_receipts(
        deposit_contract_address: Address,
        receipts: &[Receipt],
    ) -> Option<Requests> {
        let mut deposits = vec![];

        for r in receipts {
            for log in &r.logs {
                if is_deposit_event(log, deposit_contract_address) {
                    deposits.push(Deposit::from_abi_byte_array(&log.data)?);
                }
            }
        }
        Some(Self::Deposit(deposits))
    }

    pub fn from_withdrawals_data(data: Vec<u8>) -> Requests {
        Requests::Withdrawal(data)
    }

    pub fn from_consolidation_data(data: Vec<u8>) -> Requests {
        Requests::Consolidation(data)
    }

    pub fn from_builder_deposit_data(data: Vec<u8>) -> Requests {
        Requests::BuilderDeposit(data)
    }

    pub fn from_builder_exit_data(data: Vec<u8>) -> Requests {
        Requests::BuilderExit(data)
    }
}

#[derive(Debug, Clone)]
pub struct Deposit {
    pub pub_key: Bytes48,
    pub withdrawal_credentials: Bytes32,
    pub amount: u64,
    pub signature: Bytes96,
    pub index: u64,
}

// Followed and ported implementation from:
// https://github.com/lightclient/go-ethereum/blob/5c4d46f3614d26654241849da7dfd46b95eed1c6/core/types/deposit.go#L61
impl Deposit {
    pub fn from_abi_byte_array(data: &[u8]) -> Option<Deposit> {
        if data.len() != 576 {
            error!("Wrong data length when parsing deposit.");
            return None;
        }

        // Encoding scheme:
        //
        // positional arguments -> 5 parameters with uint256 positional value for each -> 160b
        // pub_key: 32b of len + 48b padded to 64b
        // withdrawal_credentials: 32b of len + 32b
        // amount: 32b of len + 8b padded to 32b
        // signature: 32b of len + 96b
        // index: 32b of len + 8b padded to 32b
        //
        // -> Total len: 576 bytes

        const WORD: usize = 32;
        const U32_TAIL: usize = WORD - 4;

        const PUB_KEY_OFFSET: u32 = 160;
        const WITHDRAWAL_CREDENTIALS_OFFSET: u32 = 256;
        const AMOUNT_OFFSET: u32 = 320;
        const SIGNATURE_OFFSET: u32 = 384;
        const INDEX_OFFSET: u32 = 512;

        const OFFSETS: [u32; 5] = [
            PUB_KEY_OFFSET,
            WITHDRAWAL_CREDENTIALS_OFFSET,
            AMOUNT_OFFSET,
            SIGNATURE_OFFSET,
            INDEX_OFFSET,
        ];

        const PUB_KEY_SIZE: u32 = 48;
        const WITHDRAWAL_CREDENTIALS_SIZE: u32 = 32;
        const AMOUNT_SIZE: u32 = 8;
        const SIGNATURE_SIZE: u32 = 96;
        const INDEX_SIZE: u32 = 8;

        const SIZES: [u32; 5] = [
            PUB_KEY_SIZE,
            WITHDRAWAL_CREDENTIALS_SIZE,
            AMOUNT_SIZE,
            SIGNATURE_SIZE,
            INDEX_SIZE,
        ];

        // An offset or a size is a 32-byte big-endian word, so its high bytes count too.
        let word = |value: u32| {
            let mut word = [0u8; WORD];
            word[U32_TAIL..].copy_from_slice(&value.to_be_bytes());
            word
        };

        // Validate Offsets & Sizes (full 32-byte big-endian uint256 per EIP-6110)
        for (i, (expected_offset, expected_size)) in OFFSETS.into_iter().zip(SIZES).enumerate() {
            let offset = fixed_bytes::<WORD>(data, i * WORD)?;
            let size = fixed_bytes::<WORD>(data, expected_offset as usize)?;
            if offset != word(expected_offset) || size != word(expected_size) {
                return None;
            }
        }

        // Extract Data
        let pub_key: Bytes48 =
            fixed_bytes::<{ PUB_KEY_SIZE as usize }>(data, PUB_KEY_OFFSET as usize + WORD)?;
        let withdrawal_credentials: Bytes32 =
            fixed_bytes::<{ WITHDRAWAL_CREDENTIALS_SIZE as usize }>(
                data,
                WITHDRAWAL_CREDENTIALS_OFFSET as usize + WORD,
            )?;
        let amount: u64 = u64::from_le_bytes(fixed_bytes::<{ AMOUNT_SIZE as usize }>(
            data,
            AMOUNT_OFFSET as usize + WORD,
        )?);
        let signature: Bytes96 =
            fixed_bytes::<{ SIGNATURE_SIZE as usize }>(data, SIGNATURE_OFFSET as usize + WORD)?;
        let index: u64 = u64::from_le_bytes(fixed_bytes::<{ INDEX_SIZE as usize }>(
            data,
            INDEX_OFFSET as usize + WORD,
        )?);

        Some(Deposit {
            pub_key,
            withdrawal_credentials,
            amount,
            signature,
            index,
        })
    }

    pub fn to_summarized_byte_array(&self) -> [u8; 192] {
        let mut buffer = [0u8; 192];
        // pub_key + withdrawal_credentials + amount + signature + index
        let mut p = 0;
        buffer[p..48].clone_from_slice(&self.pub_key);
        p += 48;
        buffer[p..p + 32].clone_from_slice(&self.withdrawal_credentials);
        p += 32;
        buffer[p..p + 8].clone_from_slice(&self.amount.to_le_bytes());
        p += 8;
        buffer[p..p + 96].clone_from_slice(&self.signature);
        p += 96;
        buffer[p..p + 8].clone_from_slice(&self.index.to_le_bytes());

        buffer
    }
}

fn fixed_bytes<const N: usize>(data: &[u8], offset: usize) -> Option<[u8; N]> {
    data.get(offset..offset + N)?.try_into().ok()
}

// See https://github.com/ethereum/EIPs/blob/2a6b6965e64787815f7fffb9a4c27660d9683846/EIPS/eip-7685.md?plain=1#L62.
pub fn compute_requests_hash(requests: &[EncodedRequests]) -> H256 {
    let mut hasher = Sha256::new();
    for request in requests {
        let request_bytes = request.0.as_ref();
        if request_bytes.len() > 1 {
            hasher.update(Sha256::digest(request_bytes));
        }
    }
    H256::from_slice(&hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Log, TxType};

    const WORD: usize = 32;
    /// Offset, value and padded length of each field of a deposit event.
    const FIELDS: [(u64, &[u8], usize); 5] = [
        (160, &[0x11; 48], 64),
        (256, &[0x22; 32], 32),
        (320, &32_000_000_000u64.to_le_bytes(), 32),
        (384, &[0x33; 96], 96),
        (512, &7u64.to_le_bytes(), 32),
    ];

    /// The data of a deposit event in the layout of the Solidity ABI.
    fn deposit_event_data() -> Vec<u8> {
        let mut data = Vec::with_capacity(576);
        for (offset, _, _) in FIELDS {
            data.extend_from_slice(&[0; WORD - 8]);
            data.extend_from_slice(&offset.to_be_bytes());
        }
        for (_, value, padded_len) in FIELDS {
            data.extend_from_slice(&[0; WORD - 8]);
            data.extend_from_slice(&(value.len() as u64).to_be_bytes());
            data.extend_from_slice(value);
            data.resize(data.len() + padded_len - value.len(), 0);
        }
        data
    }

    #[test]
    fn deposit_event_in_the_abi_layout_is_parsed() {
        let data = deposit_event_data();
        assert_eq!(data.len(), 576);
        let deposit = Deposit::from_abi_byte_array(&data).expect("canonical layout");
        assert_eq!(deposit.pub_key, [0x11; 48]);
        assert_eq!(deposit.withdrawal_credentials, [0x22; 32]);
        assert_eq!(deposit.amount, 32_000_000_000);
        assert_eq!(deposit.signature, [0x33; 96]);
        assert_eq!(deposit.index, 7);
    }

    /// Every bit of every offset and size word counts, the high 28 bytes included: a set
    /// bit anywhere makes the word another number, and EIP-6110 makes the block invalid.
    #[test]
    fn deposit_event_with_any_bit_flipped_in_an_offset_or_size_word_is_rejected() {
        let canonical = deposit_event_data();
        for (field, (offset, _, _)) in FIELDS.into_iter().enumerate() {
            let offset_word = field * WORD;
            let size_word = usize::try_from(offset).expect("fits");
            for (what, start) in [("offset", offset_word), ("size", size_word)] {
                for bit in 0..WORD * 8 {
                    let mut data = canonical.clone();
                    data[start + bit / 8] ^= 0x80 >> (bit % 8);
                    assert!(
                        Deposit::from_abi_byte_array(&data).is_none(),
                        "field {field}: {what} word with bit {bit} flipped"
                    );
                }
            }
        }
    }

    fn canonical_deposit_abi(seed: u8) -> (Vec<u8>, [u8; 192]) {
        let mut data = vec![0u8; 576];
        let offsets: [u32; 5] = [160, 256, 320, 384, 512];
        let sizes: [u32; 5] = [48, 32, 8, 96, 8];
        for (i, (&off, &sz)) in offsets.iter().zip(sizes.iter()).enumerate() {
            data[i * 32 + 28..i * 32 + 32].copy_from_slice(&off.to_be_bytes());
            let o = off as usize;
            data[o + 28..o + 32].copy_from_slice(&sz.to_be_bytes());
        }
        let pub_key = [seed.wrapping_add(1); 48];
        let creds = [seed.wrapping_add(2); 32];
        let amount = 32_000_000_000u64 + u64::from(seed);
        let sig = [seed.wrapping_add(3); 96];
        let index = u64::from(seed);
        data[192..240].copy_from_slice(&pub_key);
        data[288..320].copy_from_slice(&creds);
        data[352..360].copy_from_slice(&amount.to_le_bytes());
        data[416..512].copy_from_slice(&sig);
        data[544..552].copy_from_slice(&index.to_le_bytes());

        let mut summary = [0u8; 192];
        summary[0..48].copy_from_slice(&pub_key);
        summary[48..80].copy_from_slice(&creds);
        summary[80..88].copy_from_slice(&amount.to_le_bytes());
        summary[88..184].copy_from_slice(&sig);
        summary[184..192].copy_from_slice(&index.to_le_bytes());
        (data, summary)
    }

    #[test]
    fn from_deposit_receipts_preserves_order_and_filters_address_and_topic() {
        let deposit_addr = Address::repeat_byte(0xdd);
        let other_addr = Address::repeat_byte(0xee);
        let (abi1, sum1) = canonical_deposit_abi(1);
        let (abi2, sum2) = canonical_deposit_abi(2);
        let (abi3, sum3) = canonical_deposit_abi(3);
        let receipt1 = Receipt::new(
            TxType::EIP1559,
            true,
            100_000,
            vec![
                // Wrong address -> ignored even with malformed data
                Log {
                    address: other_addr,
                    topics: vec![*DEPOSIT_TOPIC],
                    data: Bytes::from_static(b"bad"),
                },
                // Topicless log from deposit contract -> ignored
                Log {
                    address: deposit_addr,
                    topics: vec![],
                    data: Bytes::from_static(b"bad"),
                },
                // Wrong topics[0] even when DEPOSIT_TOPIC appears in topics[1] -> ignored
                Log {
                    address: deposit_addr,
                    topics: vec![H256::repeat_byte(0x11), *DEPOSIT_TOPIC],
                    data: Bytes::from_static(b"bad"),
                },
                // Valid deposit #1
                Log {
                    address: deposit_addr,
                    topics: vec![*DEPOSIT_TOPIC],
                    data: Bytes::from(abi1.clone()),
                },
                // Valid deposit #2
                Log {
                    address: deposit_addr,
                    topics: vec![*DEPOSIT_TOPIC],
                    data: Bytes::from(abi2),
                },
            ],
        );
        let receipt2 = Receipt::new(
            TxType::Legacy,
            true,
            160_000,
            vec![
                // Valid deposit #3 in a subsequent receipt (cross-receipt ordering per EIP-6110)
                Log {
                    address: deposit_addr,
                    topics: vec![*DEPOSIT_TOPIC],
                    data: Bytes::from(abi3),
                },
            ],
        );
        let reqs = Requests::from_deposit_receipts(deposit_addr, &[receipt1.clone(), receipt2])
            .unwrap_or_else(|| panic!("valid cross-receipt deposits must parse"));
        let encoded = reqs.encode();
        let mut expected = vec![DEPOSIT_TYPE];
        expected.extend_from_slice(&sum1);
        expected.extend_from_slice(&sum2);
        expected.extend_from_slice(&sum3);
        assert_eq!(encoded.0.as_ref(), expected.as_slice());

        // All-or-nothing rejection: a malformed matching deposit following a valid deposit in a
        // later receipt MUST cause the entire block's deposit extraction to return `None`.
        let mut bad_abi = abi1;
        bad_abi[0] = 0x01; // corrupt upper byte of first 32-byte offset word
        let bad_receipt = Receipt::new(
            TxType::EIP1559,
            true,
            210_000,
            vec![Log {
                address: deposit_addr,
                topics: vec![*DEPOSIT_TOPIC],
                data: Bytes::from(bad_abi),
            }],
        );
        assert!(
            Requests::from_deposit_receipts(deposit_addr, &[receipt1, bad_receipt]).is_none(),
            "mixed valid + malformed matching deposit logs must fail closed"
        );
    }
}
