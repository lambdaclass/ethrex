//! Receipts and log blooms (`fork.py:make_receipt`, `blocks.py:encode_receipt`, `bloom.py`).

use alloc::vec::Vec;

use crypto::Crypto;
use evm::logs::Logs;
use primitives::rlp;

pub const BLOOM_SIZE: usize = 256;

pub type Bloom = [u8; BLOOM_SIZE];

/// `add_to_bloom`: the three bits the first three byte pairs of `keccak256(item)` select,
/// each pair's low 11 bits counted from the bloom's last bit.
pub fn add_to_bloom<C: Crypto>(bloom: &mut Bloom, item: &[u8], crypto: &C) {
    set_bits(bloom, &bloom_bits(item, crypto));
}

/// The byte and the bit in it of each of the three bits [`add_to_bloom`] sets for `item`.
fn bloom_bits<C: Crypto>(item: &[u8], crypto: &C) -> [(usize, u8); 3] {
    let hash = crypto.keccak256(item);
    let mut bits = [(0, 0); 3];
    for (out, pair) in bits.iter_mut().zip(hash.0.as_chunks::<2>().0) {
        let bit_index = 0x07ff - usize::from(u16::from_be_bytes(*pair) & 0x07ff);
        *out = (bit_index / 8, 1 << (7 - bit_index % 8));
    }
    bits
}

fn set_bits(bloom: &mut Bloom, bits: &[(usize, u8); 3]) {
    for &(index, bit) in bits {
        if let Some(byte) = bloom.get_mut(index) {
            *byte |= bit;
        }
    }
}

/// `logs_bloom(logs)`: every log's address and topics.
pub fn logs_bloom<C: Crypto>(logs: &Logs, crypto: &C) -> Bloom {
    logs_bloom_into(logs, &mut [0; BLOOM_SIZE], crypto)
}

/// [`logs_bloom`] with each bit also set in `block`, the block's `logs_bloom(block_logs)`: a
/// log sets the same bits in its receipt's bloom and in the block's, so the block's is the
/// union of the receipts', built here at the cost of the logs' own bits rather than a pass
/// over 256 bytes for every receipt, logs or none.
pub fn logs_bloom_into<C: Crypto>(logs: &Logs, block: &mut Bloom, crypto: &C) -> Bloom {
    let mut bloom = [0u8; BLOOM_SIZE];
    for log in logs.iter() {
        let topics = log.topics.iter().map(|topic| &topic.0[..]);
        for item in core::iter::once(&log.address.0[..]).chain(topics) {
            let bits = bloom_bits(item, crypto);
            set_bits(&mut bloom, &bits);
            set_bits(block, &bits);
        }
    }
    bloom
}

/// `encode_receipt(tx, make_receipt(tx, error, cumulative_gas_used, logs))` into `out`
/// (cleared first): `type ‖ rlp(receipt)` for a typed transaction, `rlp(receipt)` for a legacy
/// one (`type_byte` `None`), the receipt `[succeeded, cumulative_gas_used, bloom, logs]` with
/// `succeeded` as `0x01` or the empty string. `out` keeps its memory for the next receipt and
/// grows by doubling, so a block spends at most about four times its largest receipt on it.
pub fn encode_receipt(
    out: &mut Vec<u8>,
    type_byte: Option<u8>,
    succeeded: bool,
    cumulative_gas_used: u64,
    bloom: &Bloom,
    logs: &Logs,
) {
    let status: &[u8] = if succeeded { &[0x01] } else { &[] };
    let payload = rlp::bytes_len(status)
        + rlp::u64_len(cumulative_gas_used)
        + rlp::bytes_len(bloom)
        + logs.encoded_len();
    out.clear();
    out.reserve(usize::from(type_byte.is_some()) + rlp::list_len(payload));
    if let Some(type_byte) = type_byte {
        out.push(type_byte);
    }
    rlp::write_list_header(out, payload);
    rlp::write_bytes(out, status);
    rlp::write_u64(out, cumulative_gas_used);
    rlp::write_bytes(out, bloom);
    logs.encode(out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crypto::HostCrypto;
    use primitives::{Address, B256, hex};

    /// One log: address 0x00..01, topics 0x00..02 and 0x00..03, data `ff`.
    fn spec_log() -> Logs {
        let word = |last: u8| {
            let mut word = [0u8; 32];
            word[31] = last;
            B256(word)
        };
        let mut address = [0u8; 20];
        address[19] = 1;
        let mut logs = Logs::new();
        logs.push(Address(address), &[word(2), word(3)], &[0xff]);
        logs
    }

    /// `bloom.py:logs_bloom((log,))`, computed with execution-specs.
    const SPEC_BLOOM: &str = concat!(
        "0400000000000000000000000000000000000000000000000000000000000000",
        "0000000000000000000000000000000000000000020000000002000000000000",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0000000000000000000000000000000000000100000000000000000000000000",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0000000000000000000001000000000000000000008000000000000000004000",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0000000000000000000000000000000100000000008000000000000000000000",
    );

    #[test]
    fn a_log_sets_the_spec_bits() {
        let bloom = logs_bloom(&spec_log(), &HostCrypto);
        assert_eq!(hex::encode(&bloom), SPEC_BLOOM);
        assert_eq!(logs_bloom(&Logs::new(), &HostCrypto), [0u8; BLOOM_SIZE]);
    }

    #[test]
    fn the_union_of_receipt_blooms_is_the_bloom_of_all_logs() {
        let mut first = Logs::new();
        first.push(Address([1; 20]), &[B256([2; 32])], &[]);
        let mut second = Logs::new();
        second.push(Address([3; 20]), &[B256([4; 32]), B256([5; 32])], &[1]);
        let mut both = Logs::new();
        both.push(Address([1; 20]), &[B256([2; 32])], &[]);
        both.push(Address([3; 20]), &[B256([4; 32]), B256([5; 32])], &[1]);
        let mut union = logs_bloom(&first, &HostCrypto);
        for (byte, other) in union.iter_mut().zip(logs_bloom(&second, &HostCrypto)) {
            *byte |= other;
        }
        assert_eq!(union, logs_bloom(&both, &HostCrypto));
    }

    /// A receipt's bloom from [`logs_bloom_into`] is its [`logs_bloom`], and the block's bloom it
    /// adds to ends as the bloom of all the receipts' logs; a receipt without logs leaves it.
    #[test]
    fn receipt_blooms_add_up_to_the_bloom_of_all_logs() {
        let mut first = Logs::new();
        first.push(Address([1; 20]), &[B256([2; 32])], &[]);
        let mut second = Logs::new();
        second.push(Address([3; 20]), &[B256([4; 32]), B256([5; 32])], &[1]);
        second.push(Address([6; 20]), &[], &[]);
        let mut all = Logs::new();
        all.push(Address([1; 20]), &[B256([2; 32])], &[]);
        all.push(Address([3; 20]), &[B256([4; 32]), B256([5; 32])], &[1]);
        all.push(Address([6; 20]), &[], &[]);
        let mut block = [0u8; BLOOM_SIZE];
        for logs in [&first, &Logs::new(), &second] {
            let receipt = logs_bloom_into(logs, &mut block, &HostCrypto);
            assert_eq!(receipt, logs_bloom(logs, &HostCrypto));
        }
        assert_eq!(block, logs_bloom(&all, &HostCrypto));
        assert_ne!(block, [0u8; BLOOM_SIZE]);
        let before = block;
        assert_eq!(
            logs_bloom_into(&Logs::new(), &mut block, &HostCrypto),
            [0u8; BLOOM_SIZE]
        );
        assert_eq!(block, before);
    }

    #[test]
    fn receipts_encode_as_the_spec_encodes_them() {
        let bloom = [0u8; BLOOM_SIZE];
        let mut out = vec![0xee];
        // [0x01, 21000, bloom, []]: 1 + 3 + 259 + 1 = 264 payload bytes.
        encode_receipt(&mut out, None, true, 21_000, &bloom, &Logs::new());
        let mut expected = hex::decode("f9010801825208b90100").unwrap();
        expected.extend([0u8; 256]);
        expected.push(0xc0);
        assert_eq!(out, expected);
        // A failed typed transaction: the type, then an empty status string.
        encode_receipt(&mut out, Some(2), false, 0, &bloom, &Logs::new());
        let mut expected = hex::decode("02f901068080b90100").unwrap();
        expected.extend([0u8; 256]);
        expected.push(0xc0);
        assert_eq!(out, expected);
        // `rlp.encode(Receipt(True, Uint(21000), logs_bloom((log,)), (log,)))` from the spec,
        // and the same after the type byte of a set-code transaction.
        let logs = spec_log();
        let bloom = logs_bloom(&logs, &HostCrypto);
        encode_receipt(&mut out, None, true, 21_000, &bloom, &logs);
        assert_eq!(hex::encode(&out), SPEC_RECEIPT);
        encode_receipt(&mut out, Some(4), true, 21_000, &bloom, &logs);
        assert_eq!(hex::encode(&out), format!("04{SPEC_RECEIPT}"));
    }

    const SPEC_RECEIPT: &str = concat!(
        "f9016601825208b9010004000000000000000000000000000000000000000000",
        "0000000000000000000000000000000000000000000000000000000000000200",
        "0000000200000000000000000000000000000000000000000000000000000000",
        "0000000000000000000000000000000000000000000000000000000001000000",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0000000000000000000000000000000000000000010000000000000000000080",
        "0000000000000000400000000000000000000000000000000000000000000000",
        "0000000000000000000000000000000000000000000000000001000000000080",
        "00000000000000000000f85df85b940000000000000000000000000000000000",
        "000001f842a00000000000000000000000000000000000000000000000000000",
        "000000000002a000000000000000000000000000000000000000000000000000",
        "0000000000000381ff",
    );
}
