//! Shared code for the fuzz targets. This file holds the RLP and RLPx targets' tables (which
//! types a selector byte decodes as: every one ethrex decodes from bytes a peer controls,
//! directly in an eth/snap message or nested inside one); [`discovery`] and [`rpc`] hold the
//! discovery, JSON-RPC and raw-transaction targets, and [`bytecode`] the bytecode one.

pub mod bytecode;
pub mod discovery;
pub mod rpc;

use std::{fmt::Debug, net::IpAddr};

use bytes::Bytes;
use ethereum_types::{Address, Bloom, H256, H512, U256};
use ethrex_common::types::{
    AccountState, AuthorizationTuple, Block, BlockBody, BlockHeader, EIP1559Transaction,
    EIP2930Transaction, EIP4844Transaction, EIP7702Transaction, FeeTokenTransaction, ForkId,
    FrameTransaction, LegacyTransaction, Log, P2PTransaction, Receipt, ReceiptWithBloom,
    Transaction, Withdrawal, WrappedEIP4844Transaction, block_access_list::BlockAccessList,
};
use ethrex_p2p::rlpx::{
    connection::fuzzing::{
        HeadersHarness, check_transactions_memory, eth_versions, message_variant, sample_messages,
        snap_versions,
    },
    eth::{
        blocks::{BLOCK_HEADER_LIMIT, GetBlockHeaders, HashOrNumber},
        eth68::receipts::Receipts68,
    },
    message::{EthCapVersion, Message, RLPxMessage, SnapCapVersion},
    utils::{snappy_compress, snappy_decompress},
};
use ethrex_rlp::{
    decode::{RLPDecode, decode_rlp_item, get_item_with_prefix},
    encode::{RLPEncode, encode_length},
    error::RLPDecodeError,
    structs::Encoder,
};
use ethrex_trie::node::Node;

/// Decodes `data` as `T` and, if that succeeds, re-encodes the value. Encoding a value a
/// peer handed us must not panic either: the node re-encodes received transactions and
/// headers to hash, store and forward them.
fn decode<T: RLPDecode + RLPEncode>(data: &[u8]) {
    if let Ok(value) = T::decode(data) {
        let _ = value.encode_to_vec();
        let _ = value.length();
    }
    // The streaming form must agree with the strict one on where the item ends.
    if let Ok((_, rest)) = T::decode_unfinished(data) {
        assert!(rest.len() <= data.len());
    }
}

/// Values a decoder accepts from a non-canonical encoding on purpose, exempt from the
/// canonical contract:
///
/// - a blob transaction in its pooled (`P2PTransaction`) form without the blob sidecar.
///   `WrappedEIP4844Transaction` falls back to decoding a bare EIP-4844 transaction with an
///   empty blobs bundle, which re-encodes in the wrapped form. The empty bundle is then
///   rejected when the pooled transaction is validated.
fn lenient_by_design(value: &dyn std::any::Any) -> bool {
    let blobless = |wrapped: &WrappedEIP4844Transaction| {
        wrapped.wrapper_version.is_none() && wrapped.blobs_bundle.blobs.is_empty()
    };
    if let Some(P2PTransaction::EIP4844TransactionWithBlobs(wrapped)) = value.downcast_ref() {
        return blobless(wrapped);
    }
    value
        .downcast_ref::<WrappedEIP4844Transaction>()
        .is_some_and(blobless)
}

/// Checks the canonical-encoding contract for one decoder: whatever it accepts must be the
/// unique RLP encoding of the value it returns, so `encode(decode(b)) == b`, and decoding
/// that encoding again yields the same value. A decoder that accepts two encodings of one
/// value lets a peer craft bytes that hash differently from what the node re-encodes.
fn roundtrip<T: RLPDecode + RLPEncode + PartialEq + Debug + 'static>(data: &[u8]) {
    let Ok(value) = T::decode(data) else {
        return;
    };
    if lenient_by_design(&value) {
        return;
    }
    let encoded = value.encode_to_vec();
    if let Some(bal) = (&value as &dyn std::any::Any).downcast_ref::<BlockAccessList>() {
        return bal_roundtrip(bal, &encoded, data);
    }
    if std::any::TypeId::of::<T>() == std::any::TypeId::of::<Receipts68Body>() {
        // The node drops a receipt's bloom on decode and recomputes it from the logs on
        // encode, so a wrong bloom is replaced, not kept: compare everything else.
        assert_eq!(
            receipt_fields(&encoded),
            receipt_fields(data),
            "eth/68 Receipts accepted a non-canonical encoding of {value:?}"
        );
    } else {
        assert_eq!(
            encoded.as_slice(),
            data,
            "{} accepted a non-canonical encoding of {value:?}",
            std::any::type_name::<T>()
        );
    }
    assert_eq!(
        value.length(),
        encoded.len(),
        "length() disagrees with encode()"
    );
    let again = T::decode(&encoded).unwrap_or_else(|err| {
        panic!(
            "{} rejects its own encoding: {err}",
            std::any::type_name::<T>()
        )
    });
    assert_eq!(again, value);
}

/// The canonical contract for a block access list. The decoder keeps the order of the list it
/// receives, and the encoder sorts, so a list out of order gets the hash of the sorted one.
/// Whatever takes a list from outside has to check its order too, with `validate_ordering`.
///
/// So the bytes must be the only encoding of the value in the order it has, the encoder may change
/// nothing but that order, and a list that it reorders must fail that check.
fn bal_roundtrip(bal: &BlockAccessList, encoded: &[u8], data: &[u8]) {
    assert_eq!(
        encode_in_given_order(bal),
        data,
        "a non-canonical encoding of {bal:?} was accepted"
    );
    assert_eq!(
        bal.length(),
        encoded.len(),
        "length() disagrees with encode()"
    );
    if encoded != data {
        assert!(
            bal.validate_ordering().is_err(),
            "the encoder reorders {bal:?}, which passes the ordering check"
        );
    }
    let decoded = BlockAccessList::decode(encoded)
        .unwrap_or_else(|err| panic!("BlockAccessList rejects its own encoding: {err}"));
    assert_eq!(decoded, sorted(bal), "the encoder changed more than order");
    assert_eq!(decoded.encode_to_vec(), encoded);
}

/// `bal` in the order of EIP-7928, with equal keys in the order they had.
fn sorted(bal: &BlockAccessList) -> BlockAccessList {
    let mut accounts = bal.accounts().to_vec();
    accounts.sort_by_key(|account| account.address);
    for account in &mut accounts {
        account.storage_changes.sort_by_key(|slot| slot.slot);
        for slot in &mut account.storage_changes {
            slot.slot_changes
                .sort_by_key(|change| change.block_access_index);
        }
        account.storage_reads.sort();
        account
            .balance_changes
            .sort_by_key(|change| change.block_access_index);
        account
            .nonce_changes
            .sort_by_key(|change| change.block_access_index);
        account
            .code_changes
            .sort_by_key(|change| change.block_access_index);
    }
    BlockAccessList::from_accounts(accounts)
}

/// Encodes `bal` without sorting anything, by the general encoders of lists and pairs instead of
/// the ones of the block access list types.
fn encode_in_given_order(bal: &BlockAccessList) -> Vec<u8> {
    let mut accounts = Vec::new();
    for account in bal.accounts() {
        let storage: Vec<(U256, Vec<(u32, U256)>)> = account
            .storage_changes
            .iter()
            .map(|slot| {
                let changes = slot.slot_changes.iter();
                let changes = changes.map(|change| (change.block_access_index, change.post_value));
                (slot.slot, changes.collect())
            })
            .collect();
        let balances = account.balance_changes.iter();
        let balances: Vec<(u32, U256)> = balances
            .map(|change| (change.block_access_index, change.post_balance))
            .collect();
        let nonces = account.nonce_changes.iter();
        let nonces: Vec<(u32, u64)> = nonces
            .map(|change| (change.block_access_index, change.post_nonce))
            .collect();
        let codes = account.code_changes.iter();
        let codes: Vec<(u32, Bytes)> = codes
            .map(|change| (change.block_access_index, change.new_code.clone()))
            .collect();
        Encoder::new(&mut accounts)
            .encode_field(&account.address)
            .encode_field(&storage)
            .encode_field(&account.storage_reads)
            .encode_field(&balances)
            .encode_field(&nonces)
            .encode_field(&codes)
            .finish();
    }
    let mut list = Vec::new();
    encode_length(accounts.len(), &mut list);
    list.extend(accounts);
    list
}

/// The body of an eth/68 `Receipts` message, `[request-id, [[receipt, ...], ...]]`, as the
/// node decodes it from a peer: `Receipts68::decode`, which reads each receipt through
/// `ReceiptItem68` and `Receipt::decode_inner_with_bloom`. Without the snappy layer, so the
/// fuzzer mutates the RLP directly.
#[derive(Debug, PartialEq)]
pub struct Receipts68Body {
    pub id: u64,
    pub receipts: Vec<Vec<Receipt>>,
}

impl RLPDecode for Receipts68Body {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let (body, rest) = get_item_with_prefix(rlp)?;
        // Like every eth message, `Receipts68` ignores list elements after the ones it
        // knows (forward compatibility). That leniency is the message's, not a receipt's:
        // leave it out of the canonical contract.
        let (_, fields, _) = decode_rlp_item(body)?;
        let (_, fields) = get_item_with_prefix(fields)?;
        let (_, fields) = get_item_with_prefix(fields)?;
        if !fields.is_empty() {
            return Err(RLPDecodeError::MalformedData);
        }
        let compressed = snappy_compress(body.to_vec())
            .map_err(|err| RLPDecodeError::Custom(err.to_string()))?;
        let Receipts68 { id, receipts } = Receipts68::decode(&compressed)?;
        Ok((Self { id, receipts }, rest))
    }
}

impl RLPEncode for Receipts68Body {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        let mut compressed = Vec::new();
        Receipts68::new(self.id, self.receipts.clone())
            .encode(&mut compressed)
            .expect("Receipts68 encodes");
        buf.put_slice(&snappy_decompress(&compressed).expect("the encoder's own snappy"));
    }
}

/// The request id, then every field of every receipt, of an eth/68 `Receipts` body, with
/// the blooms (the only 256-byte fields) left out. A typed receipt contributes its type
/// byte first; an empty entry closes each receipt and each block.
fn receipt_fields(body: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    let (_, fields, _) = decode_rlp_item(body).ok()?;
    let (id, fields) = get_item_with_prefix(fields).ok()?;
    out.push(id.to_vec());
    let (blocks, _) = get_item_with_prefix(fields).ok()?;
    let mut blocks = decode_rlp_item(blocks).ok()?.1;
    while !blocks.is_empty() {
        let (block, rest) = get_item_with_prefix(blocks).ok()?;
        blocks = rest;
        let mut receipts = decode_rlp_item(block).ok()?.1;
        while !receipts.is_empty() {
            let (receipt, rest) = get_item_with_prefix(receipts).ok()?;
            receipts = rest;
            let (is_list, payload, _) = decode_rlp_item(receipt).ok()?;
            let list = if is_list {
                receipt
            } else {
                let (tx_type, list) = payload.split_first()?;
                out.push(vec![*tx_type]);
                list
            };
            let mut fields = decode_rlp_item(list).ok()?.1;
            while !fields.is_empty() {
                let (field, rest) = get_item_with_prefix(fields).ok()?;
                fields = rest;
                if !(field.len() == 259 && field.starts_with(&[0xb9, 0x01, 0x00])) {
                    out.push(field.to_vec());
                }
            }
            out.push(Vec::new());
        }
        out.push(Vec::new());
    }
    Some(out)
}

/// The `block_headers` target: `flags || GetBlockHeaders body`. When bit 0 of `flags` is
/// set the body is snappy-compressed first, as a peer's is, so the fuzzer mutates the RLP.
/// Decodes the request as the connection does and serves it from [`HeadersHarness`]'s
/// chain, then checks the response is one the request allows.
pub fn block_headers(harness: &HeadersHarness, data: &[u8]) {
    let Some((flags, body)) = data.split_first() else {
        return;
    };
    let body = if flags & 1 == 1 {
        let Ok(compressed) = snappy_compress(body.to_vec()) else {
            return;
        };
        compressed
    } else {
        body.to_vec()
    };
    let Ok(request) = GetBlockHeaders::decode(&body) else {
        return;
    };
    let headers = harness.serve(&request);

    let limit = request.limit.min(BLOCK_HEADER_LIMIT);
    assert!(
        headers.len() as u64 <= limit,
        "served {} headers for {request:?}",
        headers.len()
    );
    if let Some(first) = headers.first() {
        match request.startblock {
            HashOrNumber::Number(start) => {
                assert_eq!(first.number, start, "first header of {request:?}")
            }
            HashOrNumber::Hash(start) => {
                assert_eq!(first.hash(), start, "first header of {request:?}")
            }
        }
    }
    // Consecutive headers are `skip + 1` apart in the requested direction, computed here
    // without the node's arithmetic. The harness chain is all canonical, so a start by
    // hash is served by number too, and a parent walk is a reverse walk with skip 0.
    for pair in headers.windows(2) {
        let (from, to) = (u128::from(pair[0].number), u128::from(pair[1].number));
        let step = u128::from(request.skip) + 1;
        let expected = if request.reverse {
            from.checked_sub(step)
        } else {
            Some(from + step)
        };
        assert_eq!(Some(to), expected, "header after {from} for {request:?}");
    }
}

/// Calls `$callback!($args; <every type below>)`. The types both RLP targets decode as;
/// `rlp_roundtrip` holds each to the canonical contract. Decoders that are lenient on
/// purpose are in [`decode_only`] instead.
macro_rules! rlp_types {
    ($callback:ident ! ($($args:tt)*)) => {
        $callback!($($args)*;
            u8, u16, u32, u64, u128, usize, bool, U256,
            H256, Address, H512, Bloom, Bytes, String,
            Vec<u64>, Vec<Bytes>, Vec<H256>, Vec<Vec<U256>>, (u64, Vec<H256>), (u8, Bytes, U256),
            Transaction, P2PTransaction, LegacyTransaction, EIP2930Transaction,
            EIP1559Transaction, EIP4844Transaction, EIP7702Transaction, FeeTokenTransaction,
            FrameTransaction, WrappedEIP4844Transaction, Vec<Transaction>,
            BlockHeader, Vec<BlockHeader>, BlockBody, Block, Withdrawal,
            Receipt, ReceiptWithBloom, Log, AuthorizationTuple, AccountState, ForkId,
            BlockAccessList, Receipts68Body,
        )
    };
}

/// Runs `check` (either [`decode`] or [`roundtrip`]) for the type `selector` names.
macro_rules! dispatch {
    ($check:ident, $selector:expr, $data:expr; $($ty:ty),+ $(,)?) => {{
        let mut index = usize::from($selector) % RLP_TYPES.len();
        $(
            if index == 0 {
                $check::<$ty>($data);
            }
            index = index.wrapping_sub(1);
        )+
        let _ = index;
    }};
}

macro_rules! names {
    (; $($ty:ty),+ $(,)?) => {
        &[$(stringify!($ty)),+]
    };
}

/// The type each selector byte decodes as: selector `i` picks `RLP_TYPES[i % len]`.
pub const RLP_TYPES: &[&str] = rlp_types!(names!());

/// The selector byte that decodes as `type_name` (as spelled in [`RLP_TYPES`], spaces
/// ignored).
pub fn rlp_selector(type_name: &str) -> Option<u8> {
    let squash = |name: &str| name.replace(' ', "");
    RLP_TYPES
        .iter()
        .position(|name| squash(name) == squash(type_name))
        .and_then(|index| u8::try_from(index).ok())
}

/// Decodes `data` as the type `selector` picks; panics only on a decoder bug.
pub fn decode_selected(selector: u8, data: &[u8]) {
    rlp_types!(dispatch!(decode, selector, data));
    decode_only(selector, data);
}

/// Checks the canonical-encoding contract for the type `selector` picks.
pub fn roundtrip_selected(selector: u8, data: &[u8]) {
    rlp_types!(dispatch!(roundtrip, selector, data));
}

/// Decoders that are not `RLPDecode::decode` or are not meant to be canonical, so they are
/// only checked for panics.
fn decode_only(selector: u8, data: &[u8]) {
    match selector % 8 {
        7 => {
            // Node addresses (discovery records, not RLPx). Not held to the canonical
            // contract on purpose: an IPv4-mapped IPv6 address is folded to IPv4
            // (`to_canonical`), so its 16-byte encoding re-encodes as 4 bytes.
            if let Ok(ip) = IpAddr::decode(data) {
                let _ = ip.encode_to_vec();
            }
        }
        6 => {
            // Trie nodes arrive in snap `TrieNodes` responses. Not held to the canonical
            // contract: the compact (hex-prefix) path decoder ignores the padding nibble of
            // an even-length path, as go-ethereum's does, so `0xc2 0x22 0x44` and
            // `0xc2 0x20 0x44` decode to the same leaf. Snap sync checks a node against the
            // hash of the bytes it received, so the second encoding cannot be smuggled in.
            if let Ok(node) = Node::decode(data) {
                let _ = node.encode_to_vec();
            }
        }
        0 => {
            if let Ok(tx) = Transaction::decode_canonical(data) {
                let _ = tx.encode_canonical_to_vec();
            }
        }
        1 => {
            if let Ok(receipt) = ReceiptWithBloom::decode_inner(data) {
                let _ = receipt.encode_inner();
            }
        }
        2 => {
            let _ = Receipt::decode_inner_with_bloom(data);
        }
        3 => {
            // ethrex's own storage format, not a wire format, but cheap to cover.
            let _ = Receipt::decode_storage(data);
        }
        4 => {
            let _ = ethrex_rlp::decode::decode_rlp_item(data);
        }
        _ => {
            let _ = ethrex_rlp::decode::get_item_with_prefix(data);
        }
    }
}

/// The eth capability version a selector byte names: selector `i` picks the `i`-th of
/// every version the node speaks, so a new version is reachable without touching this.
pub fn eth_version(selector: u8) -> EthCapVersion {
    let all = eth_versions();
    all[usize::from(selector) % all.len()]
}

/// The snap negotiation outcome a selector byte names, like [`eth_version`].
pub fn snap_version(selector: u8) -> Option<SnapCapVersion> {
    let all = snap_versions();
    all[usize::from(selector) % all.len()]
}

/// The `p2p_message` target: `eth selector || snap selector || flags || message id ||
/// payload`, through the dispatch a connection runs on every decrypted frame. Checks that what
/// it decoded takes no more memory than was measured before. Returns the variant it decoded to,
/// for the coverage test.
pub fn p2p_message(data: &[u8]) -> Option<&'static str> {
    let [eth, snap, flags, msg_id, payload @ ..] = data else {
        return None;
    };
    let (eth, snap) = (eth_version(*eth), snap_version(*snap));
    let payload = if flags & 1 == 1 {
        snappy_compress(payload.to_vec()).ok()?
    } else {
        payload.to_vec()
    };
    let _ = Message::routed_response_id(*msg_id, &payload, eth, snap);
    let message = Message::decode(*msg_id, &payload, eth, snap).ok()?;
    check_transactions_memory(&message);
    let mut buf = Vec::new();
    let _ = message.encode(&mut buf, eth);
    let _ = message.request_id();
    Some(message_variant(&message))
}

/// Splits `len` bytes (or all that is left) off the front of `data`.
pub fn take<'a>(data: &mut &'a [u8], len: usize) -> &'a [u8] {
    let (head, tail) = data.split_at(len.min(data.len()));
    *data = tail;
    head
}

/// Splits a big-endian `u16` length, then that many bytes, off the front of `data`.
pub fn take_record<'a>(data: &mut &'a [u8]) -> &'a [u8] {
    let len = match take(data, 2) {
        [hi, lo] => usize::from(u16::from_be_bytes([*hi, *lo])),
        _ => 0,
    };
    take(data, len)
}

/// `message` as the node's encoder writes it under `eth`: the message id and the payload
/// after it (snappy-compressed for every capability message).
pub fn encode_message(message: &Message, eth: EthCapVersion) -> Option<(u8, Vec<u8>)> {
    let mut encoded = Vec::new();
    message.encode(&mut encoded, eth).ok()?;
    let (msg_id, payload) = u8::decode_unfinished(&encoded).ok()?;
    Some((msg_id, payload.to_vec()))
}

/// Every (eth selector, snap selector, variant) the node's dispatch accepts, found by
/// encoding each of `sample_messages` under every version pair and decoding it back with
/// `Message::decode`. Nothing here lists message ids: they come from `Message::code` and
/// the dispatch itself.
pub fn dispatchable_messages() -> Vec<(u8, u8, &'static str)> {
    let mut found = Vec::new();
    for (eth_selector, eth) in (0u8..).zip(eth_versions()) {
        for (snap_selector, snap) in (0u8..).zip(snap_versions()) {
            for sample in sample_messages() {
                let Some((msg_id, payload)) = encode_message(&sample, eth) else {
                    continue;
                };
                let Ok(decoded) = Message::decode(msg_id, &payload, eth, snap) else {
                    continue;
                };
                let variant = message_variant(&sample);
                if message_variant(&decoded) == variant {
                    found.push((eth_selector, snap_selector, variant));
                }
            }
        }
    }
    found
}
