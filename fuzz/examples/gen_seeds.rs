//! Regenerates the checked-in seed corpora under `fuzz/seeds/` from the repository's own
//! fixtures and the node's own encoders:
//!
//! - blocks, headers, bodies and transactions from `fixtures/blockchain/*.rlp`,
//! - real public-testnet (Hoodi) headers from `fixtures/cache/rpc_prover/*.json`,
//! - the encoded transactions in `crates/common/types/block.rs`'s tests,
//! - one message of every eth/snap/p2p variant under every version that carries it
//!   (`sample_messages`), as `p2p_message` inputs and as sealed `rlpx_frame` inputs,
//! - well-formed auth and ack bodies for `rlpx_handshake`,
//! - `GetBlockHeaders` requests by number and by hash for `block_headers`,
//! - one packet of every discv4 and discv5 message, sealed by the target's harness, and the
//!   discv5 packet kinds (ordinary, WHOAREYOU, handshake with and without a record),
//! - node records (the node's own and the mainnet bootnodes' ENRs) and node URLs for `enr`,
//! - one request per JSON-RPC method of the router, with parameters taken from the target's
//!   in-memory chain, for `rpc_request`,
//! - one transaction of every type, a blob transaction with its sidecar among them, for
//!   `raw_transaction`.
//!
//! Run from `fuzz/`: `cargo run --example gen_seeds`. `tests/coverage.rs` fails when the
//! seeds miss a message or a type, which is the cue to rerun this.

use std::{
    fs,
    path::{Path, PathBuf},
};

use bytes::Bytes;
use ethereum_types::{Address, Bloom, H160, H256, H512, U256};
use ethrex_common::types::{
    AccountState, AuthorizationTuple, Block, BlockBody, BlockHeader, EIP1559Transaction,
    EIP2930Transaction, EIP4844Transaction, EIP7702Transaction, FeeTokenTransaction, ForkId,
    FrameTransaction, LegacyTransaction, Log, P2PTransaction, Receipt, ReceiptWithBloom,
    Transaction, TxType, Withdrawal, WrappedEIP4844Transaction,
    block_access_list::{
        AccountChanges, BalanceChange, BlockAccessList, CodeChange, NonceChange, SlotChange,
        StorageChange,
    },
};
use ethrex_common::types::{BYTES_PER_BLOB, BlobsBundle, TxKind};
use ethrex_fuzz::{
    Receipts68Body, dispatchable_messages, encode_message, eth_version, rlp_selector,
    rpc::{HARNESS_CHAIN_LEN, RPC_METHODS, RpcHarness, request_body, sign},
};
use ethrex_p2p::{
    discovery::fuzzing::{
        Discv4Harness, Discv5Harness, discv4_body, discv4_message_variant, discv4_sample_messages,
        discv5_message_variant, discv5_plaintext, discv5_sample_messages, enr_signer,
        sample_record,
    },
    rlpx::{
        connection::fuzzing::{
            HEADER_CHAIN_LEN, HandshakeHarness, HeadersHarness, message_variant, sample_messages,
        },
        eth::blocks::{GetBlockHeaders, HashOrNumber},
        message::RLPxMessage,
        utils::snappy_decompress,
    },
};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_rpc::types::payload::ExecutionPayload;

struct Seeds {
    dir: PathBuf,
}

impl Seeds {
    fn new(root: &Path, target: &str) -> Self {
        let dir = root.join("seeds").join(target);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create seed dir");
        Self { dir }
    }

    fn add(&self, name: &str, bytes: &[u8]) {
        fs::write(self.dir.join(name), bytes).expect("write seed");
    }
}

/// Writes `value`'s encoding behind the selector of the type it is spelled as.
macro_rules! rlp_seed {
    ($seeds:expr, $name:expr, $ty:ty, $value:expr) => {{
        let selector = rlp_selector(stringify!($ty))
            .unwrap_or_else(|| panic!("{} is not in RLP_TYPES", stringify!($ty)));
        let value: $ty = $value;
        let mut seed = vec![selector];
        seed.extend(value.encode_to_vec());
        $seeds.add(
            &format!(
                "{}-{}",
                stringify!($ty).replace([' ', '<', '>', '(', ')', ','], "_"),
                $name
            ),
            &seed,
        );
    }};
}

fn blocks(path: &Path, limit: usize) -> Vec<Block> {
    let Ok(data) = fs::read(path) else {
        return Vec::new();
    };
    let mut rest = data.as_slice();
    let mut blocks = Vec::new();
    while !rest.is_empty() && blocks.len() < limit {
        let Ok((block, next)) = Block::decode_unfinished(rest) else {
            break;
        };
        blocks.push(block);
        rest = next;
    }
    blocks
}

fn hoodi_headers(repo: &Path) -> Vec<Vec<u8>> {
    let dir = repo.join("fixtures/cache/rpc_prover");
    let mut headers = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(text) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        for header in json["witness"]["headers"].as_array().into_iter().flatten() {
            if let Some(bytes) = header
                .as_str()
                .and_then(|h| hex::decode(h.trim_start_matches("0x")).ok())
            {
                headers.push(bytes);
            }
        }
    }
    headers
}

/// The 0x-prefixed canonical transaction encodings in `block.rs`'s tests.
fn test_transactions(repo: &Path) -> Vec<Transaction> {
    let source = fs::read_to_string(repo.join("crates/common/types/block.rs")).unwrap_or_default();
    source
        .split('"')
        .filter(|s| s.starts_with("0x") && s.len() > 100)
        .filter_map(|s| hex::decode(&s[2..]).ok())
        .filter_map(|bytes| Transaction::decode_canonical(&bytes).ok())
        .collect()
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo = root.parent().expect("repo root");

    // rlp_decode / rlp_roundtrip share one corpus.
    let rlp = Seeds::new(root, "rlp_decode");
    let mut chain = blocks(&repo.join("fixtures/blockchain/chain.rlp"), 16);
    chain.extend(blocks(&repo.join("fixtures/blockchain/l2-loadtest.rlp"), 2));
    let mut txs = test_transactions(repo);
    for (i, block) in chain.iter().enumerate() {
        rlp_seed!(rlp, i, Block, block.clone());
        rlp_seed!(rlp, i, BlockHeader, block.header.clone());
        rlp_seed!(rlp, i, BlockBody, block.body.clone());
        if !block.body.transactions.is_empty() {
            rlp_seed!(rlp, i, Vec<Transaction>, block.body.transactions.clone());
        }
        txs.extend(block.body.transactions.iter().take(2).cloned());
        for (j, withdrawal) in block.body.withdrawals.iter().flatten().take(2).enumerate() {
            rlp_seed!(rlp, format!("{i}-{j}"), Withdrawal, withdrawal.clone());
        }
    }
    rlp_seed!(
        rlp,
        "chain",
        Vec<BlockHeader>,
        chain.iter().take(4).map(|b| b.header.clone()).collect()
    );
    for (i, header) in hoodi_headers(repo).iter().enumerate() {
        let mut seed = vec![rlp_selector("BlockHeader").expect("BlockHeader")];
        seed.extend_from_slice(header);
        rlp.add(&format!("BlockHeader-hoodi-{i}"), &seed);
    }
    let canonical_selector = 0; // `decode_only` reads selector % 8 == 0 as `decode_canonical`
    for (i, tx) in txs.iter().enumerate() {
        rlp_seed!(rlp, i, Transaction, tx.clone());
        let mut canonical = vec![canonical_selector];
        canonical.extend(tx.encode_canonical_to_vec());
        rlp.add(&format!("canonical-{i}"), &canonical);
        match tx {
            Transaction::LegacyTransaction(t) => {
                rlp_seed!(rlp, i, LegacyTransaction, t.clone());
                rlp_seed!(
                    rlp,
                    i,
                    P2PTransaction,
                    P2PTransaction::LegacyTransaction(t.clone())
                );
            }
            Transaction::EIP2930Transaction(t) => {
                rlp_seed!(rlp, i, EIP2930Transaction, t.clone());
                rlp_seed!(
                    rlp,
                    i,
                    P2PTransaction,
                    P2PTransaction::EIP2930Transaction(t.clone())
                );
            }
            Transaction::EIP1559Transaction(t) => {
                rlp_seed!(rlp, i, EIP1559Transaction, t.clone());
                rlp_seed!(
                    rlp,
                    i,
                    P2PTransaction,
                    P2PTransaction::EIP1559Transaction(t.clone())
                );
            }
            Transaction::EIP4844Transaction(t) => rlp_seed!(rlp, i, EIP4844Transaction, t.clone()),
            Transaction::EIP7702Transaction(t) => rlp_seed!(rlp, i, EIP7702Transaction, t.clone()),
            _ => {}
        }
    }
    // Typed transactions no fixture carries, from their defaults.
    rlp_seed!(rlp, "default", EIP2930Transaction, Default::default());
    rlp_seed!(rlp, "default", EIP1559Transaction, Default::default());
    rlp_seed!(rlp, "default", EIP4844Transaction, Default::default());
    rlp_seed!(rlp, "default", EIP7702Transaction, Default::default());
    rlp_seed!(rlp, "default", FeeTokenTransaction, Default::default());
    rlp_seed!(rlp, "default", FrameTransaction, Default::default());
    rlp_seed!(rlp, "default", LegacyTransaction, Default::default());
    rlp_seed!(
        rlp,
        "default",
        Transaction,
        Transaction::EIP7702Transaction(Default::default())
    );
    rlp_seed!(
        rlp,
        "default",
        P2PTransaction,
        P2PTransaction::EIP7702Transaction(Default::default())
    );
    rlp_seed!(
        rlp,
        "default",
        Vec<Transaction>,
        vec![Transaction::EIP4844Transaction(Default::default())]
    );
    rlp_seed!(
        rlp,
        "default",
        WrappedEIP4844Transaction,
        WrappedEIP4844Transaction {
            tx: Default::default(),
            wrapper_version: Some(1),
            blobs_bundle: Default::default(),
        }
    );
    rlp_seed!(rlp, "default", BlockHeader, Default::default());
    rlp_seed!(rlp, "default", BlockBody, Default::default());
    rlp_seed!(rlp, "default", Block, Default::default());
    rlp_seed!(rlp, "default", Vec<BlockHeader>, vec![Default::default()]);
    rlp_seed!(
        rlp,
        "x",
        Withdrawal,
        Withdrawal {
            index: 7,
            validator_index: 1_000_000,
            address: Address::repeat_byte(0x77),
            amount: 32_000_000_000,
        }
    );
    rlp_seed!(rlp, "default", AuthorizationTuple, Default::default());
    rlp_seed!(rlp, "default", AccountState, Default::default());
    rlp_seed!(rlp, "default", ForkId, Default::default());
    rlp_seed!(rlp, "default", BlockAccessList, Default::default());
    // Every nested list filled, with values and lists on both sides of the 55-byte limit of a
    // short RLP item: the encoder adds up the lengths of all levels from their fields.
    let account = |byte: u8, code_len: usize| {
        AccountChanges::new(Address::repeat_byte(byte))
            .with_storage_changes(vec![
                SlotChange::with_changes(U256::one(), vec![StorageChange::new(0, U256::zero())]),
                SlotChange::with_changes(
                    U256::MAX,
                    vec![
                        StorageChange::new(127, U256::from(128)),
                        StorageChange::new(u32::MAX, U256::MAX),
                    ],
                ),
            ])
            .with_storage_reads(vec![U256::zero(), U256::from(127), U256::from(128)])
            .with_balance_changes(vec![BalanceChange::new(1, U256::MAX)])
            .with_nonce_changes(vec![
                NonceChange::new(1, 1),
                NonceChange::new(128, u64::MAX),
            ])
            .with_code_changes(vec![CodeChange::new(2, vec![0x5b; code_len].into())])
    };
    rlp_seed!(
        rlp,
        "nested",
        BlockAccessList,
        BlockAccessList::from_accounts(vec![
            account(0x11, 0),
            account(0x22, 55),
            account(0x33, 56),
            AccountChanges::new(Address::repeat_byte(0x44)),
        ])
    );
    let log = Log {
        address: H160::from_low_u64_be(0xdead),
        topics: vec![H256::repeat_byte(0xdd), H256::repeat_byte(0x01)],
        data: Bytes::from_static(&[0; 64]),
    };
    rlp_seed!(rlp, "transfer", Log, log.clone());
    for tx_type in [
        TxType::Legacy,
        TxType::EIP2930,
        TxType::EIP1559,
        TxType::EIP4844,
        TxType::EIP7702,
    ] {
        let name = format!("{tx_type:?}");
        rlp_seed!(
            rlp,
            &name,
            Receipt,
            Receipt::new(tx_type, true, 21_000, vec![log.clone()])
        );
        rlp_seed!(
            rlp,
            &name,
            ReceiptWithBloom,
            ReceiptWithBloom::new(tx_type, false, 42_000, vec![log.clone()])
        );
    }
    let receipt = |tx_type, logs| Receipt::new(tx_type, true, 21_000, logs);
    rlp_seed!(
        rlp,
        "mixed",
        Receipts68Body,
        Receipts68Body {
            id: 7,
            receipts: vec![
                vec![
                    receipt(TxType::Legacy, vec![log.clone()]),
                    receipt(TxType::EIP1559, vec![]),
                    receipt(TxType::EIP4844, vec![log.clone()]),
                ],
                vec![],
                vec![receipt(TxType::EIP7702, vec![])],
            ],
        }
    );
    for (name, value) in [("0", 0u64), ("127", 127), ("128", 128), ("max", u64::MAX)] {
        rlp_seed!(rlp, name, u8, value as u8);
        rlp_seed!(rlp, name, u16, value as u16);
        rlp_seed!(rlp, name, u32, value as u32);
        rlp_seed!(rlp, name, u64, value);
        rlp_seed!(rlp, name, u128, u128::from(value) << 64 | u128::from(value));
        rlp_seed!(rlp, name, usize, value as usize);
        rlp_seed!(rlp, name, U256, U256::from(value) << 192);
    }
    rlp_seed!(rlp, "true", bool, true);
    rlp_seed!(rlp, "false", bool, false);
    rlp_seed!(rlp, "x", H256, H256::repeat_byte(0x11));
    rlp_seed!(rlp, "x", Address, Address::repeat_byte(0x22));
    rlp_seed!(rlp, "x", H512, H512::repeat_byte(0x33));
    rlp_seed!(rlp, "x", Bloom, Bloom::repeat_byte(0x44));
    rlp_seed!(rlp, "short", Bytes, Bytes::from_static(b"ethrex"));
    rlp_seed!(rlp, "long", Bytes, Bytes::from(vec![0xab; 300]));
    rlp_seed!(rlp, "x", String, "ethrex/v33".to_string());
    rlp_seed!(rlp, "x", Vec<u64>, vec![0, 1, 0x7f, 0x80, u64::MAX]);
    rlp_seed!(
        rlp,
        "x",
        Vec<Bytes>,
        vec![
            Bytes::new(),
            Bytes::from_static(&[0]),
            Bytes::from(vec![1; 60])
        ]
    );
    rlp_seed!(
        rlp,
        "x",
        Vec<H256>,
        vec![H256::zero(), H256::repeat_byte(1)]
    );
    rlp_seed!(
        rlp,
        "x",
        Vec<Vec<U256>>,
        vec![vec![], vec![U256::one(), U256::MAX]]
    );
    rlp_seed!(rlp, "x", (u64, Vec<H256>), (7, vec![H256::repeat_byte(9)]));
    rlp_seed!(
        rlp,
        "x",
        (u8, Bytes, U256),
        (2, Bytes::from_static(b"abc"), U256::from(1000))
    );

    // p2p_message and rlpx_frame: every message the dispatch accepts, per version pair.
    let messages = Seeds::new(root, "p2p_message");
    let frames = Seeds::new(root, "rlpx_frame");
    for (eth, snap, variant) in dispatchable_messages() {
        let sample = sample_messages()
            .into_iter()
            .find(|m| message_variant(m) == variant)
            .expect("sample of a dispatchable variant");
        let (msg_id, payload) = encode_message(&sample, eth_version(eth)).expect("encodes");
        let name = format!("{variant}-eth{eth}-snap{snap}");
        let mut seed = vec![eth, snap, 0, msg_id];
        seed.extend_from_slice(&payload);
        messages.add(&name, &seed);
        // The same message with the payload left for the harness to compress.
        if let Ok(raw) = snappy_decompress(&payload) {
            let mut seed = vec![eth, snap, 1, msg_id];
            seed.extend(raw);
            messages.add(&format!("{name}-raw"), &seed);
        }
        // As one frame: kind 1 (the frame body as is), u16 length, rlp(id) || payload.
        let mut body = msg_id.encode_to_vec();
        body.extend_from_slice(&payload);
        let mut seed = vec![eth, snap, 0xff, 1];
        seed.extend((body.len() as u16).to_be_bytes());
        seed.extend(body);
        frames.add(&name, &seed);
    }

    // rlpx_handshake: well-formed auth and ack bodies in every mode the target has.
    let handshake = Seeds::new(root, "rlpx_handshake");
    let harness = HandshakeHarness::new();
    let iv = [0x5a; 16];
    for (mode, body, name) in [
        (0u8, harness.auth_body([0x01; 32]), "auth"),
        (1, harness.ack_body([0x02; 32]), "ack"),
    ] {
        let mut eip8 = vec![mode, 100];
        eip8.extend_from_slice(&iv);
        eip8.extend_from_slice(&body);
        handshake.add(&format!("eip8-{name}"), &eip8);

        let mut pre_eip8 = vec![mode + 2];
        pre_eip8.extend_from_slice(&iv);
        // The pre-EIP-8 bodies are fixed-size, not RLP: auth is
        // sig (65) || keccak(ephemeral) (32) || pubkey (64) || nonce (32) || 0 = 194 bytes,
        // ack is ephemeral (64) || nonce (32) || 0 = 97 bytes.
        pre_eip8.extend(vec![0x42; if mode == 0 { 194 } else { 97 }]);
        handshake.add(&format!("pre-eip8-{name}"), &pre_eip8);

        let mut raw = vec![mode + 4];
        raw.extend(harness.seal_eip8(body, 150, iv));
        handshake.add(&format!("raw-{name}"), &raw);
    }

    // block_headers: requests by number and by hash, in both directions, with ordinary
    // and extreme skips. Flag 1: the harness snappy-compresses the RLP body.
    let headers = Seeds::new(root, "block_headers");
    let hashes = HeadersHarness::new().hashes();
    let mut starts = vec![
        ("n0", HashOrNumber::Number(0)),
        ("nmid", HashOrNumber::Number(HEADER_CHAIN_LEN / 2)),
        ("nhead", HashOrNumber::Number(HEADER_CHAIN_LEN - 1)),
        ("nmax", HashOrNumber::Number(u64::MAX)),
    ];
    if let (Some(first), Some(last)) = (hashes.first(), hashes.last()) {
        starts.push(("hfirst", HashOrNumber::Hash(*first)));
        starts.push(("hhead", HashOrNumber::Hash(*last)));
    }
    for (name, start) in starts {
        for (skip_name, skip) in [("s0", 0), ("s1", 1), ("smax", u64::MAX)] {
            for reverse in [false, true] {
                let request = GetBlockHeaders::new(1, start, 4, skip, reverse);
                let mut compressed = Vec::new();
                request.encode(&mut compressed).expect("encode request");
                let mut seed = vec![1];
                seed.extend(snappy_decompress(&compressed).expect("own snappy"));
                headers.add(&format!("{name}-{skip_name}-{reverse}"), &seed);
            }
        }
    }

    discovery_seeds(root, repo);
    let harness = RpcHarness::new();
    rpc_seeds(root, &harness);
    raw_transaction_seeds(root, &harness);
}

fn discovery_seeds(root: &Path, repo: &Path) {
    // discv4_packet: mode 0 (sealed by the harness), mode 1 (the datagram as is).
    let discv4 = Seeds::new(root, "discv4_packet");
    let v4 = Discv4Harness::new();
    for message in discv4_sample_messages() {
        let variant = discv4_message_variant(&message);
        let body = discv4_body(&message);
        let mut sealed = vec![0];
        sealed.extend_from_slice(&body);
        discv4.add(&format!("sealed-{variant}"), &sealed);
        let mut raw = vec![1];
        raw.extend(v4.seal(&body));
        discv4.add(&format!("raw-{variant}"), &raw);
    }

    // discv5_packet: `mode || nonce || masking-iv || rest`.
    let discv5 = Seeds::new(root, "discv5_packet");
    let v5 = Discv5Harness::new();
    let nonce = [0x33; 12];
    let iv = [0x44; 16];
    let head = |mode: u8| {
        let mut seed = vec![mode];
        seed.extend_from_slice(&nonce);
        seed.extend_from_slice(&iv);
        seed
    };
    let record = v5.peer_record();
    for message in discv5_sample_messages() {
        let variant = discv5_message_variant(&message);
        let plaintext = discv5_plaintext(&message);
        let mut ordinary = head(0);
        ordinary.extend_from_slice(&plaintext);
        discv5.add(&format!("ordinary-{variant}"), &ordinary);
        let mut known = head(1);
        known.extend_from_slice(&plaintext);
        discv5.add(&format!("handshake-{variant}"), &known);
        let mut with_record = head(2);
        with_record.extend((record.len() as u16).to_be_bytes());
        with_record.extend_from_slice(&record);
        with_record.extend_from_slice(&plaintext);
        discv5.add(&format!("handshake-record-{variant}"), &with_record);
        let mut raw = vec![4];
        raw.extend(v5.seal_ordinary(nonce, iv, &plaintext));
        discv5.add(&format!("raw-{variant}"), &raw);
    }
    // A WHOAREYOU: flag 1, a 16-byte id-nonce and an 8-byte enr-seq, no message.
    let mut who_are_you = head(3);
    who_are_you.push(1);
    who_are_you.extend(24u16.to_be_bytes());
    who_are_you.extend([0x55; 16]);
    who_are_you.extend(7u64.to_be_bytes());
    discv5.add("whoareyou", &who_are_you);
    // An ordinary header with a message that is not encrypted, as a peer without the
    // session sends.
    let mut header = head(3);
    header.push(0);
    header.extend(32u16.to_be_bytes());
    header.extend(v5.peer_node_id().as_bytes());
    header.extend([0x66; 40]);
    discv5.add("header-ordinary", &header);

    // enr: mode 0 (as is), 1 (re-signed), 2 (a URL).
    let enr = Seeds::new(root, "enr");
    let own = sample_record(&enr_signer()).encode_to_vec();
    enr.add("own", &[&[0u8][..], &own].concat());
    // The same record with a corrupted signature: it verifies only once re-signed.
    let mut unsigned = own.clone();
    let (_, payload, _) = ethrex_rlp::decode::decode_rlp_item(&own).expect("an RLP list");
    // The signature is the record's first item, a 64-byte string: `0xb8 0x40 || bytes`.
    let signature_start = own.len() - payload.len() + 2;
    unsigned[signature_start..signature_start + 64].fill(0x11);
    enr.add("own-resigned", &[&[1u8][..], &unsigned].concat());
    let bootnodes = fs::read_to_string(repo.join("cmd/ethrex/networks/mainnet/bootnodes.json"))
        .expect("cmd/ethrex/networks/mainnet/bootnodes.json");
    let urls: Vec<String> = serde_json::from_str(&bootnodes).expect("a list of bootnode URLs");
    for (i, url) in urls.iter().enumerate() {
        let mut text = vec![2];
        text.extend_from_slice(url.as_bytes());
        enr.add(&format!("url-mainnet-{i}"), &text);
        if let Some(encoded) = url.strip_prefix("enr:") {
            let mut record = vec![0];
            record.extend(ethrex_common::base64::decode(encoded.as_bytes()));
            enr.add(&format!("mainnet-{i}"), &record);
        }
    }
    let enode = format!(
        "enode://{}@10.0.0.1:30303?discport=30301",
        hex::encode(Discv4Harness::new().peer_public_key())
    );
    let mut text = vec![2];
    text.extend_from_slice(enode.as_bytes());
    enr.add("url-enode", &text);

    // bytecode: where to cut the bytes in two codes (of 256), then the bytes.
    let bytecode = Seeds::new(root, "bytecode");
    bytecode.add("jumpdest", &[0, 0x60, 0x03, 0x56, 0x5b, 0x00]);
    let push32 = [&[0x7f][..], &[0x5b; 32]].concat();
    bytecode.add(
        "hidden-jumpdest",
        &[&[0, 0x60, 0x5b, 0x5b][..], &push32, &[0x5b, 0x00]].concat(),
    );
    bytecode.add(
        "truncated-push",
        &[128, 0x5b, 0x7f, 0x5b, 0x5b, 0x5b, 0x61, 0x00, 0x5b],
    );
    bytecode.add(
        "stale-bit",
        &[&[128][..], &[0x5b; 40], &[0x00; 40]].concat(),
    );
    bytecode.add(
        "shorter-second",
        &[&[224][..], &[0x5b; 70], &[0x60; 10]].concat(),
    );
    // The only jump destination of the first is far past the end of the second.
    bytecode.add(
        "far-stale-bit",
        &[&[253][..], &[0; 700], &[0x5b], &[0; 50], &[0x5b; 9]].concat(),
    );
    bytecode.add(
        "delegation",
        &[&[0, 0xef, 0x01, 0x00][..], &[0x5b; 20]].concat(),
    );
}

/// Parameters, as a JSON array, for one seed request to `method`, built from the values of
/// the harness's chain. Every method the router serves needs an entry: the generator
/// fails on one it does not know.
fn rpc_params(method: &str, chain: &Chain) -> Vec<String> {
    let Chain {
        block_hash,
        tx_hash,
        sender,
        payloads,
        beacon_root,
        parent_hash,
        raw_tx,
    } = chain;
    let block = r#""0x1""#;
    let call = format!(
        r#"{{"from":"{sender}","to":"0x000000000000000000000000000000000000beef","gas":"0x5208","value":"0x1","input":"0x"}}"#
    );
    let forkchoice = format!(
        r#"{{"headBlockHash":"{block_hash}","safeBlockHash":"{block_hash}","finalizedBlockHash":"{parent_hash}"}}"#
    );
    let attributes_v3 = format!(
        r#"{{"timestamp":"0xffffffff","prevRandao":"{parent_hash}","suggestedFeeRecipient":"{sender}","withdrawals":[],"parentBeaconBlockRoot":"{parent_hash}"}}"#
    );
    let root = format!(r#""{beacon_root}""#);
    let one = |param: String| vec![format!("[{param}]")];
    // One of the pairs of the harness's quote engine.
    let trade = r#""tokenIn":"0x0000000000000000000000000000000000000000","tokenOut":"0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48","amountIn":"0xde0b6b3a7640000""#;
    match method {
        "eth_chainId"
        | "eth_syncing"
        | "eth_blockNumber"
        | "eth_blobBaseFee"
        | "eth_gasPrice"
        | "eth_maxPriorityFeePerGas"
        | "eth_config"
        | "eth_capabilities"
        | "eth_newBlockFilter"
        | "eth_newPendingTransactionFilter"
        | "debug_chainConfig"
        | "debug_getBadBlocks"
        | "engine_exchangeCapabilities"
        | "engine_getClientVersionV1"
        | "admin_nodeInfo"
        | "admin_peers"
        | "admin_peerScores"
        | "admin_syncStatus"
        | "web3_clientVersion"
        | "net_version"
        | "net_listening"
        | "net_peerCount"
        | "txpool_content"
        | "txpool_status"
        | "txpool_inspect" => {
            let mut params = vec!["[]".to_string()];
            match method {
                "engine_exchangeCapabilities" => {
                    params = one(r#"["engine_newPayloadV4","engine_getPayloadV5"]"#.into())
                }
                "engine_getClientVersionV1" => params = one(
                    r#"{"code":"LH","name":"Lighthouse","version":"v8.0.0","commit":"0xfa4ff922"}"#
                        .into(),
                ),
                _ => {}
            }
            params
        }
        "eth_getBlockByNumber" => vec![format!("[{block},true]"), r#"["latest",false]"#.into()],
        "eth_getBlockByHash" => vec![format!(r#"["{block_hash}",true]"#)],
        "eth_getHeaderByNumber"
        | "eth_getBlockTransactionCountByNumber"
        | "eth_getUncleCountByBlockNumber"
        | "eth_getBlockReceipts"
        | "eth_getBlockAccessList"
        | "debug_getRawHeader"
        | "debug_getRawBlock"
        | "debug_getRawReceipts"
        | "debug_getRawBlockAccessList"
        | "debug_executionWitness" => {
            vec![format!("[{block}]"), r#"["pending"]"#.into()]
        }
        "eth_getHeaderByHash"
        | "eth_getBlockTransactionCountByHash"
        | "eth_getUncleCountByBlockHash"
        | "debug_executionWitnessByBlockHash" => one(format!(r#""{block_hash}""#)),
        "eth_getBalance" | "eth_getCode" | "eth_getTransactionCount" => {
            vec![
                format!(r#"["{sender}","latest"]"#),
                format!(r#"["{sender}",{block}]"#),
            ]
        }
        "eth_getStorageAt" => vec![format!(r#"["{sender}","0x0","latest"]"#)],
        "eth_getStorageValues" => vec![format!(r#"[{{"{sender}":["0x0","0x1"]}},"latest"]"#)],
        "eth_getRawTransactionByHash"
        | "eth_getTransactionByHash"
        | "eth_getTransactionReceipt"
        | "debug_getRawTransaction" => one(format!(r#""{tx_hash}""#)),
        "eth_getRawTransactionByBlockHashAndIndex" | "eth_getTransactionByBlockHashAndIndex" => {
            vec![format!(r#"["{block_hash}","0x0"]"#)]
        }
        "eth_getRawTransactionByBlockNumberAndIndex"
        | "eth_getTransactionByBlockNumberAndIndex" => vec![format!(r#"[{block},"0x1"]"#)],
        "eth_createAccessList" | "eth_estimateGas" => {
            vec![format!(r#"[{call},"latest"]"#)]
        }
        "eth_call" => vec![
            format!(r#"[{call},"latest"]"#),
            format!(
                r#"[{call},"latest",{{"{sender}":{{"balance":"0xff","code":"0x60016000f3"}}}},{{"number":"0x1234"}}]"#
            ),
        ],
        "eth_simulateV1" => vec![format!(
            r#"[{{"blockStateCalls":[{{"calls":[{call}]}}],"validation":false}},"latest"]"#
        )],
        "eth_callBundle" => vec![format!(
            r#"[{{"txs":["{raw_tx}"],"blockNumber":"0x4","stateBlockNumber":"latest"}}]"#
        )],
        "eth_feeHistory" => vec![r#"["0x4","latest",[25,75]]"#.into()],
        "eth_getLogs" | "eth_newFilter" => vec![
            format!(
                r#"[{{"fromBlock":"0x0","toBlock":"latest","address":["{sender}"],"topics":[null,["{parent_hash}"]]}}]"#
            ),
            format!(r#"[{{"blockHash":"{block_hash}"}}]"#),
        ],
        "eth_uninstallFilter" | "eth_getFilterChanges" | "eth_getFilterLogs" => {
            one(r#""0x1""#.into())
        }
        "eth_sendRawTransaction" => one(format!(r#""{raw_tx}""#)),
        "eth_getProof" => vec![format!(r#"["{sender}",["0x0"],"latest"]"#)],
        "testing_buildBlockV1" => vec![
            format!(r#"["{parent_hash}",{attributes_v3},[]]"#),
            format!(r#"["{parent_hash}",{attributes_v3},["{raw_tx}"],"0x65746872"]"#),
        ],
        "debug_setHead" => one(r#""0x3""#.into()),
        "debug_traceTransaction" => vec![
            format!(r#"["{tx_hash}"]"#),
            format!(
                r#"["{tx_hash}",{{"tracer":"callTracer","tracerConfig":{{"onlyTopCall":false,"withLog":true}}}}]"#
            ),
        ],
        "debug_traceBlockByNumber" => {
            vec![format!(
                r#"[{block},{{"tracer":"callTracer","timeout":"5s"}}]"#
            )]
        }
        "debug_traceBlockByHash" => {
            vec![format!(r#"["{block_hash}",{{"tracer":"prestateTracer"}}]"#)]
        }
        "debug_traceCall" => vec![format!(r#"[{call},"latest",{{"tracer":"callTracer"}}]"#)],
        "engine_forkchoiceUpdatedV1" | "engine_forkchoiceUpdatedV2" => {
            vec![format!("[{forkchoice},null]")]
        }
        "engine_forkchoiceUpdatedV3" => vec![
            format!("[{forkchoice},null]"),
            format!("[{forkchoice},{attributes_v3}]"),
        ],
        "engine_forkchoiceUpdatedV4" => vec![format!(
            r#"[{forkchoice},{{"timestamp":"0xffffffff","prevRandao":"{parent_hash}","suggestedFeeRecipient":"{sender}","withdrawals":[],"parentBeaconBlockRoot":"{parent_hash}","slotNumber":"0x1","targetGasLimit":"0x1c9c380"}}]"#
        )],
        "engine_newPayloadV1" => one(payloads[0].clone()),
        "engine_newPayloadV2" => one(payloads[1].clone()),
        "engine_newPayloadV3" => vec![format!("[{},[],{root}]", payloads[2])],
        "engine_newPayloadV4" | "engine_newPayloadWithWitnessV4" => vec![
            format!("[{},[],{root},[]]", payloads[3]),
            format!(r#"[{},[],{root},["0x01aa","0x02bb"]]"#, payloads[3]),
        ],
        "engine_newPayloadV5" | "engine_newPayloadWithWitnessV5" => {
            vec![format!("[{},[],{root},[]]", payloads[4])]
        }
        "engine_exchangeTransitionConfigurationV1" => vec![format!(
            r#"[{{"terminalTotalDifficulty":"0x0","terminalBlockHash":"{parent_hash}","terminalBlockNumber":"0x0"}}]"#
        )],
        "engine_getPayloadV1"
        | "engine_getPayloadV2"
        | "engine_getPayloadV3"
        | "engine_getPayloadV4"
        | "engine_getPayloadV5"
        | "engine_getPayloadV6" => one(r#""0x0000000000000001""#.into()),
        "engine_getPayloadBodiesByHashV1" | "engine_getPayloadBodiesByHashV2" => {
            one(format!(r#"["{block_hash}","{parent_hash}"]"#))
        }
        "engine_getPayloadBodiesByRangeV1" | "engine_getPayloadBodiesByRangeV2" => {
            vec![r#"["0x1","0x4"]"#.into()]
        }
        "engine_getBlobsV1" | "engine_getBlobsV2" | "engine_getBlobsV3" => {
            one(format!(r#"["{parent_hash}"]"#))
        }
        "engine_getBlobsV4" => vec![format!(
            r#"[["{parent_hash}"],"0x0000000000000000000000000000000f"]"#
        )],
        "admin_setLogLevel" => one(r#""info""#.into()),
        // Not dispatched by the target (`RPC_NOT_DISPATCHED`).
        "admin_addPeer" => Vec::new(),
        "web3_sha3" => one(r#""0x68656c6c6f""#.into()),
        "txpool_contentFrom" => one(format!(r#""{sender}""#)),
        "quote_pools" => vec!["[]".into()],
        "quote_exactInput" => one(format!("{{{trade}}}")),
        "quote_route" => vec![
            format!(r#"[{{{trade},"legCost":"0x1","makers":true}}]"#),
            format!(r#"[{{{trade},"gasPrice":"0x1","after":"pending"}}]"#),
        ],
        "quote_swap" => vec![
            format!(
                r#"[{{{trade},"sender":"{sender}","slippageBps":50,"deadline":4294967295,"makers":true}}]"#
            ),
            format!(r#"[{{{trade},"recipient":"{sender}","after":["{tx_hash}"]}}]"#),
        ],
        other => panic!("no seed parameters for {other}: add them to rpc_params"),
    }
}

/// Values of the RPC harness's chain the seeds refer to.
struct Chain {
    block_hash: String,
    tx_hash: String,
    sender: String,
    /// The block after the head as an execution payload (JSON), per Engine API version
    /// (`V1` to `V5`), and its parent beacon block root.
    payloads: [String; 5],
    beacon_root: String,
    parent_hash: String,
    /// A signed transaction from the funded account, hex.
    raw_tx: String,
}

fn rpc_seeds(root: &Path, harness: &RpcHarness) {
    let get = |body: String| harness.http(body);
    let block_1 = get(request_body("eth_getBlockByNumber", r#"["0x1",true]"#));
    let next = &harness.next_block;
    let payload = serde_json::to_value(ExecutionPayload::from_block(next.clone(), None))
        .expect("payload serializes");
    // Each Engine API version's payload carries the fields of its fork and no later ones.
    let version = |drop: &[&str]| {
        let mut payload = payload.clone();
        if let Some(fields) = payload.as_object_mut() {
            fields.retain(|key, _| !drop.contains(&key.as_str()));
        }
        payload.to_string()
    };
    let later = ["slotNumber", "blockAccessList"];
    let payloads = [
        version(&[&later[..], &["withdrawals", "blobGasUsed", "excessBlobGas"]].concat()),
        version(&[&later[..], &["blobGasUsed", "excessBlobGas"]].concat()),
        version(&later),
        version(&later),
        {
            let mut v5 = payload.clone();
            v5["blockAccessList"] = "0xc0".into();
            v5["slotNumber"] = "0x1".into();
            v5.to_string()
        },
    ];
    let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id: harness.chain_id,
        nonce: 3 * HARNESS_CHAIN_LEN,
        max_priority_fee_per_gas: U256::from(1_000_000_000u64),
        max_fee_per_gas: U256::from(10_000_000_000u64),
        gas_limit: 21_000,
        to: TxKind::Call(Address::repeat_byte(0xbe)),
        value: U256::one(),
        ..Default::default()
    });
    sign(&mut tx, &harness.funded_key, harness.chain_id);
    let chain = Chain {
        block_hash: block_1["result"]["hash"]
            .as_str()
            .expect("block 1 of the harness chain")
            .to_string(),
        tx_hash: block_1["result"]["transactions"][0]["hash"]
            .as_str()
            .expect("a transaction in block 1")
            .to_string(),
        sender: format!("{:#x}", harness.funded),
        payloads,
        beacon_root: format!(
            "{:#x}",
            next.header.parent_beacon_block_root.unwrap_or_default()
        ),
        parent_hash: format!("{:#x}", next.header.parent_hash),
        raw_tx: format!("0x{}", hex::encode(tx.encode_canonical_to_vec())),
    };
    let rpc = Seeds::new(root, "rpc_request");
    for method in RPC_METHODS {
        let ports: &[u8] = if method.starts_with("engine_") {
            &[1, 2]
        } else if method.starts_with("eth_") {
            &[0, 2]
        } else {
            &[0]
        };
        for (i, params) in rpc_params(method, &chain).iter().enumerate() {
            let body = request_body(method, params);
            for &port in ports {
                let mut seed = vec![port];
                seed.extend_from_slice(body.as_bytes());
                rpc.add(&format!("{method}-{i}-port{port}"), &seed);
            }
        }
    }
    // Batches, and bodies the router must refuse without dispatching.
    for (name, body) in [
        (
            "batch",
            format!(
                "[{},{}]",
                request_body("eth_blockNumber", "[]"),
                request_body(
                    "eth_getBalance",
                    &format!(r#"["{}","latest"]"#, chain.sender)
                )
            ),
        ),
        ("batch-empty", "[]".to_string()),
        ("not-json", "{\"jsonrpc\":".to_string()),
        (
            "no-params",
            r#"{"jsonrpc":"2.0","id":"x","method":"eth_getBalance"}"#.to_string(),
        ),
        // An empty parameter list, which every method's own arity check must reject.
        ("empty-params", request_body("eth_chainId", "[]")),
    ] {
        let mut seed = vec![0];
        seed.extend_from_slice(body.as_bytes());
        rpc.add(name, &seed);
    }
}

fn raw_transaction_seeds(root: &Path, harness: &RpcHarness) {
    let txs = Seeds::new(root, "raw_transaction");
    let add = |name: &str, bytes: Vec<u8>| {
        for mode in [0u8, 1] {
            let mut seed = vec![mode];
            seed.extend_from_slice(&bytes);
            txs.add(&format!("{name}-mode{mode}"), &seed);
        }
    };
    let chain_id = harness.context().storage.get_chain_config().chain_id;
    let to = TxKind::Call(Address::repeat_byte(0xbe));
    let legacy = LegacyTransaction {
        gas_price: U256::from(10_000_000_000u64),
        gas: 21_000,
        to: to.clone(),
        value: U256::one(),
        ..Default::default()
    };
    let access_list = vec![(Address::repeat_byte(0xbe), vec![H256::repeat_byte(1)])];
    let eip2930 = EIP2930Transaction {
        chain_id,
        gas_price: U256::from(10_000_000_000u64),
        gas_limit: 30_000,
        to: to.clone(),
        value: U256::one(),
        access_list: access_list.clone(),
        ..Default::default()
    };
    let eip1559 = EIP1559Transaction {
        chain_id,
        max_priority_fee_per_gas: U256::from(1_000_000_000u64),
        max_fee_per_gas: U256::from(10_000_000_000u64),
        gas_limit: 30_000,
        to: to.clone(),
        value: U256::one(),
        access_list: access_list.clone(),
        ..Default::default()
    };
    let eip4844 = EIP4844Transaction {
        chain_id,
        max_priority_fee_per_gas: U256::from(1_000_000_000u64),
        max_fee_per_gas: U256::from(10_000_000_000u64),
        max_fee_per_blob_gas: U256::from(10_000_000_000u64),
        gas: 30_000,
        to: Address::repeat_byte(0xbe),
        blob_versioned_hashes: vec![H256::repeat_byte(1)],
        ..Default::default()
    };
    let eip7702 = EIP7702Transaction {
        chain_id,
        max_priority_fee_per_gas: U256::from(1_000_000_000u64),
        max_fee_per_gas: U256::from(10_000_000_000u64),
        gas_limit: 60_000,
        to: Address::repeat_byte(0xbe),
        authorization_list: vec![AuthorizationTuple {
            chain_id: U256::from(chain_id),
            address: Address::repeat_byte(0xde),
            nonce: 1,
            y_parity: U256::zero(),
            r_signature: U256::one(),
            s_signature: U256::one(),
        }],
        ..Default::default()
    };
    // Signed by the funded account with its next nonce, so they pass signature recovery and
    // the balance and nonce checks.
    let signed = |tx: Transaction| {
        let mut tx = tx;
        let nonce = 3 * HARNESS_CHAIN_LEN;
        match &mut tx {
            Transaction::LegacyTransaction(t) => t.nonce = nonce,
            Transaction::EIP2930Transaction(t) => t.nonce = nonce,
            Transaction::EIP1559Transaction(t) => t.nonce = nonce,
            Transaction::EIP4844Transaction(t) => t.nonce = nonce,
            Transaction::EIP7702Transaction(t) => t.nonce = nonce,
            _ => {}
        }
        sign(&mut tx, &harness.funded_key, chain_id);
        tx
    };
    let p2p = |tx: P2PTransaction| tx.encode_canonical_to_vec();
    // A blob transaction with one blob, its commitment and its cell proofs (as of Osaka).
    let bundle = BlobsBundle::create_from_blobs(&vec![[0x00; BYTES_PER_BLOB]], Some(1))
        .expect("a zero blob has a commitment and proofs");
    let mut eip4844 = eip4844;
    eip4844.blob_versioned_hashes = bundle.generate_versioned_hashes();
    let Transaction::EIP4844Transaction(eip4844) = signed(Transaction::EIP4844Transaction(eip4844))
    else {
        unreachable!("signing keeps the type")
    };
    for (name, tx) in [
        ("legacy", Transaction::LegacyTransaction(legacy)),
        ("eip2930", Transaction::EIP2930Transaction(eip2930)),
        ("eip1559", Transaction::EIP1559Transaction(eip1559)),
        ("eip7702", Transaction::EIP7702Transaction(eip7702)),
    ] {
        add(name, signed(tx).encode_canonical_to_vec());
    }
    add(
        "fee-token",
        p2p(P2PTransaction::FeeTokenTransaction(FeeTokenTransaction {
            chain_id,
            ..Default::default()
        })),
    );
    add(
        "frame",
        p2p(P2PTransaction::FrameTransaction(FrameTransaction {
            chain_id,
            ..Default::default()
        })),
    );
    // A privileged (L2) transaction, which the RPC method must turn down.
    add(
        "privileged",
        Transaction::PrivilegedL2Transaction(Default::default()).encode_canonical_to_vec(),
    );
    // The blob transaction without its sidecar (not acceptable over RPC), and in the
    // network form.
    add(
        "eip4844-bare",
        Transaction::EIP4844Transaction(eip4844.clone()).encode_canonical_to_vec(),
    );
    add(
        "eip4844-wrapped",
        p2p(P2PTransaction::EIP4844TransactionWithBlobs(
            WrappedEIP4844Transaction {
                tx: eip4844,
                wrapper_version: Some(1),
                blobs_bundle: bundle,
            },
        )),
    );
}
