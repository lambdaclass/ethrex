use ethereum_types::U256;
use ethrex_rlp::constants::{RLP_EMPTY_LIST, RLP_NULL};
use ethrex_rlp::decode::{RLPDecode, decode_rlp_item, get_item_with_prefix};
use ethrex_rlp::error::RLPDecodeError;
use ethrex_rlp::structs::Decoder;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

#[test]
fn test_decode_bool() {
    let rlp = vec![0x01];
    let decoded = bool::decode(&rlp).unwrap();
    assert!(decoded);

    let rlp = vec![RLP_NULL];
    let decoded = bool::decode(&rlp).unwrap();
    assert!(!decoded);
}

#[test]
fn test_decode_u8() {
    let rlp = vec![0x01];
    let decoded = u8::decode(&rlp).unwrap();
    assert_eq!(decoded, 1);

    let rlp = vec![RLP_NULL];
    let decoded = u8::decode(&rlp).unwrap();
    assert_eq!(decoded, 0);

    let rlp = vec![0x7Fu8];
    let decoded = u8::decode(&rlp).unwrap();
    assert_eq!(decoded, 127);

    let rlp = vec![RLP_NULL + 1, RLP_NULL];
    let decoded = u8::decode(&rlp).unwrap();
    assert_eq!(decoded, 128);

    let rlp = vec![RLP_NULL + 1, 0x90];
    let decoded = u8::decode(&rlp).unwrap();
    assert_eq!(decoded, 144);

    let rlp = vec![RLP_NULL + 1, 0xFF];
    let decoded = u8::decode(&rlp).unwrap();
    assert_eq!(decoded, 255);
}

#[test]
fn test_decode_u16() {
    let rlp = vec![0x01];
    let decoded = u8::decode(&rlp).unwrap();
    assert_eq!(decoded, 1);

    let rlp = vec![RLP_NULL];
    let decoded = u8::decode(&rlp).unwrap();
    assert_eq!(decoded, 0);

    let rlp = vec![0x81, 0xFF];
    let decoded = u8::decode(&rlp).unwrap();
    assert_eq!(decoded, 255);
}

#[test]
fn test_decode_u32() {
    let rlp = vec![0x83, 0x01, 0x00, 0x00];
    let decoded = u32::decode(&rlp).unwrap();
    assert_eq!(decoded, 65536);
}

#[test]
fn test_decode_fixed_length_array() {
    let rlp = vec![0x0f];
    let decoded = <[u8; 1]>::decode(&rlp).unwrap();
    assert_eq!(decoded, [0x0f]);

    let rlp = vec![RLP_NULL + 3, 0x02, 0x03, 0x04];
    let decoded = <[u8; 3]>::decode(&rlp).unwrap();
    assert_eq!(decoded, [0x02, 0x03, 0x04]);
}

#[test]
fn test_decode_ip_addresses() {
    // IPv4
    let rlp = vec![RLP_NULL + 4, 192, 168, 0, 1];
    let decoded = Ipv4Addr::decode(&rlp).unwrap();
    let expected = Ipv4Addr::from_str("192.168.0.1").unwrap();
    assert_eq!(decoded, expected);

    // IPv6
    let rlp = vec![
        0x90, 0x20, 0x01, 0x00, 0x00, 0x13, 0x0f, 0x00, 0x00, 0x00, 0x00, 0x09, 0xc0, 0x87, 0x6a,
        0x13, 0x0b,
    ];
    let decoded = Ipv6Addr::decode(&rlp).unwrap();
    let expected = Ipv6Addr::from_str("2001:0000:130F:0000:0000:09C0:876A:130B").unwrap();
    assert_eq!(decoded, expected);
}

#[test]
fn test_decode_u256() {
    // Canonical RLP of the scalar `1`: a single byte < 0x80 is its own encoding (`0x01`),
    // not a length-1 string (`0x81 0x01`, which is non-canonical and now rejected).
    let rlp = vec![0x01];
    let decoded = U256::decode(&rlp).unwrap();
    let expected = U256::from(1);
    assert_eq!(decoded, expected);

    let mut rlp = vec![RLP_NULL + 32];
    let number_bytes = [0x01; 32];
    rlp.extend(number_bytes);
    let decoded = U256::decode(&rlp).unwrap();
    let expected = U256::from_big_endian(&number_bytes);
    assert_eq!(decoded, expected);
}

#[test]
fn rejects_long_form_string_for_short_payload() {
    use ethrex_rlp::decode::decode_rlp_item;
    // A payload < 56 bytes must use the short-string form. The long-form header
    // `0xB8 0x01` (length-of-length 1, length 1) for a 1-byte payload is non-canonical.
    assert!(decode_rlp_item(&[0xB8, 0x01, 0xAA]).is_err());
    // Control: the canonical short-string form `0x81 0xAA` decodes (0xAA >= 0x80).
    assert!(decode_rlp_item(&[0x81, 0xAA]).is_ok());
}

#[test]
fn rejects_long_form_list_for_short_payload() {
    use ethrex_rlp::decode::decode_rlp_item;
    // A list payload < 56 bytes must use the short-list form (0xC0..=0xF7). The long-form
    // header `0xF8 0x01` for a 1-byte payload is non-canonical.
    assert!(decode_rlp_item(&[0xF8, 0x01, 0xC0]).is_err());
    // Control: the canonical short list `0xC1` + one payload byte decodes.
    assert!(decode_rlp_item(&[0xC1, 0xC0]).is_ok());
}

#[test]
fn test_decode_string() {
    let rlp = vec![RLP_NULL + 3, b'd', b'o', b'g'];
    let decoded = String::decode(&rlp).unwrap();
    let expected = String::from("dog");
    assert_eq!(decoded, expected);

    let rlp = vec![RLP_NULL];
    let decoded = String::decode(&rlp).unwrap();
    let expected = String::from("");
    assert_eq!(decoded, expected);
}

#[test]
fn test_decode_lists() {
    // empty list
    let rlp = vec![RLP_EMPTY_LIST];
    let decoded: Vec<String> = Vec::decode(&rlp).unwrap();
    let expected: Vec<String> = vec![];
    assert_eq!(decoded, expected);

    //  list with a single number
    let rlp = vec![RLP_EMPTY_LIST + 1, 0x01];
    let decoded: Vec<u8> = Vec::decode(&rlp).unwrap();
    let expected = vec![1];
    assert_eq!(decoded, expected);

    // list with 3 numbers
    let rlp = vec![RLP_EMPTY_LIST + 3, 0x01, 0x02, 0x03];
    let decoded: Vec<u8> = Vec::decode(&rlp).unwrap();
    let expected = vec![1, 2, 3];
    assert_eq!(decoded, expected);

    // list of strings
    let rlp = vec![0xc8, 0x83, b'c', b'a', b't', 0x83, b'd', b'o', b'g'];
    let decoded: Vec<String> = Vec::decode(&rlp).unwrap();
    let expected = vec!["cat".to_string(), "dog".to_string()];
    assert_eq!(decoded, expected);
}

#[test]
fn test_decode_list_of_lists() {
    // list of lists of numbers
    let rlp = vec![
        RLP_EMPTY_LIST + 6,
        RLP_EMPTY_LIST + 2,
        0x01,
        0x02,
        RLP_EMPTY_LIST + 2,
        0x03,
        0x04,
    ];
    let decoded: Vec<Vec<u8>> = Vec::decode(&rlp).unwrap();
    let expected = vec![vec![1, 2], vec![3, 4]];
    assert_eq!(decoded, expected);

    // list of list of strings
    let rlp = vec![
        0xd2, 0xc8, 0x83, b'c', b'a', b't', 0x83, b'd', b'o', b'g', 0xc8, 0x83, b'f', b'o', b'o',
        0x83, b'b', b'a', b'r',
    ];
    let decoded: Vec<Vec<String>> = Vec::decode(&rlp).unwrap();
    let expected = vec![
        vec!["cat".to_string(), "dog".to_string()],
        vec!["foo".to_string(), "bar".to_string()],
    ];
    assert_eq!(decoded, expected);
}

#[test]
fn test_decode_tuples() {
    // tuple with numbers
    let rlp = vec![RLP_EMPTY_LIST + 2, 0x01, 0x02];
    let decoded: (u8, u8) = <(u8, u8)>::decode(&rlp).unwrap();
    let expected = (1, 2);
    assert_eq!(decoded, expected);

    // tuple with string and number
    let rlp = vec![RLP_EMPTY_LIST + 5, 0x01, 0x83, b'c', b'a', b't'];
    let decoded: (u8, String) = <(u8, String)>::decode(&rlp).unwrap();
    let expected = (1, "cat".to_string());
    assert_eq!(decoded, expected);

    // tuple with bool and string
    let rlp = vec![RLP_EMPTY_LIST + 6, 0x01, 0x84, b't', b'r', b'u', b'e'];
    let decoded: (bool, String) = <(bool, String)>::decode(&rlp).unwrap();
    let expected = (true, "true".to_string());
    assert_eq!(decoded, expected);

    // tuple with list and number
    let rlp = vec![RLP_EMPTY_LIST + 2, RLP_EMPTY_LIST, 0x03];
    let decoded = <(Vec<u8>, u8)>::decode(&rlp).unwrap();
    let expected = (vec![], 3);
    assert_eq!(decoded, expected);

    // tuple with number and list
    let rlp = vec![RLP_EMPTY_LIST + 2, 0x03, RLP_EMPTY_LIST];
    let decoded = <(u8, Vec<u8>)>::decode(&rlp).unwrap();
    let expected = (3, vec![]);
    assert_eq!(decoded, expected);

    // tuple with tuples
    let rlp = vec![
        RLP_EMPTY_LIST + 6,
        RLP_EMPTY_LIST + 2,
        0x01,
        0x02,
        RLP_EMPTY_LIST + 2,
        0x03,
        0x04,
    ];
    let decoded = <((u8, u8), (u8, u8))>::decode(&rlp).unwrap();
    let expected = ((1, 2), (3, 4));
    assert_eq!(decoded, expected);
}

#[test]
fn test_decode_tuples_3_elements() {
    // tuple with numbers
    let rlp = vec![RLP_EMPTY_LIST + 3, 0x01, 0x02, 0x03];
    let decoded: (u8, u8, u8) = <(u8, u8, u8)>::decode(&rlp).unwrap();
    let expected = (1, 2, 3);
    assert_eq!(decoded, expected);

    // tuple with string and number
    let rlp = vec![RLP_EMPTY_LIST + 6, 0x01, 0x02, 0x83, b'c', b'a', b't'];
    let decoded: (u8, u8, String) = <(u8, u8, String)>::decode(&rlp).unwrap();
    let expected = (1, 2, "cat".to_string());
    assert_eq!(decoded, expected);

    // tuple with bool and string
    let rlp = vec![RLP_EMPTY_LIST + 7, 0x01, 0x02, 0x84, b't', b'r', b'u', b'e'];
    let decoded: (u8, u8, String) = <(u8, u8, String)>::decode(&rlp).unwrap();
    let expected = (1, 2, "true".to_string());
    assert_eq!(decoded, expected);

    // tuple with tuples
    let rlp = vec![
        RLP_EMPTY_LIST + 9,
        RLP_EMPTY_LIST + 2,
        0x01,
        0x02,
        RLP_EMPTY_LIST + 2,
        0x03,
        0x04,
        RLP_EMPTY_LIST + 2,
        0x05,
        0x06,
    ];
    let decoded = <((u8, u8), (u8, u8), (u8, u8))>::decode(&rlp).unwrap();
    let expected = ((1, 2), (3, 4), (5, 6));
    assert_eq!(decoded, expected);
}

#[test]
fn test_decode_list_as_string() {
    // [1, 2, 3, 4] != 0x01020304
    let rlp = vec![RLP_EMPTY_LIST + 4, 0x01, 0x02, 0x03, 0x04];
    let decoded: Result<[u8; 4], _> = RLPDecode::decode(&rlp);
    // It should fail because a list is not a string
    assert!(decoded.is_err());

    // [1, 2] != 0x0102
    let rlp = vec![RLP_EMPTY_LIST + 2, 0x01, 0x02];
    let decoded: Result<u16, _> = RLPDecode::decode(&rlp);
    // It should fail because a list is not a string
    assert!(decoded.is_err());
}

// --- get_item_with_prefix ---

/// Splits `data` with `get_item_with_prefix` and checks the result against `decode_rlp_item`:
/// either both fail with the same error, or both end the item at the same byte and the item and
/// the rest are the two halves of `data`, borrowed from it.
fn split_item(data: &[u8]) -> Result<(&[u8], &[u8]), RLPDecodeError> {
    let split = get_item_with_prefix(data);
    match (&split, decode_rlp_item(data)) {
        (Ok((item, rest)), Ok((_, payload, rest_after_payload))) => {
            assert!(std::ptr::eq(*item, &data[..item.len()]));
            assert!(std::ptr::eq(*rest, &data[item.len()..]));
            assert!(std::ptr::eq(*rest, rest_after_payload));
            assert!(item.ends_with(payload));
        }
        (Err(error), Err(expected)) => assert_eq!(*error, expected),
        (split, decoded) => panic!("{data:02x?} splits as {split:?} and decodes as {decoded:?}"),
    }
    split
}

/// `header` followed by `payload_len` bytes, each of them a valid item of its own.
fn item_with_header(header: &[u8], payload_len: usize) -> Vec<u8> {
    let mut item = header.to_vec();
    item.resize(header.len() + payload_len, 0x01);
    item
}

/// The canonical encoding of a list whose items, already encoded, are `payload`.
fn list_of(payload: &[u8]) -> Vec<u8> {
    let length = u8::try_from(payload.len()).unwrap();
    let mut list = match length {
        0..=55 => vec![RLP_EMPTY_LIST + length],
        _ => vec![0xf8, length],
    };
    list.extend_from_slice(payload);
    list
}

/// Canonical items at every boundary between two header forms.
fn canonical_items() -> Vec<Vec<u8>> {
    vec![
        vec![0x00],
        vec![0x7f],
        vec![RLP_NULL],
        vec![0x81, 0x80],
        vec![0x81, 0xff],
        item_with_header(&[0xb7], 55),
        item_with_header(&[0xb8, 56], 56),
        item_with_header(&[0xb8, 255], 255),
        item_with_header(&[0xb9, 0x01, 0x00], 256),
        vec![RLP_EMPTY_LIST],
        vec![0xc1, RLP_EMPTY_LIST],
        vec![0xc4, 0xc3, 0xc2, 0x01, 0x02],
        item_with_header(&[0xf7], 55),
        item_with_header(&[0xf8, 56], 56),
        item_with_header(&[0xf8, 255], 255),
        item_with_header(&[0xf9, 0x01, 0x00], 256),
    ]
}

/// Items whose header is not the only valid encoding of their payload.
fn non_canonical_items() -> Vec<Vec<u8>> {
    vec![
        // A single byte below 0x80 is its own encoding.
        vec![0x81, 0x00],
        vec![0x81, 0x7f],
        // Payloads shorter than 56 bytes have a one-byte header.
        item_with_header(&[0xb8, 1], 1),
        item_with_header(&[0xb8, 55], 55),
        item_with_header(&[0xf8, 1], 1),
        item_with_header(&[0xf8, 55], 55),
        // A length has no leading zeros.
        vec![0xb8, 0x00],
        vec![0xf8, 0x00],
        item_with_header(&[0xb9, 0x00, 56], 56),
        item_with_header(&[0xf9, 0x00, 56], 56),
    ]
}

#[test]
fn get_item_with_prefix_splits_canonical_items() {
    for item in canonical_items() {
        assert_eq!(split_item(&item), Ok((item.as_slice(), [].as_slice())));

        let rest = [0x01, RLP_EMPTY_LIST, 0x81];
        let data = [item.as_slice(), &rest].concat();
        assert_eq!(split_item(&data), Ok((item.as_slice(), rest.as_slice())));
    }
}

#[test]
fn get_item_with_prefix_rejects_non_canonical_items() {
    for item in non_canonical_items() {
        assert_eq!(
            split_item(&item),
            Err(RLPDecodeError::MalformedData),
            "{item:02x?}"
        );
    }
}

#[test]
fn get_item_with_prefix_rejects_truncated_items() {
    for item in canonical_items() {
        for length in 0..item.len() {
            assert_eq!(
                split_item(&item[..length]),
                Err(RLPDecodeError::InvalidLength),
                "{length} bytes of {item:02x?}"
            );
        }
    }
    // Lengths that no input can hold.
    for prefix in [0xbf, 0xff] {
        assert_eq!(
            split_item(&item_with_header(&[prefix, 0xff, 0xff, 0xff, 0xff], 4)),
            Err(RLPDecodeError::InvalidLength)
        );
    }
}

#[test]
fn get_item_with_prefix_agrees_with_decode_rlp_item_on_every_short_input() {
    for first in 0..=u8::MAX {
        let _ = split_item(&[first]);
        for second in 0..=u8::MAX {
            let _ = split_item(&[first, second]);
            let _ = split_item(&[first, second, 0x80]);
        }
    }
}

/// Only the header of the item itself is checked. The items inside a list are checked when they
/// are split or decoded in turn.
#[test]
fn get_item_with_prefix_does_not_look_inside_lists() {
    let list = list_of(&[0x81, 0x01]);
    let (item, rest) = split_item(&list).unwrap();
    assert_eq!((item, rest), (list.as_slice(), [].as_slice()));

    let (_, payload, _) = decode_rlp_item(item).unwrap();
    assert_eq!(split_item(payload), Err(RLPDecodeError::MalformedData));
}

#[test]
fn decoder_returns_encoded_canonical_items() {
    for item in canonical_items() {
        // A 256-byte payload does not fit in the one-byte length `list_of` writes.
        if item.len() > 250 {
            continue;
        }
        let mut data = list_of(&[item.as_slice(), &[0x05]].concat());
        data.push(0x2a);

        let (owned, decoder) = Decoder::new(&data).unwrap().get_encoded_item().unwrap();
        assert_eq!(owned, item);
        assert_eq!(decoder.get_payload_len(), 1);

        let (borrowed, decoder) = Decoder::new(&data).unwrap().get_encoded_item_ref().unwrap();
        assert_eq!(borrowed, item);
        let (last, decoder) = decoder.get_encoded_item_ref().unwrap();
        assert_eq!(last, [0x05]);
        assert_eq!(decoder.finish(), Ok([0x2a].as_slice()));
    }
}

#[test]
fn decoder_rejects_encoded_non_canonical_items() {
    for item in non_canonical_items() {
        let data = list_of(&item);
        let decoder = Decoder::new(&data).unwrap();
        assert_eq!(
            decoder.get_encoded_item().unwrap_err(),
            RLPDecodeError::MalformedData,
            "{item:02x?}"
        );
        let decoder = Decoder::new(&data).unwrap();
        assert_eq!(
            decoder.get_encoded_item_ref().unwrap_err(),
            RLPDecodeError::MalformedData,
            "{item:02x?}"
        );
    }
}
