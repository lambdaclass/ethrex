//! Regenerates the checked-in seed corpora under `fuzz/seeds/` from the repository's own
//! fixtures and the node's own encoders:
//!
//! - blocks, headers, bodies and transactions from `fixtures/blockchain/*.rlp`,
//! - real public-testnet (Hoodi) headers from `fixtures/cache/rpc_prover/*.json`,
//! - the encoded transactions in `crates/common/types/block.rs`'s tests,
//! - one message of every eth/snap/p2p variant under every version that carries it
//!   (`sample_messages`), as `p2p_message` inputs and as sealed `rlpx_frame` inputs,
//! - well-formed auth and ack bodies for `rlpx_handshake`,
//! - `GetBlockHeaders` requests by number and by hash for `block_headers`.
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
    Transaction, TxType, Withdrawal, WrappedEIP4844Transaction, block_access_list::BlockAccessList,
};
use ethrex_fuzz::{
    Receipts68Body, dispatchable_messages, encode_message, eth_version, rlp_selector,
};
use ethrex_p2p::rlpx::{
    connection::fuzzing::{
        HEADER_CHAIN_LEN, HandshakeHarness, HeadersHarness, message_variant, sample_messages,
    },
    eth::blocks::{GetBlockHeaders, HashOrNumber},
    message::RLPxMessage,
    utils::snappy_decompress,
};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};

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
}
