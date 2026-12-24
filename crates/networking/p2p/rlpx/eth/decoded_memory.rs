//! How much memory the transactions of a message take once decoded, worked out from their
//! encoding. An empty signature of a frame transaction is encoded in 5 bytes and takes 88, so a
//! 16 MiB message of them would take 281 MiB: a message is measured before any of its
//! transactions is decoded.
//!
//! What is measured is the transactions and the lists they hold: frames, signatures,
//! authorizations, access lists and blob hashes. Their bytes and the storage keys of their access
//! lists are not: they take at most a few times what they do in the message.
//!
//! The balance diffs of an L2 batch are measured in the same way, in `rlpx::l2::messages`.

use ethrex_common::{
    Address, H256,
    constants::MAX_RLP_BLOCK_SIZE,
    types::{AuthorizationTuple, EnvelopeTxType, Frame, FrameSignature, P2PTransaction},
};
use ethrex_rlp::{
    decode::{decode_rlp_item, get_item_with_prefix},
    error::RLPDecodeError,
    structs::MAX_RESERVED_MEMORY,
};

/// Most memory the transactions of one message may take. The transactions of a pool verify within
/// 100,000 gas and an empty signature costs 100, so gossip stays far from it.
pub const MAX_TRANSACTIONS_MEMORY: usize = 64 * 1024 * 1024;

/// Most memory the transactions of one block may take, above what a block at the EIP-7934 size
/// limit does if it is all empty signatures. EIP-8141 prices signatures but does not limit them:
/// 70 million gas of them, at 100 each, already go past [`MAX_TRANSACTIONS_MEMORY`], and a node
/// that refused a valid block could not sync past it.
pub const MAX_BLOCK_TRANSACTIONS_MEMORY: usize = 160 * 1024 * 1024;
#[allow(clippy::as_conversions)]
const _: () =
    assert!(MAX_BLOCK_TRANSACTIONS_MEMORY > MAX_RLP_BLOCK_SIZE as usize / 5 * FRAME_LIST_ITEM);
// The lists of a frame transaction that is accepted are reserved at once, not moved as they grow.
const _: () = assert!(MAX_BLOCK_TRANSACTIONS_MEMORY <= MAX_RESERVED_MEMORY);

/// Memory of an item of the lists of a frame transaction, the largest of them.
const FRAME_LIST_ITEM: usize = size_of::<Frame>();
const _: () = assert!(FRAME_LIST_ITEM >= size_of::<FrameSignature>());
const _: () = assert!(FRAME_LIST_ITEM >= size_of::<H256>());

/// Memory of an item of the lists of any other transaction, the largest of them.
const LIST_ITEM: usize = size_of::<AuthorizationTuple>();
const _: () = assert!(LIST_ITEM >= size_of::<(Address, Vec<H256>)>());
const _: () = assert!(LIST_ITEM >= size_of::<H256>());

/// [`transactions_memory`] of `list`, or an error if it is over `max_memory`.
pub(crate) fn check_transactions_memory(
    list: &[u8],
    max_memory: usize,
) -> Result<usize, RLPDecodeError> {
    check_memory("transactions", transactions_memory(list), max_memory)
}

/// `memory`, which `what` takes once decoded, or an error if it is over `max_memory`.
pub(crate) fn check_memory(
    what: &str,
    memory: usize,
    max_memory: usize,
) -> Result<usize, RLPDecodeError> {
    if memory > max_memory {
        return Err(RLPDecodeError::Custom(format!(
            "{what} take {memory} bytes once decoded, over the maximum of {max_memory}"
        )));
    }
    Ok(memory)
}

/// Memory the encoded list of transactions `list` takes once decoded, up to its first malformed
/// item, where decoding it stops as well.
pub(crate) fn transactions_memory(list: &[u8]) -> usize {
    let mut count = 0usize;
    let mut lists = 0usize;
    for transaction in items(list) {
        count = count.saturating_add(1);
        lists = lists.saturating_add(lists_memory(transaction));
    }
    grown_list_memory(count, size_of::<P2PTransaction>()).saturating_add(lists)
}

/// Memory the lists of the encoded transaction `transaction` take once decoded.
fn lists_memory(transaction: &[u8]) -> usize {
    // A legacy transaction is a list, and holds none.
    let Ok((false, envelope, _)) = decode_rlp_item(transaction) else {
        return 0;
    };
    let Some((tx_type, fields)) = envelope.split_first() else {
        return 0;
    };
    let Ok(tx_type) = EnvelopeTxType::from_type_byte(*tx_type) else {
        return 0;
    };
    // Next to its blobs, which take what they do in the message, a blob transaction is the first
    // field of the envelope. The first field of any transaction on its own is not a list.
    let fields = items(fields)
        .next()
        .filter(|first| matches!(decode_rlp_item(first), Ok((true, _, _))))
        .unwrap_or(fields);
    let lengths = items(fields).map(|field| items(field).count());
    match tx_type {
        // Counted before they are decoded, so there is no room for more than they are.
        EnvelopeTxType::Frame => lengths
            .fold(0, usize::saturating_add)
            .saturating_mul(FRAME_LIST_ITEM),
        EnvelopeTxType::EIP2930
        | EnvelopeTxType::EIP1559
        | EnvelopeTxType::EIP4844
        | EnvelopeTxType::EIP7702
        | EnvelopeTxType::FeeToken
        | EnvelopeTxType::Privileged => lengths
            .map(|length| grown_list_memory(length, LIST_ITEM))
            .fold(0, usize::saturating_add),
    }
}

/// Memory of a list of `length` items of `item` bytes that grows as they are decoded: a `Vec` has
/// room for 4 items first, and then for twice as many each time it is full.
pub(crate) fn grown_list_memory(length: usize, item: usize) -> usize {
    match length {
        0 => 0,
        _ => length.next_power_of_two().max(4).saturating_mul(item),
    }
}

/// The encoded items of `list`, up to the first malformed one. None if it is not a list.
pub(crate) fn items(list: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = match decode_rlp_item(list) {
        Ok((true, payload, _)) => payload,
        _ => &[],
    };
    std::iter::from_fn(move || {
        let (item, next) = get_item_with_prefix(rest).ok()?;
        rest = next;
        Some(item)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rlpx::{
        eth::{
            blocks::BlockBodies,
            eth72::transactions::PooledTransactions72,
            transactions::{PooledTransactions, Transactions},
        },
        message::RLPxMessage,
        utils::{
            snappy_compress,
            test_rlp::{list, list_of, message},
        },
    };
    use bytes::Bytes;
    use ethrex_common::types::Transaction;
    use ethrex_rlp::encode::RLPEncode;

    const EMPTY_SIGNATURE: &[u8] = &[0xc4, 0x80, 0x80, 0x80, 0x80];
    const EMPTY_FRAME: &[u8] = &[0xc6, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80];
    /// An item none of the lists of a transaction accept. At the end of a list, it tells a list
    /// refused before its items are decoded from one refused after.
    const NOT_AN_ITEM: &[u8] = &[0x01];
    /// Signatures the 2^24 gas a transaction may use (EIP-7825) pay for.
    const MAX_SIGNATURES: usize = 167_000;

    /// A transaction as a message carries it: a string of its type and the list of `fields`.
    fn transaction(tx_type: u8, fields: &[&[u8]]) -> Vec<u8> {
        Bytes::from([&[tx_type], list(fields).as_slice()].concat()).encode_to_vec()
    }

    fn frame_transaction(frames: &[u8], signatures: &[u8]) -> Vec<u8> {
        let sender = Address::repeat_byte(1).encode_to_vec();
        let zero: &[u8] = &[0x80];
        let empty: &[u8] = &[0xc0];
        transaction(
            6,
            &[
                zero, zero, &sender, frames, signatures, zero, zero, zero, empty,
            ],
        )
    }

    fn signed_with(signatures: usize) -> Vec<u8> {
        frame_transaction(&list(&[EMPTY_FRAME]), &list_of(signatures, EMPTY_SIGNATURE))
    }

    fn broadcast(transactions: &[&[u8]]) -> Result<Vec<Transaction>, RLPDecodeError> {
        let message = snappy_compress(list(transactions)).unwrap();
        Transactions::decode(&message).map(|message| message.transactions)
    }

    /// The transactions of each body of a response with the bodies `bodies`.
    fn bodies(bodies: &[&[&[u8]]]) -> Result<Vec<Vec<Transaction>>, RLPDecodeError> {
        let bodies: Vec<_> = bodies
            .iter()
            .map(|transactions| list(&[&list(transactions), &[0xc0]]))
            .collect();
        let bodies: Vec<_> = bodies.iter().map(Vec::as_slice).collect();
        let message = BlockBodies::decode(&message(&[&list(&bodies)]))?;
        let bodies = message.block_bodies.into_iter();
        Ok(bodies.map(|body| body.transactions).collect())
    }

    #[track_caller]
    fn assert_refused<T>(result: Result<T, RLPDecodeError>) {
        let error = result.err().expect("over the maximum").to_string();
        assert!(error.contains("once decoded, over the maximum"), "{error}");
    }

    #[track_caller]
    fn signatures(transaction: &Transaction) -> usize {
        let Transaction::FrameTransaction(transaction) = transaction else {
            panic!("not a frame transaction");
        };
        // There is no room for more than were decoded.
        assert_eq!(
            transaction.signatures.capacity(),
            transaction.signatures.len()
        );
        transaction.signatures.len()
    }

    /// One transaction whose list would take hundreds of MiB is refused by every message that
    /// carries transactions, and before the list is decoded: its last item is malformed.
    #[test]
    fn a_list_that_takes_too_much_memory_is_refused_before_it_is_decoded() {
        let bomb = |count, item: &[u8]| list(&[&item.repeat(count), NOT_AN_ITEM]);
        // The longest that fits a message of 16 MiB, and of 4 MiB for pooled transactions.
        let signed = frame_transaction(&[0xc0], &bomb(3_300_000, EMPTY_SIGNATURE));
        assert_refused(broadcast(&[&signed]));
        assert_refused(bodies(&[&[&signed]]));
        let signed = frame_transaction(&[0xc0], &bomb(830_000, EMPTY_SIGNATURE));
        let pooled = message(&[&list(&[&signed])]);
        assert_refused(PooledTransactions::decode(&pooled));
        assert_refused(PooledTransactions72::decode(&pooled));

        let frames = frame_transaction(&bomb(2_300_000, EMPTY_FRAME), &[0xc0]);
        assert_refused(broadcast(&[&frames]));
        assert_refused(bodies(&[&[&frames]]));
    }

    /// So are the lists of the other types: the authorizations of EIP-7702, access lists and blob
    /// hashes.
    #[test]
    fn the_lists_of_every_type_are_measured() {
        let hash = H256::repeat_byte(1).encode_to_vec();
        let address = Address::repeat_byte(1).encode_to_vec();
        let entry = list(&[&address, &[0xc0]]);
        let authorization = list(&[&[1], &address, &[1], &[1], &[1], &[1]]);
        // The field each list is, after as many that are not measured.
        for (tx_type, field, item) in [
            (1, 7, &entry),
            (2, 8, &entry),
            (3, 8, &entry),
            (3, 10, &hash),
            (4, 8, &entry),
            (4, 9, &authorization),
        ] {
            let with = |count| {
                let items = list(&[&item.repeat(count), NOT_AN_ITEM]);
                let mut fields: Vec<&[u8]> = vec![&[0x80]; field];
                fields.push(&items);
                transaction(tx_type, &fields)
            };
            let measured = |count| transactions_memory(&list(&[&with(count)]));
            let empty = measured(0);
            assert_eq!(measured(3), empty, "{tx_type}, {field}: room for four");
            assert_eq!(measured(4), empty + 4 * LIST_ITEM, "{tx_type}, {field}");
            assert_refused(broadcast(&[&with(300_000)]));
        }
        // A blob transaction with its blobs is a field of its envelope.
        let hashes = list_of(5, &hash);
        let fields: [&[u8]; 11] = std::array::from_fn(|field| match field {
            10 => hashes.as_slice(),
            _ => &[0x80],
        });
        let pooled = transaction(3, &[&list(&fields), &[0xc0], &[0xc0], &[0xc0]]);
        assert_eq!(
            lists_memory(&pooled),
            lists_memory(&transaction(3, &fields))
        );
        assert_eq!(lists_memory(&pooled), 8 * LIST_ITEM);
    }

    /// The memory of a message is that of all its transactions.
    #[test]
    fn the_transactions_of_a_message_share_its_memory() {
        let signed = signed_with(MAX_SIGNATURES);
        let signed = signed.as_slice();
        let accepted = broadcast(&[signed; 4]).unwrap();
        let counts: Vec<_> = accepted.iter().map(signatures).collect();
        assert_eq!(counts, [MAX_SIGNATURES; 4]);
        assert_refused(broadcast(&[signed; 5]));

        let legacy = Transaction::LegacyTransaction(Default::default()).encode_to_vec();
        let legacy = legacy.as_slice();
        let count = MAX_TRANSACTIONS_MEMORY / size_of::<P2PTransaction>();
        assert_eq!(broadcast(&[legacy; 5_000]).unwrap().len(), 5_000);
        assert_refused(broadcast(&vec![legacy; count + 1]));
    }

    /// What precedes a malformed transaction in a broadcast is kept.
    #[test]
    fn transactions_before_a_malformed_one_are_kept() {
        let signed = signed_with(3);
        let accepted = broadcast(&[&signed, NOT_AN_ITEM, &signed]).unwrap();
        assert_eq!(accepted.iter().map(signatures).collect::<Vec<_>>(), [3]);
    }

    /// A block of 100 million gas of signatures takes more than a message may, and is valid. The
    /// bodies after it are left for another request, as are those that do not fit together.
    #[test]
    fn a_response_keeps_the_bodies_that_fit_and_the_first_one() {
        let signed = signed_with(MAX_SIGNATURES);
        let signed = signed.as_slice();
        let counts = |response: &[&[&[u8]]]| {
            let bodies = bodies(response).unwrap();
            let count = |body: &Vec<_>| body.iter().map(signatures).sum::<usize>();
            bodies.iter().map(count).collect::<Vec<_>>()
        };
        let large: &[&[u8]] = &[signed; 6];
        let half: &[&[u8]] = &[signed; 2];
        assert_eq!(counts(&[large, half]), [6 * MAX_SIGNATURES]);
        assert_eq!(counts(&[half, half, half]), [2 * MAX_SIGNATURES; 2]);
        assert_eq!(counts(&[half, large]), [2 * MAX_SIGNATURES]);
        // More than a block at the size limit has room for.
        assert_refused(bodies(&[&[signed; 11]]));
    }
}
