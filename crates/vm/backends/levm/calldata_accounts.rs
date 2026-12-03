//! Accounts that a block's transactions name in their calldata, found without running them.
//!
//! The ABI encodes an `address` argument as a 32-byte word: twelve zero bytes, then the
//! twenty address bytes. Reading those words gives the block warmer accounts to fetch
//! before any transaction has run far enough to ask for them.
//!
//! On mainnet calldata most such words name accounts that execution never loads, and
//! nearly all of those come from transactions that name many addresses at once (token
//! airdrops, which write the recipients' balances in the token's storage and never load
//! the recipients' accounts). A transaction that names more than
//! [`MAX_ACCOUNTS_PER_TX`] distinct accounts is therefore skipped as a whole, which also
//! means that stuffing calldata with addresses buys no reads at all.

use ethrex_common::types::{Transaction, TxKind};
use ethrex_common::{Address, seeded_hash::SeededHashSet};

/// Calldata shorter than this is not scanned: a selector and eight argument words.
pub(crate) const MIN_SCANNED_CALLDATA_BYTES: usize = 4 + 8 * 32;

/// A transaction naming more distinct accounts than this contributes none.
pub(crate) const MAX_ACCOUNTS_PER_TX: usize = 32;

/// At most this many accounts are taken from one block, in block order.
pub(crate) const MAX_ACCOUNTS_PER_BLOCK: usize = 512;

/// At most this many calldata bytes are scanned per block. A transaction that does not
/// fit in what is left is skipped; smaller ones after it are still scanned.
pub(crate) const MAX_SCANNED_BYTES_PER_BLOCK: usize = 1 << 20;

/// Bytes before the first argument word: the function selector.
const SELECTOR_BYTES: usize = 4;

/// The address `word` holds if it reads as an ABI-encoded address: twelve zero bytes, then
/// twenty bytes whose first four are not all zero.
///
/// The second condition rejects every value below 2^128, which covers the integers that
/// share the encoding's zero padding: token amounts, prices, timestamps, counters, offsets,
/// lengths, and precompile and system addresses. It also rejects the few contracts deployed
/// at addresses mined for four or more leading zero bytes. On mainnet calldata the lower
/// bound of 2^96 found no more accounts that execution loaded and a third more that it did
/// not, because its extra false positives pushed transactions over [`MAX_ACCOUNTS_PER_TX`].
fn word_address(word: &[u8; 32]) -> Option<Address> {
    let (padding, address) = word.split_first_chunk::<12>()?;
    let (high, _) = address.split_first_chunk::<4>()?;
    if *padding != [0; 12] || *high == [0; 4] {
        return None;
    }
    let address: [u8; 20] = address.try_into().ok()?;
    Some(Address::from(address))
}

/// The distinct accounts named by the argument words of `calldata`, in order of first
/// appearance, or `None` if there are more than `limit`. Scanning stops at the first
/// account over the limit.
pub(crate) fn named_accounts(calldata: &[u8], limit: usize) -> Option<Vec<Address>> {
    let mut found: Vec<Address> = Vec::new();
    let arguments = calldata.get(SELECTOR_BYTES..).unwrap_or_default();
    for word in arguments.chunks_exact(32) {
        let Some(address) = word.try_into().ok().and_then(word_address) else {
            continue;
        };
        // Linear search: `found` never holds more than `limit` entries, a few dozen.
        if found.contains(&address) {
            continue;
        }
        if found.len() == limit {
            return None;
        }
        found.push(address);
    }
    Some(found)
}

/// Accounts named in the calldata of the block's transactions, in block order, for warming
/// ahead of execution. Skips contract creations, calldata shorter than
/// [`MIN_SCANNED_CALLDATA_BYTES`], each transaction's own sender and recipient (they are
/// read first anyway), and transactions naming more than [`MAX_ACCOUNTS_PER_TX`] accounts.
/// Stops at [`MAX_ACCOUNTS_PER_BLOCK`] accounts or when `should_stop` returns true, which is
/// checked before each scanned transaction.
pub(crate) fn block_calldata_accounts(
    txs_with_sender: &[(&Transaction, Address)],
    should_stop: &dyn Fn() -> bool,
) -> Vec<Address> {
    let mut accounts = Vec::new();
    // Seeded: transactions choose the keys.
    let mut seen: SeededHashSet<Address> = Default::default();
    let mut scan_budget = MAX_SCANNED_BYTES_PER_BLOCK;
    for (tx, sender) in txs_with_sender {
        let TxKind::Call(to) = tx.to() else {
            continue;
        };
        let calldata = tx.data();
        if calldata.len() < MIN_SCANNED_CALLDATA_BYTES {
            continue;
        }
        let Some(budget_left) = scan_budget.checked_sub(calldata.len()) else {
            continue;
        };
        if should_stop() {
            break;
        }
        scan_budget = budget_left;
        let Some(named) = named_accounts(calldata, MAX_ACCOUNTS_PER_TX) else {
            continue;
        };
        for address in named {
            if address == to || address == *sender || !seen.insert(address) {
                continue;
            }
            accounts.push(address);
            if accounts.len() == MAX_ACCOUNTS_PER_BLOCK {
                return accounts;
            }
        }
    }
    accounts
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use ethrex_common::types::EIP1559Transaction;
    use ethrex_common::{H160, U256};

    fn word_of(value: U256) -> [u8; 32] {
        value.to_big_endian()
    }

    fn address_word(address: Address) -> [u8; 32] {
        let mut word = [0u8; 32];
        word[12..].copy_from_slice(address.as_bytes());
        word
    }

    /// A selector followed by `words`.
    fn calldata(words: &[[u8; 32]]) -> Vec<u8> {
        let mut data = vec![0xa9, 0x05, 0x9c, 0xbb];
        for word in words {
            data.extend_from_slice(word);
        }
        data
    }

    /// An address with every byte set, unlike any small integer.
    fn account(n: u8) -> Address {
        H160([0x80 | n; 20])
    }

    /// A distinct address for every `n`, with its high bytes set.
    fn numbered(n: usize) -> Address {
        let mut bytes = [0x80; 20];
        bytes[12..].copy_from_slice(&(n as u64).to_be_bytes());
        H160(bytes)
    }

    fn call(to: Address, data: Vec<u8>) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            to: TxKind::Call(to),
            data: Bytes::from(data),
            ..Default::default()
        })
    }

    /// Calldata long enough to be scanned, naming `accounts` and padded with zero words.
    fn scanned_calldata(accounts: &[Address]) -> Vec<u8> {
        let mut words: Vec<[u8; 32]> = accounts.iter().copied().map(address_word).collect();
        while 4 + 32 * words.len() < MIN_SCANNED_CALLDATA_BYTES {
            words.push([0; 32]);
        }
        calldata(&words)
    }

    fn hex_address(text: &str) -> Address {
        let bytes: [u8; 20] = hex::decode(text).unwrap().try_into().unwrap();
        H160(bytes)
    }

    #[test]
    fn random_looking_address_word_is_an_address() {
        let address = hex_address("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
        assert_eq!(word_address(&address_word(address)), Some(address));
    }

    #[test]
    fn values_below_2_pow_128_are_not_addresses() {
        let ten = U256::from(10);
        for value in [
            U256::zero(),
            U256::one(),
            U256::from(0x11),             // precompile
            U256::from(0x100),            // precompile past the first range
            U256::from(0xffff),           // small counter or flag
            U256::from(1_800_000_000u64), // timestamp or deadline
            ten.pow(U256::from(18)),      // one token with 18 decimals
            ten.pow(U256::from(30)),      // a trillion such tokens
            U256::one() << 96,            // a price of one in 64.96 fixed point
            (U256::one() << 128) - 1,
        ] {
            assert_eq!(word_address(&word_of(value)), None, "{value:#x}");
        }
    }

    #[test]
    fn value_2_pow_128_is_the_smallest_address() {
        let word = word_of(U256::one() << 128);
        assert_eq!(
            word_address(&word),
            Some(hex_address("0000000100000000000000000000000000000000"))
        );
    }

    #[test]
    fn addresses_with_up_to_three_leading_zero_bytes_are_kept() {
        for text in [
            "a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48", // none
            "000f3df6d732807ef1319fb7b8bb8522d0beac02", // one
            "0000f90827f1c53a10cb7a02335b175320002935", // two
            "000000ff00112233445566778899aabbccddeeff", // three
        ] {
            let address = hex_address(text);
            assert_eq!(
                word_address(&address_word(address)),
                Some(address),
                "{text}"
            );
        }
    }

    #[test]
    fn addresses_with_four_or_more_leading_zero_bytes_are_not_kept() {
        for text in [
            "00000000219ab540356cbb839cbe05303d7705fa", // four
            "000000000022d473030f116ddee9f6b43ac78ba3", // five
            "0000000000000068f116a894984e2db1123eb395", // seven
        ] {
            assert_eq!(
                word_address(&address_word(hex_address(text))),
                None,
                "{text}"
            );
        }
    }

    #[test]
    fn words_with_nonzero_padding_are_not_addresses() {
        assert_eq!(word_address(&[0xff; 32]), None);
        let mut word = address_word(account(1));
        word[11] = 1;
        assert_eq!(word_address(&word), None);
        word[11] = 0;
        word[0] = 1;
        assert_eq!(word_address(&word), None);
    }

    /// Integers of at least 2^128 that fit in 160 bits read as addresses. These are the
    /// false positives the rule accepts; each costs one read of an absent account.
    #[test]
    fn large_uint160_values_read_as_addresses() {
        let max_uint160 = (U256::one() << 160) - 1;
        let max_sqrt_ratio_minus_one =
            U256::from_dec_str("1461446703485210103287273052203988822378723970341").unwrap();
        let ten_pow_40 = U256::from(10).pow(U256::from(40));
        for value in [max_uint160, max_sqrt_ratio_minus_one, ten_pow_40] {
            assert!(word_address(&word_of(value)).is_some(), "{value:#x}");
        }
    }

    #[test]
    fn only_whole_words_after_the_selector_are_scanned() {
        let address = account(1);
        // Starting inside the selector.
        let mut data = address_word(address).to_vec();
        data.extend_from_slice(&[0; 64]);
        assert_eq!(named_accounts(&data, 8), Some(vec![]));
        // Starting one byte before a word boundary, so an address byte lands in the padding.
        let mut data = calldata(&[[0; 32]]);
        data.pop();
        data.extend_from_slice(&address_word(address));
        data.push(0);
        assert_eq!(named_accounts(&data, 8), Some(vec![]));
        // A trailing partial word is ignored.
        let mut data = calldata(&[address_word(address)]);
        data.extend_from_slice(&address_word(account(2))[..31]);
        assert_eq!(named_accounts(&data, 8), Some(vec![address]));
    }

    #[test]
    fn empty_short_and_unaligned_calldata_name_nothing() {
        for len in [0, 1, 3, 4, 5, 35, 36, 37, 67] {
            assert_eq!(named_accounts(&vec![0u8; len], 8), Some(vec![]), "{len}");
            assert_eq!(named_accounts(&vec![0xffu8; len], 8), Some(vec![]), "{len}");
        }
    }

    #[test]
    fn repeated_accounts_count_once() {
        let words = [
            address_word(account(1)),
            address_word(account(2)),
            address_word(account(1)),
            address_word(account(2)),
        ];
        assert_eq!(
            named_accounts(&calldata(&words), 2),
            Some(vec![account(1), account(2)])
        );
    }

    #[test]
    fn limit_accounts_are_kept_and_one_more_drops_them_all() {
        let mut words: Vec<[u8; 32]> = (0..5).map(|n| address_word(account(n))).collect();
        assert_eq!(
            named_accounts(&calldata(&words), 5),
            Some((0..5).map(account).collect())
        );
        words.push(address_word(account(5)));
        assert_eq!(named_accounts(&calldata(&words), 5), None);
    }

    #[test]
    fn large_calldata_without_addresses_names_nothing() {
        let data = vec![0u8; MAX_SCANNED_BYTES_PER_BLOCK * 4];
        assert_eq!(named_accounts(&data, MAX_ACCOUNTS_PER_TX), Some(vec![]));
    }

    #[test]
    fn block_scan_skips_creations_short_calldata_and_known_accounts() {
        let sender = account(10);
        let to = account(11);
        let creation = Transaction::EIP1559Transaction(EIP1559Transaction {
            to: TxKind::Create,
            data: Bytes::from(scanned_calldata(&[account(1)])),
            ..Default::default()
        });
        let short = call(to, calldata(&[address_word(account(2))]));
        let named_known = call(to, scanned_calldata(&[sender, to, account(3)]));
        let txs = [
            (&creation, sender),
            (&short, sender),
            (&named_known, sender),
        ];
        assert_eq!(block_calldata_accounts(&txs, &|| false), vec![account(3)]);
    }

    #[test]
    fn block_scan_skips_transactions_naming_too_many_accounts() {
        let too_many: Vec<Address> = (0..=MAX_ACCOUNTS_PER_TX).map(numbered).collect();
        let stuffed = call(account(11), scanned_calldata(&too_many));
        let normal = call(account(11), scanned_calldata(&[account(1)]));
        let txs = [(&stuffed, account(10)), (&normal, account(10))];
        assert_eq!(block_calldata_accounts(&txs, &|| false), vec![account(1)]);
    }

    #[test]
    fn block_scan_stops_at_the_block_cap() {
        let per_tx = MAX_ACCOUNTS_PER_TX;
        let tx_count = MAX_ACCOUNTS_PER_BLOCK / per_tx + 2;
        let txs: Vec<Transaction> = (0..tx_count)
            .map(|t| {
                let accounts: Vec<Address> =
                    (0..per_tx).map(|n| numbered(t * per_tx + n)).collect();
                call(account(11), scanned_calldata(&accounts))
            })
            .collect();
        let with_sender: Vec<(&Transaction, Address)> =
            txs.iter().map(|tx| (tx, account(10))).collect();
        let accounts = block_calldata_accounts(&with_sender, &|| false);
        assert_eq!(accounts.len(), MAX_ACCOUNTS_PER_BLOCK);
        let distinct: std::collections::HashSet<_> = accounts.iter().collect();
        assert_eq!(distinct.len(), MAX_ACCOUNTS_PER_BLOCK);
    }

    #[test]
    fn block_scan_respects_the_scanned_bytes_budget() {
        // Too large to fit the budget: skipped, and the smaller one after it still scanned.
        let mut oversized = scanned_calldata(&[account(1)]);
        oversized.resize(MAX_SCANNED_BYTES_PER_BLOCK + 1, 0);
        let oversized = call(account(11), oversized);
        let normal = call(account(11), scanned_calldata(&[account(2)]));
        let txs = [(&oversized, account(10)), (&normal, account(10))];
        assert_eq!(block_calldata_accounts(&txs, &|| false), vec![account(2)]);

        // Two transactions that together exceed it: the second is not scanned.
        let mut half = scanned_calldata(&[account(3)]);
        half.resize(MAX_SCANNED_BYTES_PER_BLOCK / 2 + 1, 0);
        let first = call(account(11), half.clone());
        half[4 + 12..4 + 32].copy_from_slice(account(4).as_bytes());
        let second = call(account(11), half);
        let txs = [(&first, account(10)), (&second, account(10))];
        assert_eq!(block_calldata_accounts(&txs, &|| false), vec![account(3)]);
    }

    #[test]
    fn block_scan_stops_when_cancelled() {
        let tx = call(account(11), scanned_calldata(&[account(1)]));
        let txs = [(&tx, account(10)), (&tx, account(10))];
        assert!(block_calldata_accounts(&txs, &|| true).is_empty());
        let calls = std::cell::Cell::new(0);
        let stop_after_first = || {
            calls.set(calls.get() + 1);
            calls.get() > 1
        };
        let other = call(account(11), scanned_calldata(&[account(2)]));
        let txs = [(&tx, account(10)), (&other, account(10))];
        assert_eq!(
            block_calldata_accounts(&txs, &stop_after_first),
            vec![account(1)]
        );
    }
}
