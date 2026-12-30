//! Payload transaction decoding against the spec's `transactions.py:decode_transaction`
//! verdicts on the same bytes, computed with execution-specs at tests-zkevm@v21.0.1: every type,
//! each field's width, the exact field counts, the `to` union, and the type byte.

use primitives::{Address, U256, hex};
use stateless::transaction::{TransactionError, TxType, decode_blob_hashes, decode_transaction};

/// (name, encoding, whether the spec decodes it).
const VECTORS: &[(&str, &str, bool)] = &[
    (
        "legacy",
        "df010a825208940102030405060708090a0b0c0d0e0f101112131405801b0102",
        true,
    ),
    ("legacy-create", "cb010a8252088005801b0102", true),
    (
        "legacy-to-19-bytes",
        "de010a825208930102030405060708090a0b0c0d0e0f1011121305801b0102",
        false,
    ),
    (
        "legacy-nonce-leading-zero",
        "e18200010a825208940102030405060708090a0b0c0d0e0f101112131405801b0102",
        false,
    ),
    (
        "legacy-8-fields",
        "de010a825208940102030405060708090a0b0c0d0e0f101112131405801b01",
        false,
    ),
    (
        "legacy-10-fields",
        "e0010a825208940102030405060708090a0b0c0d0e0f101112131405801b010280",
        false,
    ),
    (
        "legacy-40-byte-gas-price",
        "f84701a80101010101010101010101010101010101010101010101010101010101010101010101010101\
         0101825208940102030405060708090a0b0c0d0e0f101112131405801b0102",
        true,
    ),
    (
        "legacy-33-byte-value",
        "f840010a825208940102030405060708090a0b0c0d0e0f1011121314a101010101010101010101010101\
         0101010101010101010101010101010101010101801b0102",
        false,
    ),
    (
        "legacy-data-is-a-list",
        "e0010a825208940102030405060708090a0b0c0d0e0f101112131405c1011b0102",
        false,
    ),
    (
        "legacy-trailing-byte",
        "df010a825208940102030405060708090a0b0c0d0e0f101112131405801b010200",
        false,
    ),
    (
        "ff-prefix",
        "ff010a825208940102030405060708090a0b0c0d0e0f101112131405801b0102",
        false,
    ),
    ("type-0", "00c101", false),
    ("type-5", "05c101", false),
    ("type-byte-alone", "02", false),
    (
        "access-list",
        "01f89601010a825208940102030405060708090a0b0c0d0e0f101112131405820102f872f85994010203\
         0405060708090a0b0c0d0e0f1011121314f842a011111111111111111111111111111111111111111111\
         11111111111111111111a022222222222222222222222222222222222222222222222222222222222222\
         22d6940102030405060708090a0b0c0d0e0f1011121314c0010102",
        true,
    ),
    (
        "access-list-entry-3-items",
        "01f85e01010a825208940102030405060708090a0b0c0d0e0f101112131405820102f83af83894010203\
         0405060708090a0b0c0d0e0f1011121314e1a01111111111111111111111111111111111111111111111\
         11111111111111111180010102",
        false,
    ),
    (
        "access-list-31-byte-slot",
        "01f85a01010a825208940102030405060708090a0b0c0d0e0f101112131405820102f7f6940102030405\
         060708090a0b0c0d0e0f1011121314e09f11111111111111111111111111111111111111111111111111\
         111111111111010102",
        false,
    ),
    (
        "access-list-is-bytes",
        "01e301010a825208940102030405060708090a0b0c0d0e0f10111213140582010280010102",
        false,
    ),
    (
        "fee-market",
        "02e20101010a825208940102030405060708090a0b0c0d0e0f10111213140580c0800102",
        true,
    ),
    (
        "fee-market-9-byte-chain-id",
        "02eb8901010101010101010101010a825208940102030405060708090a0b0c0d0e0f10111213140580c0\
         800102",
        false,
    ),
    (
        "fee-market-33-byte-y-parity",
        "02f8430101010a825208940102030405060708090a0b0c0d0e0f10111213140580c0a101010101010101\
         01010101010101010101010101010101010101010101010101010102",
        false,
    ),
    (
        "fee-market-trailing-byte",
        "02e20101010a825208940102030405060708090a0b0c0d0e0f10111213140580c080010200",
        false,
    ),
    (
        "fee-market-40-byte-max-fee",
        "02f84a010101a80202020202020202020202020202020202020202020202020202020202020202020202\
         0202020202825208940102030405060708090a0b0c0d0e0f10111213140580c0800102",
        true,
    ),
    (
        "blob",
        "03f8670101010a825208940102030405060708090a0b0c0d0e0f10111213148080c003f842a001aaaaaa\
         aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa001bbbbbbbbbbbbbbbbbbbbbbbb\
         bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb010102",
        true,
    ),
    (
        "blob-no-hashes",
        "03e40101010a825208940102030405060708090a0b0c0d0e0f10111213148080c003c0010102",
        true,
    ),
    (
        "blob-create",
        "03f8530101010a825208808080c003f842a001aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\
         aaaaaaaaaaaaaaaaa001bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb01\
         0102",
        false,
    ),
    (
        "blob-31-byte-hash",
        "03f8440101010a825208940102030405060708090a0b0c0d0e0f10111213148080c003e09f01aaaaaaaa\
         aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa010102",
        false,
    ),
    (
        "set-code",
        "04f83e0101010a825208940102030405060708090a0b0c0d0e0f10111213148080c0dbda019401020304\
         05060708090a0b0c0d0e0f101112131407010304010102",
        true,
    ),
    (
        "set-code-no-authorizations",
        "04e30101010a825208940102030405060708090a0b0c0d0e0f10111213148080c0c0010102",
        true,
    ),
    (
        "set-code-9-byte-nonce",
        "04f8470189010101010101010101010a825208940102030405060708090a0b0c0d0e0f10111213148080\
         c0dbda01940102030405060708090a0b0c0d0e0f101112131407010304010102",
        false,
    ),
    (
        "set-code-create",
        "04ea0101010a825208808080c0dbda01940102030405060708090a0b0c0d0e0f10111213140701030401\
         0102",
        false,
    ),
    (
        "set-code-auth-y-parity-255",
        "04f83f0101010a825208940102030405060708090a0b0c0d0e0f10111213148080c0dcdb019401020304\
         05060708090a0b0c0d0e0f10111213140781ff0304010102",
        true,
    ),
    (
        "set-code-auth-y-parity-256",
        "04f8400101010a825208940102030405060708090a0b0c0d0e0f10111213148080c0dddc019401020304\
         05060708090a0b0c0d0e0f1011121314078201000304010102",
        false,
    ),
    (
        "set-code-auth-9-byte-nonce",
        "04f8470101010a825208940102030405060708090a0b0c0d0e0f10111213148080c0e4e3019401020304\
         05060708090a0b0c0d0e0f101112131489010101010101010101010304010102",
        false,
    ),
    (
        "set-code-auth-5-items",
        "04f83d0101010a825208940102030405060708090a0b0c0d0e0f10111213148080c0dad9019401020304\
         05060708090a0b0c0d0e0f1011121314070103010102",
        false,
    ),
    (
        "set-code-auth-33-byte-chain-id",
        "04f8610101010a825208940102030405060708090a0b0c0d0e0f10111213148080c0f83df83ba1010101\
         010101010101010101010101010101010101010101010101010101010101940102030405060708090a0b\
         0c0d0e0f101112131407010304010102",
        false,
    ),
];

fn vector(name: &str) -> Vec<u8> {
    let (_, encoded, _) = VECTORS.iter().find(|(n, _, _)| *n == name).unwrap();
    hex::decode(encoded).unwrap()
}

const TO: [u8; 20] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20,
];

#[test]
fn transactions_decode_exactly_when_the_spec_decodes_them() {
    for (name, encoded, decodes) in VECTORS {
        let encoded = hex::decode(encoded).unwrap();
        assert_eq!(decode_transaction(&encoded).is_ok(), *decodes, "{name}");
        assert_eq!(decode_blob_hashes(&encoded).is_ok(), *decodes, "{name}");
    }
    assert_eq!(
        VECTORS.iter().filter(|(_, _, decodes)| *decodes).count(),
        11
    );
}

#[test]
fn legacy_fields_decode() {
    let legacy = vector("legacy");
    let tx = decode_transaction(&legacy).unwrap();
    assert_eq!(tx.tx_type, TxType::Legacy);
    assert_eq!(tx.chain_id, None);
    assert_eq!(tx.nonce, U256::from_u64(1));
    assert_eq!(tx.max_fee_per_gas.digits(), &[10]);
    assert_eq!(tx.max_priority_fee_per_gas.digits(), &[10]);
    assert_eq!(tx.gas.to_u256(), Some(U256::from_u64(21_000)));
    assert_eq!(tx.to, Some(Address(TO)));
    assert_eq!(tx.value, U256::from_u64(5));
    assert_eq!(tx.data, &[] as &[u8]);
    assert!(tx.access_list.is_empty());
    assert_eq!(
        (tx.v, tx.r, tx.s),
        (U256::from_u64(27), U256::ONE, U256::from_u64(2))
    );
    let create = vector("legacy-create");
    assert_eq!(decode_transaction(&create).unwrap().to, None);
    // Fee fields are unbounded `Uint`s.
    let wide = vector("legacy-40-byte-gas-price");
    let tx = decode_transaction(&wide).unwrap();
    assert_eq!(tx.max_fee_per_gas.digits(), &[1; 40]);
    assert_eq!(tx.max_fee_per_gas.to_u256(), None);
}

#[test]
fn typed_fields_decode() {
    let access = vector("access-list");
    let tx = decode_transaction(&access).unwrap();
    assert_eq!(tx.tx_type, TxType::AccessList);
    assert_eq!(tx.chain_id, Some(1));
    assert_eq!(tx.data, &[1, 2]);
    assert_eq!(tx.access_list.len(), 2);
    assert_eq!(tx.v, U256::ONE);

    let fee_market = vector("fee-market-40-byte-max-fee");
    let tx = decode_transaction(&fee_market).unwrap();
    assert_eq!(tx.tx_type, TxType::FeeMarket);
    assert_eq!(tx.max_priority_fee_per_gas.digits(), &[1]);
    assert_eq!(tx.max_fee_per_gas.digits(), &[2; 40]);

    let blob = vector("blob");
    let tx = decode_transaction(&blob).unwrap();
    assert_eq!(tx.tx_type, TxType::Blob);
    assert_eq!(tx.max_fee_per_blob_gas, U256::from_u64(3));
    let hashes: Vec<[u8; 32]> = tx.blob_hashes().copied().collect();
    let first: Vec<u8> = [vec![1], vec![0xaa; 31]].concat();
    let second: Vec<u8> = [vec![1], vec![0xbb; 31]].concat();
    assert_eq!(
        hashes,
        [first.as_slice(), second.as_slice()].map(|h| <[u8; 32]>::try_from(h).unwrap())
    );
    let no_hashes = vector("blob-no-hashes");
    assert_eq!(
        decode_transaction(&no_hashes)
            .unwrap()
            .blob_hashes()
            .count(),
        0
    );

    let set_code = vector("set-code");
    let tx = decode_transaction(&set_code).unwrap();
    assert_eq!(tx.tx_type, TxType::SetCode);
    assert_eq!(tx.nonce, U256::ONE);
    assert_eq!(tx.authorizations.len(), 1);
    assert_eq!(tx.to, Some(Address(TO)));
}

#[test]
fn type_bytes_outside_the_spec_are_refused() {
    assert_eq!(decode_transaction(&[]), Err(TransactionError::Empty));
    for first in [0x00, 0x05, 0x7f, 0xbf, 0xff] {
        assert_eq!(
            decode_transaction(&[first, 0xc0]),
            Err(TransactionError::UnknownType(first)),
            "{first:#x}"
        );
    }
}
