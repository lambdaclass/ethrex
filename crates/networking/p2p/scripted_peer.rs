//! A connected peer that answers block requests from a script, for tests of what the node does
//! with a response. Every block it serves has no receipts.
//!
//! The script gives block bodies as encoded bytes, and the node's own decoder reads the
//! response. This node cannot encode the bodies that matter here, those of a block with a
//! transaction that does not decode.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::expect_used
)]

use crate::{
    network::P2PContext,
    peer_handler::PeerHandler,
    peer_table::{PeerTableServer, PeerTableServerProtocol as _},
    rlpx::{
        connection::server::{PeerConnection, test_session::session_on},
        eth::{
            blocks::{BlockBodies, BlockHeaders, GetBlockHeaders, HashOrNumber},
            receipts::Receipts68,
        },
        initiator::RLPxInitiator,
        message::{EthCapVersion, Message, RLPxMessage as _},
        p2p::Capability,
        utils::snappy_compress,
    },
    types::{NetworkConfig, Node},
    utils::public_key_from_signing_key,
};
use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_common::{
    H256, U256,
    constants::{DEFAULT_OMMERS_HASH, EMPTY_TRIE_HASH, EMPTY_WITHDRAWALS_HASH},
    types::{
        BlockHeader, EIP1559Transaction, Frame, FrameMode, FrameTransaction, Transaction,
        Withdrawal, compute_encoded_transactions_root,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{encode::RLPEncode, structs::Encoder};
use ethrex_storage::Store;
use secp256k1::SecretKey;
use std::{net::Ipv4Addr, sync::Arc};
use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;

/// A peer handler on `store` with no peers.
pub fn handler(store: &Store) -> PeerHandler {
    let signer = SecretKey::from_slice(&[0x0a; 32]).expect("a key");
    let node = node(&signer);
    let table = PeerTableServer::spawn(node.node_id(), 10, store.clone());
    let context = P2PContext::new(
        node.clone(),
        NetworkConfig::from_node(&node),
        TaskTracker::new(),
        signer,
        table.clone(),
        store.clone(),
        Arc::new(Blockchain::default_with_store(store.clone())),
        "ethrex/scripted-peer-test".into(),
        None,
        1000,
        100.0,
    )
    .expect("a context");
    PeerHandler::new(table, RLPxInitiator::spawn(context))
}

/// Connects a peer that serves `headers`, a chain in ascending order, and answers a request
/// for block bodies with the encoded ones `bodies` gives for the hashes. Returns its id.
///
/// `seed` tells peers apart.
pub async fn connect(
    peers: &PeerHandler,
    store: &Store,
    seed: u8,
    headers: Vec<BlockHeader>,
    mut bodies: impl FnMut(&[H256]) -> Vec<Vec<u8>> + Send + 'static,
) -> H256 {
    const VERSION: EthCapVersion = EthCapVersion::V68;
    let (mut state, mut outbound) = session_on(68, store.clone());
    let node = node(&SecretKey::from_slice(&[seed; 32]).expect("a key"));
    state.node = node.clone();
    state.peer_table = peers.peer_table.clone();
    let connection_id = state.connection_id;
    let connection = PeerConnection::start_established_for_test(state);
    let capability = Capability::eth(68);
    peers
        .peer_table
        .new_connected_peer(
            node.clone(),
            connection.clone(),
            connection_id,
            vec![capability.clone()],
            vec![capability.clone()],
            Some(capability),
            true,
        )
        .await
        .expect("the peer table runs")
        .expect("a new peer");

    tokio::spawn(async move {
        let permits = Arc::new(Semaphore::new(8));
        while let Some(item) = outbound.recv().await {
            let (code, payload) = match item.message {
                Message::GetBlockHeaders(request) => {
                    let served = BlockHeaders {
                        id: request.id,
                        block_headers: serve_headers(&headers, &request),
                    };
                    let mut payload = Vec::new();
                    served.encode(&mut payload).expect("headers encode");
                    (BlockHeaders::CODE, payload)
                }
                Message::GetBlockBodies(request) => (
                    BlockBodies::CODE,
                    block_bodies_payload(request.id, &bodies(&request.block_hashes)),
                ),
                Message::GetReceipts68(request) => {
                    let receipts = vec![vec![]; request.block_hashes.len()];
                    let mut payload = Vec::new();
                    Receipts68::new(request.id, receipts)
                        .encode(&mut payload)
                        .expect("receipts encode");
                    (Receipts68::CODE, payload)
                }
                _ => continue,
            };
            let code = VERSION.eth_capability_offset() + code;
            // As on the wire, a payload that does not decode ends the connection.
            let Ok(message) = Message::decode(code, &payload, VERSION, None) else {
                return;
            };
            let permit = Arc::clone(&permits).acquire_owned().await.expect("open");
            if connection
                .incoming_message_for_test(message, permit)
                .is_err()
            {
                return;
            }
        }
    });
    node.node_id()
}

fn node(signer: &SecretKey) -> Node {
    Node::new(
        Ipv4Addr::LOCALHOST.into(),
        30303,
        30303,
        public_key_from_signing_key(signer),
    )
}

/// The headers of `chain` that answer `request`, which walks back from a hash.
fn serve_headers(chain: &[BlockHeader], request: &GetBlockHeaders) -> Vec<BlockHeader> {
    let HashOrNumber::Hash(start) = request.startblock else {
        return vec![];
    };
    chain
        .iter()
        .rev()
        .skip_while(|header| header.hash() != start)
        .take(request.limit as usize)
        .cloned()
        .collect()
}

/// The payload of a `BlockBodies` message of `bodies`, already encoded.
pub fn block_bodies_payload(id: u64, bodies: &[Vec<u8>]) -> Vec<u8> {
    let mut encoded = Vec::new();
    Encoder::new(&mut encoded)
        .encode_field(&id)
        .encode_raw(&list(bodies))
        .finish();
    snappy_compress(encoded).expect("compresses")
}

/// The RLP list of `items`, already encoded.
pub fn list(items: &[Vec<u8>]) -> Vec<u8> {
    let mut encoded = Vec::new();
    Encoder::new(&mut encoded)
        .encode_raw(&items.concat())
        .finish();
    encoded
}

/// The item of a body's list of transactions for a transaction whose EIP-2718 encoding is
/// `encoded`.
pub fn transaction_item(encoded: &[u8]) -> Vec<u8> {
    match encoded.first() {
        Some(0xc0..) => encoded.to_vec(),
        _ => <[u8] as RLPEncode>::encode_to_vec(encoded),
    }
}

/// The encoded body of a block after Shanghai with the given transactions, each in its EIP-2718
/// encoding, no ommers and no withdrawals.
pub fn encoded_body(transactions: &[Vec<u8>]) -> Vec<u8> {
    let items: Vec<Vec<u8>> = transactions
        .iter()
        .map(|encoded| transaction_item(encoded))
        .collect();
    list(&[
        list(&items),
        Vec::<BlockHeader>::new().encode_to_vec(),
        Vec::<Withdrawal>::new().encode_to_vec(),
    ])
}

/// The transactions root of transactions in their EIP-2718 encoding.
pub fn transactions_root(transactions: &[Vec<u8>]) -> H256 {
    let transactions: Vec<&[u8]> = transactions.iter().map(Vec::as_slice).collect();
    compute_encoded_transactions_root(&transactions, &NativeCrypto)
        .expect("no trie value of a frame transaction")
}

/// A chain of headers after Shanghai, from block 1 on, that commit to the given lists of
/// transactions, each in its EIP-2718 encoding, and to nothing else.
pub fn headers_committing_to(blocks: &[Vec<Vec<u8>>]) -> Vec<BlockHeader> {
    let mut parent_hash = H256::zero();
    (1..)
        .zip(blocks)
        .map(|(number, transactions)| {
            let header = BlockHeader {
                parent_hash,
                number,
                transactions_root: transactions_root(transactions),
                receipts_root: *EMPTY_TRIE_HASH,
                ommers_hash: *DEFAULT_OMMERS_HASH,
                withdrawals_root: Some(*EMPTY_WITHDRAWALS_HASH),
                ..Default::default()
            };
            parent_hash = header.hash();
            header
        })
        .collect()
}

/// A transaction that decodes, in its EIP-2718 encoding.
pub fn decodable() -> Vec<u8> {
    Transaction::EIP1559Transaction(EIP1559Transaction::default()).encode_canonical_to_vec()
}

/// Transactions a block can commit to that do not decode, in their EIP-2718 encoding, each
/// with what is wrong with it.
pub fn undecodable() -> Vec<(&'static str, Vec<u8>)> {
    let two_to_the_128 = U256::from(u128::MAX) + 1;
    let proof_frame = |data: &'static [u8]| FrameTransaction {
        frames: vec![Frame {
            mode: FrameMode::Proof as u8,
            data: Bytes::from_static(data),
            ..Default::default()
        }],
        ..Default::default()
    };
    let frame_transactions = [
        ("a claim cut short", proof_frame(&[32, 32, 1, 1, 1])),
        ("a claim without lengths", proof_frame(&[])),
        (
            "a budget of 2**128",
            FrameTransaction {
                max_fee: two_to_the_128,
                ..Default::default()
            },
        ),
        (
            "a priority fee of 2**128",
            FrameTransaction {
                max_priority_fee_per_gas: two_to_the_128,
                ..Default::default()
            },
        ),
    ];
    let mut truncated = decodable();
    truncated.pop();
    let mut trailing = decodable();
    trailing.push(0);
    frame_transactions
        .into_iter()
        .map(|(what, tx)| {
            let tx = Transaction::FrameTransaction(tx);
            (what, tx.encode_canonical_to_vec())
        })
        .chain([
            ("an unknown type", vec![0x05, 0xc0]),
            ("a type without a payload", vec![0x02]),
            ("no type", vec![]),
            ("a truncated payload", truncated),
            ("bytes after the payload", trailing),
            ("a first byte that is no type", vec![0x80, 0xc0]),
            ("a legacy transaction without fields", vec![0xc0]),
        ])
        .collect()
}
