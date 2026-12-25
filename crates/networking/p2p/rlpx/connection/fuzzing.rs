//! Deterministic RLPx entry points for the cargo-fuzz targets in `fuzz/`.
//!
//! Random peer bytes almost never pass an RLPx MAC, so a fuzzer that only feeds bytes to the
//! decoder never reaches the code behind it. These helpers set up a session with fixed keys
//! and seal fuzzer-chosen plaintext the way a peer would, so the frame header, frame body,
//! message dispatch and handshake body parsers all see attacker-controlled input.
//!
//! Only compiled with the `fuzzing` feature. The keys are hard-coded: never enable it in a
//! node build.

use std::sync::{Arc, RwLock};

use bytes::BytesMut;
use ethrex_common::{H128, H256, H512};
use ethrex_crypto::keccak::keccak_hash;
use ethrex_rlp::encode::RLPEncode as _;
use secp256k1::{PublicKey, SecretKey};
use tokio_util::codec::Decoder as _;

use super::{
    codec::RLPxCodec,
    handshake::{
        AckMessage, AuthMessage, LocalState, RemoteState, encrypt_message_with, receive_ack,
        receive_auth, sign_shared_secret,
    },
};
use crate::rlpx::{
    error::PeerConnectionError,
    message::{EthCapVersion, Message, SnapCapVersion},
    utils::{decompress_pubkey, ecdh_xchng, kdf, sha256, sha256_hmac},
};

type Aes128Ctr128BE = ctr::Ctr128BE<aes::Aes128>;

#[allow(clippy::expect_used)]
fn key(byte: u8) -> SecretKey {
    SecretKey::from_byte_array(&[byte; 32]).expect("valid secret key")
}

/// One side's ephemeral key, nonce and handshake message.
type Side<'a> = (&'a SecretKey, H256, &'a [u8]);

#[allow(clippy::expect_used)]
fn codec(
    (local_key, local_nonce, local_init): Side,
    (remote_key, remote_nonce, remote_init): Side,
    eth_version: EthCapVersion,
    snap_version: Option<SnapCapVersion>,
) -> RLPxCodec {
    let hashed_nonces = keccak_hash([H256([4; 32]).0, H256([3; 32]).0].concat());
    RLPxCodec::new(
        &LocalState {
            nonce: local_nonce,
            ephemeral_key: *local_key,
            init_message: local_init.to_vec(),
        },
        &RemoteState {
            public_key: H512::zero(),
            nonce: remote_nonce,
            ephemeral_key: remote_key.public_key(secp256k1::SECP256K1),
            init_message: remote_init.to_vec(),
        },
        hashed_nonces,
        Arc::new(RwLock::new(eth_version)),
        Arc::new(RwLock::new(snap_version)),
    )
    .expect("codec from constant keys")
}

/// Both ends of one established RLPx session with fixed keys and nonces.
pub struct FrameHarness {
    /// The node under test: decodes what the peer sends.
    local: RLPxCodec,
    /// The peer: seals the fuzzer's frames.
    peer: RLPxCodec,
}

impl FrameHarness {
    pub fn new(eth_version: EthCapVersion, snap_version: Option<SnapCapVersion>) -> Self {
        let (key_a, key_b) = (key(1), key(2));
        let (nonce_a, nonce_b) = (H256([3; 32]), H256([4; 32]));
        let (init_a, init_b) = (vec![5; 8], vec![6; 8]);
        Self {
            local: codec(
                (&key_a, nonce_a, &init_a),
                (&key_b, nonce_b, &init_b),
                eth_version,
                snap_version,
            ),
            peer: codec(
                (&key_b, nonce_b, &init_b),
                (&key_a, nonce_a, &init_a),
                eth_version,
                snap_version,
            ),
        }
    }

    /// The 16-byte frame header the encoder writes for a body of `len` bytes, with the 13
    /// bytes after the frame size replaced by `header_data`.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    pub fn header_for(len: usize, header_data: [u8; 13]) -> [u8; 16] {
        let mut header = [0; 16];
        header[..3].copy_from_slice(&len.to_be_bytes()[size_of::<usize>() - 3..]);
        header[3..].copy_from_slice(&header_data);
        header
    }

    /// Encrypts and MACs `header` and `body` as the peer would. The header is not checked
    /// against the body, so its frame size may lie.
    #[allow(clippy::expect_used)]
    pub fn seal(&mut self, header: [u8; 16], body: Vec<u8>) -> Vec<u8> {
        let mut wire = BytesMut::new();
        self.peer
            .seal_frame(header.to_vec(), body, &mut wire)
            .expect("seal frame");
        wire.to_vec()
    }

    /// Marks `id` as a request the node sent, so a response carrying it is decoded in full.
    pub fn expect_response(&mut self, id: u64) {
        self.local.expect_response(id);
    }

    /// One call of the node's frame decoder, as `Framed` makes it on every read.
    pub fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Message>, PeerConnectionError> {
        self.local.decode(src)
    }
}

/// Which handshake message the node is reading.
#[derive(Debug, Clone, Copy)]
pub enum HandshakeKind {
    /// The node is the recipient and reads the initiator's auth.
    Auth,
    /// The node is the initiator and reads the recipient's ack.
    Ack,
}

/// The node's side of an RLPx handshake, with a fixed static key.
pub struct HandshakeHarness {
    static_key: SecretKey,
    peer_static_key: SecretKey,
    peer_ephemeral_key: SecretKey,
    message_key: SecretKey,
    runtime: tokio::runtime::Runtime,
}

impl Default for HandshakeHarness {
    fn default() -> Self {
        Self::new()
    }
}

impl HandshakeHarness {
    #[allow(clippy::expect_used)]
    pub fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        Self {
            static_key: key(7),
            peer_static_key: key(8),
            peer_ephemeral_key: key(9),
            message_key: key(10),
            runtime,
        }
    }

    fn static_public_key(&self) -> PublicKey {
        self.static_key.public_key(secp256k1::SECP256K1)
    }

    /// A well-formed, correctly signed auth body (before ECIES), the start of a real handshake.
    #[allow(clippy::expect_used)]
    pub fn auth_body(&self, nonce: [u8; 32]) -> Vec<u8> {
        let nonce = H256(nonce);
        let shared = ecdh_xchng(&self.peer_static_key, &self.static_public_key())
            .expect("static shared secret");
        let signature =
            sign_shared_secret(shared.into(), nonce, &self.peer_ephemeral_key).expect("signature");
        let public_key = decompress_pubkey(&self.peer_static_key.public_key(secp256k1::SECP256K1));
        AuthMessage::new(signature, public_key, nonce).encode_to_vec()
    }

    /// A well-formed ack body (before ECIES).
    pub fn ack_body(&self, nonce: [u8; 32]) -> Vec<u8> {
        let ephemeral =
            decompress_pubkey(&self.peer_ephemeral_key.public_key(secp256k1::SECP256K1));
        AckMessage::new(ephemeral, H256(nonce)).encode_to_vec()
    }

    /// ECIES-encrypts `body` to the node's static key in the EIP-8 format: a two-byte size
    /// prefix that the MAC also covers, then `padding` zero bytes after the body.
    pub fn seal_eip8(&self, body: Vec<u8>, padding: usize, iv: [u8; 16]) -> Vec<u8> {
        encrypt_message_with(
            &self.static_public_key(),
            body,
            padding,
            &self.message_key,
            H128(iv),
        )
        // Bodies too long for the two-byte size prefix cannot be sealed; send them raw.
        .unwrap_or_default()
    }

    /// ECIES-encrypts `body` to the node's static key in the pre-EIP-8 format: no size
    /// prefix, and a MAC over the ciphertext alone.
    pub fn seal_pre_eip8(&self, body: &[u8], iv: [u8; 16]) -> Vec<u8> {
        let Ok(secret) = ecdh_xchng(&self.message_key, &self.static_public_key()) else {
            return Vec::new();
        };
        let mut keys = [0; 32];
        if kdf(&secret, &mut keys).is_err() {
            return Vec::new();
        }
        let mac_key = sha256(&keys[16..]);
        let mut ciphertext = body.to_vec();
        {
            use aes::cipher::{KeyIvInit as _, StreamCipher as _};
            let Ok(mut cipher) = Aes128Ctr128BE::new_from_slices(&keys[..16], &iv) else {
                return Vec::new();
            };
            cipher.apply_keystream(&mut ciphertext);
        }
        let Ok(mac) = sha256_hmac(&mac_key, &[&iv, &ciphertext], &[]) else {
            return Vec::new();
        };
        let mut wire = self
            .message_key
            .public_key(secp256k1::SECP256K1)
            .serialize_uncompressed()
            .to_vec();
        wire.extend_from_slice(&iv);
        wire.extend_from_slice(&ciphertext);
        wire.extend_from_slice(&mac);
        wire
    }

    /// Reads one handshake message from `wire` as the node does on a fresh connection, then,
    /// if it is accepted, derives the session codec from it.
    pub fn receive(&self, kind: HandshakeKind, wire: &[u8]) -> Result<(), PeerConnectionError> {
        let remote = self.runtime.block_on(async {
            match kind {
                HandshakeKind::Auth => receive_auth(&self.static_key, wire).await,
                HandshakeKind::Ack => {
                    let peer =
                        decompress_pubkey(&self.peer_static_key.public_key(secp256k1::SECP256K1));
                    receive_ack(&self.static_key, peer, wire).await
                }
            }
        })?;
        let local = LocalState {
            nonce: H256([11; 32]),
            ephemeral_key: key(12),
            init_message: vec![13; 8],
        };
        let hashed_nonces = keccak_hash([local.nonce.0, remote.nonce.0].concat());
        RLPxCodec::new(
            &local,
            &remote,
            hashed_nonces,
            Arc::new(RwLock::new(EthCapVersion::V68)),
            Arc::new(RwLock::new(None)),
        )?;
        Ok(())
    }
}

/// Lists every [`Message`] variant once: generates [`message_variant`], a `match` with no
/// wildcard arm, and [`MESSAGE_VARIANTS`] from the same list. A new variant does not
/// compile until it is added here, and the fuzz crate's coverage test then fails until
/// [`sample_messages`] and the checked-in seeds reach it through the real dispatch.
macro_rules! message_variants {
    ($($variant:ident),+ $(,)?) => {
        /// The name of `message`'s variant.
        pub fn message_variant(message: &Message) -> &'static str {
            match message {
                $(Message::$variant(_) => stringify!($variant),)+
                #[cfg(feature = "l2")]
                Message::L2(_) => "L2",
            }
        }

        /// Every [`Message`] variant the fuzz targets must reach (the `l2` based
        /// capability is not built into them).
        pub const MESSAGE_VARIANTS: &[&str] = &[$(stringify!($variant)),+];
    };
}

message_variants!(
    Hello,
    Disconnect,
    Ping,
    Pong,
    Status68,
    Status69,
    Status70,
    Status71,
    Status72,
    GetBlockHeaders,
    BlockHeaders,
    Transactions,
    GetBlockBodies,
    BlockBodies,
    NewPooledTransactionHashes,
    GetPooledTransactions,
    PooledTransactions,
    NewPooledTransactionHashes72,
    PooledTransactions72,
    GetCells,
    Cells,
    GetReceipts68,
    GetReceipts69,
    GetReceipts70,
    Receipts68,
    Receipts69,
    Receipts70,
    BlockRangeUpdate,
    GetBlockAccessLists,
    BlockAccessLists,
    GetAccountRange,
    AccountRange,
    GetStorageRanges,
    StorageRanges,
    GetByteCodes,
    ByteCodes,
    GetTrieNodes,
    TrieNodes,
    Snap2GetBlockAccessLists,
    Snap2BlockAccessLists,
);

/// Checks that the transactions `message` holds take no more memory than was measured from their
/// encoding, which is what a message is held to before it is decoded. Like the measure, it leaves
/// out the bytes and hashes they hold.
#[allow(clippy::arithmetic_side_effects)]
pub fn check_transactions_memory(message: &Message) {
    use crate::rlpx::eth::decoded_memory::transactions_memory;
    use ethrex_common::types::Transaction;
    use ethrex_rlp::encode::RLPEncode;

    fn memory<T>(list: &Vec<T>) -> usize {
        list.capacity() * size_of::<T>()
    }
    let lists: Vec<&Vec<Transaction>> = match message {
        Message::Transactions(message) => vec![&message.transactions],
        Message::BlockBodies(message) => {
            let bodies = message.block_bodies.iter();
            bodies.map(|body| &body.transactions).collect()
        }
        _ => return,
    };
    for transactions in lists {
        let nested = transactions.iter().map(|transaction| match transaction {
            Transaction::LegacyTransaction(_) => 0,
            Transaction::EIP2930Transaction(tx) => memory(&tx.access_list),
            Transaction::EIP1559Transaction(tx) => memory(&tx.access_list),
            Transaction::EIP4844Transaction(tx) => memory(&tx.access_list),
            Transaction::EIP7702Transaction(tx) => {
                memory(&tx.access_list) + memory(&tx.authorization_list)
            }
            Transaction::FrameTransaction(tx) => memory(&tx.frames) + memory(&tx.signatures),
            Transaction::PrivilegedL2Transaction(tx) => memory(&tx.access_list),
            Transaction::FeeTokenTransaction(tx) => memory(&tx.access_list),
        });
        let held = memory(transactions) + nested.sum::<usize>();
        let measured = transactions_memory(&transactions.encode_to_vec());
        assert!(
            held <= measured,
            "transactions take {held} bytes, and {measured} were measured before decoding them"
        );
    }
}

/// Every eth capability version the node speaks. The `match` has no wildcard, so a new
/// version does not compile until it is listed.
pub fn eth_versions() -> Vec<EthCapVersion> {
    let all = [
        EthCapVersion::V68,
        EthCapVersion::V69,
        EthCapVersion::V70,
        EthCapVersion::V71,
        EthCapVersion::V72,
    ];
    for version in all {
        match version {
            EthCapVersion::V68
            | EthCapVersion::V69
            | EthCapVersion::V70
            | EthCapVersion::V71
            | EthCapVersion::V72 => {}
        }
    }
    all.to_vec()
}

/// Every snap negotiation outcome, `None` for no snap. Exhaustive like [`eth_versions`].
pub fn snap_versions() -> Vec<Option<SnapCapVersion>> {
    let all = [None, Some(SnapCapVersion::V1), Some(SnapCapVersion::V2)];
    for version in all {
        match version {
            None | Some(SnapCapVersion::V1) | Some(SnapCapVersion::V2) => {}
        }
    }
    all.to_vec()
}

/// One well-formed message of every variant, built with the node's own types so the fuzz
/// seeds are what the node's encoder writes. Encode one with [`Message::encode`] under the
/// eth version that carries it.
pub fn sample_messages() -> Vec<Message> {
    use crate::rlpx::{
        eth::{
            block_access_lists::{BlockAccessLists, GetBlockAccessLists},
            blocks::{BlockBodies, BlockHeaders, GetBlockBodies, GetBlockHeaders, HashOrNumber},
            cells::{Cells, GetCells},
            eth68::status::StatusMessage68,
            eth72::{
                status::StatusMessage72,
                transactions::{NewPooledTransactionHashes72, PooledTransactions72},
            },
            receipts::{GetReceipts, GetReceipts70, Receipts68, Receipts69, Receipts70},
            status::{StatusDataPost68, StatusMessage69, StatusMessage70, StatusMessage71},
            transactions::{
                GetPooledTransactions, NewPooledTransactionHashes, PooledTransactions, Transactions,
            },
            update::BlockRangeUpdate,
        },
        p2p::{
            Capability, DisconnectMessage, DisconnectReason, HelloMessage, PingMessage, PongMessage,
        },
        snap::{
            AccountRange, AccountRangeUnit, ByteCodes, GetAccountRange, GetByteCodes,
            GetStorageRanges, GetTrieNodes, Snap2BlockAccessLists, Snap2GetBlockAccessLists,
            StorageRanges, StorageSlot, TrieNodes,
        },
    };
    use bytes::Bytes;
    use ethrex_common::{
        Address, H32, U256,
        types::{
            AccountState, AuthorizationTuple, BlockBody, BlockHeader, EIP1559Transaction,
            EIP7702Transaction, ForkId, Frame, FrameSignature, FrameTransaction, LegacyTransaction,
            P2PTransaction, Receipt, Transaction, TxType,
            block_access_list::{AccountChanges, BlockAccessList},
        },
    };

    let hash = |byte| H256([byte; 32]);
    let fork_id = ForkId {
        fork_hash: H32([0xfc, 0x64, 0xec, 0x04]),
        fork_next: 1_150_000,
    };
    let post68 = |eth_version| StatusDataPost68 {
        eth_version,
        network_id: 1,
        genesis: hash(0xd4),
        fork_id: fork_id.clone(),
        earliest_block: 0,
        latest_block: 21_000_000,
        latest_block_hash: hash(0xaa),
    };
    let legacy = Transaction::LegacyTransaction(LegacyTransaction::default());
    let eip1559 = Transaction::EIP1559Transaction(EIP1559Transaction::default());
    let eip7702 = Transaction::EIP7702Transaction(EIP7702Transaction {
        access_list: vec![(Address::repeat_byte(1), vec![hash(1)])],
        authorization_list: vec![AuthorizationTuple::default(); 3],
        ..Default::default()
    });
    let frame = Transaction::FrameTransaction(FrameTransaction {
        sender: Address::repeat_byte(1),
        frames: vec![Frame::default(); 3],
        signatures: vec![FrameSignature::default(); 20],
        blob_versioned_hashes: vec![hash(1)],
        ..Default::default()
    });
    let receipts = vec![vec![
        Receipt::new(TxType::Legacy, true, 21_000, vec![]),
        Receipt::new(TxType::EIP1559, false, 42_000, vec![]),
    ]];
    let bals = vec![
        Some(BlockAccessList::from_accounts(vec![AccountChanges::new(
            Address::from_low_u64_be(1),
        )])),
        None,
    ];
    let header = BlockHeader {
        number: 1,
        gas_limit: 30_000_000,
        ..Default::default()
    };
    let body = BlockBody {
        transactions: vec![
            legacy.clone(),
            eip1559.clone(),
            eip7702.clone(),
            frame.clone(),
        ],
        ..Default::default()
    };

    vec![
        Message::Hello(HelloMessage::new(
            vec![Capability::eth(68), Capability::snap(1)],
            key(1).public_key(secp256k1::SECP256K1),
            "ethrex/fuzz".to_string(),
        )),
        Message::Disconnect(DisconnectMessage::new(Some(DisconnectReason::UselessPeer))),
        Message::Ping(PingMessage {}),
        Message::Pong(PongMessage {}),
        Message::Status68(StatusMessage68 {
            eth_version: 68,
            network_id: 1,
            total_difficulty: U256::from(17_000_000_000_000_000_000_u128),
            block_hash: hash(0xaa),
            genesis: hash(0xd4),
            fork_id: fork_id.clone(),
        }),
        Message::Status69(StatusMessage69(post68(69))),
        Message::Status70(StatusMessage70 {
            eth_version: 70,
            network_id: 1,
            genesis: hash(0xd4),
            fork_id: fork_id.clone(),
            earliest_block: 0,
            latest_block: 21_000_000,
            latest_block_hash: hash(0xaa),
        }),
        Message::Status71(StatusMessage71(post68(71))),
        Message::Status72(StatusMessage72(post68(72))),
        Message::GetBlockHeaders(GetBlockHeaders {
            id: 1,
            startblock: HashOrNumber::Number(100),
            limit: 192,
            skip: 0,
            reverse: false,
        }),
        Message::BlockHeaders(BlockHeaders {
            id: 2,
            block_headers: vec![header.clone(), header],
        }),
        Message::Transactions(Transactions::new(vec![legacy, eip1559, eip7702, frame])),
        Message::GetBlockBodies(GetBlockBodies {
            id: 3,
            block_hashes: vec![hash(1), hash(2)],
        }),
        Message::BlockBodies(BlockBodies {
            id: 4,
            block_bodies: vec![body],
        }),
        Message::NewPooledTransactionHashes(NewPooledTransactionHashes::from_raw(
            Bytes::from_static(&[0, 2]),
            vec![110, 120],
            vec![hash(3), hash(4)],
        )),
        Message::GetPooledTransactions(GetPooledTransactions::new(5, vec![hash(3)])),
        Message::PooledTransactions(PooledTransactions::new(
            6,
            vec![P2PTransaction::LegacyTransaction(
                LegacyTransaction::default(),
            )],
        )),
        Message::NewPooledTransactionHashes72(NewPooledTransactionHashes72::from_raw(
            Bytes::from_static(&[3]),
            vec![131_000],
            vec![hash(5)],
            Some(u128::MAX),
        )),
        Message::PooledTransactions72(PooledTransactions72::new(
            7,
            vec![P2PTransaction::EIP1559Transaction(
                EIP1559Transaction::default(),
            )],
        )),
        Message::GetCells(GetCells::new(8, vec![hash(5)], 0b1011)),
        Message::Cells(Cells::new(9, vec![], vec![], 0)),
        Message::GetReceipts68(GetReceipts::new(10, vec![hash(6)])),
        Message::GetReceipts69(GetReceipts::new(11, vec![hash(6)])),
        Message::GetReceipts70(GetReceipts70::new(12, 0, vec![hash(6)])),
        Message::Receipts68(Receipts68::new(13, receipts.clone())),
        Message::Receipts69(Receipts69::new(14, receipts.clone())),
        Message::Receipts70(Receipts70::new(15, false, receipts)),
        Message::BlockRangeUpdate(BlockRangeUpdate {
            earliest_block: 0,
            latest_block: 21_000_000,
            latest_block_hash: hash(0xaa),
        }),
        Message::GetBlockAccessLists(GetBlockAccessLists::new(16, vec![hash(7), hash(8)])),
        Message::BlockAccessLists(BlockAccessLists::new(17, bals.clone())),
        Message::GetAccountRange(GetAccountRange {
            id: 18,
            root_hash: hash(9),
            starting_hash: H256::zero(),
            limit_hash: hash(0xff),
            response_bytes: 512 * 1024,
        }),
        Message::AccountRange(AccountRange {
            id: 19,
            accounts: vec![AccountRangeUnit {
                hash: hash(10),
                account: AccountState::default(),
            }],
            proof: vec![Bytes::from_static(&[0xc0])],
        }),
        Message::GetStorageRanges(GetStorageRanges {
            id: 20,
            root_hash: hash(9),
            account_hashes: vec![hash(10)],
            starting_hash: H256::zero(),
            limit_hash: hash(0xff),
            response_bytes: 512 * 1024,
        }),
        Message::StorageRanges(StorageRanges {
            id: 21,
            slots: vec![vec![StorageSlot {
                hash: hash(11),
                data: U256::from(7),
            }]],
            proof: vec![],
        }),
        Message::GetByteCodes(GetByteCodes {
            id: 22,
            hashes: vec![hash(12)],
            bytes: 512 * 1024,
        }),
        Message::ByteCodes(ByteCodes {
            id: 23,
            codes: vec![Bytes::from_static(&[0x60, 0x00, 0x60, 0x00, 0xf3])],
        }),
        Message::GetTrieNodes(GetTrieNodes {
            id: 24,
            root_hash: hash(9),
            paths: vec![vec![
                Bytes::from_static(&[0x01]),
                Bytes::from_static(&[0x02]),
            ]],
            bytes: 512 * 1024,
        }),
        Message::TrieNodes(TrieNodes {
            id: 25,
            nodes: vec![Bytes::from_static(&[0xc2, 0x80, 0x80])],
        }),
        Message::Snap2GetBlockAccessLists(Snap2GetBlockAccessLists {
            id: 26,
            block_hashes: vec![hash(7)],
            response_bytes: 2 * 1024 * 1024,
        }),
        Message::Snap2BlockAccessLists(Snap2BlockAccessLists { id: 27, bals }),
    ]
}

/// Number of headers in the chain [`HeadersHarness`] serves from.
pub const HEADER_CHAIN_LEN: u64 = 16;

/// Answers `GetBlockHeaders` the way a connection does (`GetBlockHeaders::fetch_headers_sync`),
/// from an in-memory chain of [`HEADER_CHAIN_LEN`] linked, canonical headers.
pub struct HeadersHarness {
    store: ethrex_storage::Store,
    runtime: tokio::runtime::Runtime,
}

impl Default for HeadersHarness {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadersHarness {
    #[allow(clippy::expect_used)]
    pub fn new() -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let store = runtime.block_on(crate::rlpx::eth::blocks::store_with_header_chain(
            HEADER_CHAIN_LEN,
        ));
        Self { store, runtime }
    }

    /// The canonical chain's block hashes, by number.
    pub fn hashes(&self) -> Vec<H256> {
        self.runtime.block_on(async {
            let mut hashes = Vec::new();
            for number in 0..HEADER_CHAIN_LEN {
                let hash = self.store.get_canonical_block_hash(number).await;
                hashes.push(hash.ok().flatten().unwrap_or_default());
            }
            hashes
        })
    }

    /// The headers the node sends back for `request`: those of `fetch_headers_sync`, the
    /// path a peer's request takes, checked against the async `fetch_headers` so the two
    /// implementations cannot drift apart unnoticed.
    #[allow(clippy::expect_used)]
    pub fn serve(
        &self,
        request: &crate::rlpx::eth::blocks::GetBlockHeaders,
    ) -> Vec<ethrex_common::types::BlockHeader> {
        let served = request
            .fetch_headers_sync(&self.store, &tokio_util::sync::CancellationToken::new())
            .expect("an uncancelled token never cancels the request");
        let fetched = self.runtime.block_on(request.fetch_headers(&self.store));
        assert!(
            served == fetched,
            "fetch_headers_sync and fetch_headers disagree on {request:?}"
        );
        served
    }
}
