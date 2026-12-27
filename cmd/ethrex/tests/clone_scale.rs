//! Build and replay a large disposable datadir for timing Clone. Run in release mode,
//! with `CLONE_SCALE_DIR` naming an empty scratch directory:
//!
//! ```sh
//! cargo test --release -p ethrex --features ethrexdb --test clone_scale -- \
//!     --ignored --exact --nocapture generate
//! ```
//!
//! This writes `source/`, `genesis.json` and `anchors.txt` (number, hash and state root of
//! recent blocks). Clone it with the replay tail kept, then run `replay` with
//! `CLONE_SCALE_REPLAY` naming the copy. Mainnet has far more state and longer history.
#![cfg(all(target_os = "linux", feature = "ethrexdb"))]

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain,
    fork_choice::apply_fork_choice_with_deep_reorg,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H256, U256,
    types::{Block, EIP1559Transaction, Genesis, GenesisAccount, Transaction, TxKind},
    utils::keccak,
};
use ethrex_storage::{EngineType, Store, offline_import::HistoryArchive};
use rayon::prelude::*;
use secp256k1::{Message, SECP256K1, SecretKey};
use std::{collections::VecDeque, env, fs, path::PathBuf, sync::Arc, time::Instant};

const TRANSFERS: u64 = 1_000;
const FILLS: u64 = 4;
const SLOTS_PER_FILL: u64 = 1_000;
const DEPLOYMENTS: u64 = 2;
const CODE_BYTES: usize = 4096;
/// Transactions arrive in one block out of this many. The rest are empty.
const FULL_EVERY: u64 = 25;
/// The final blocks all carry transactions, so the replay tail has real work.
const FULL_TAIL: u64 = 256;
const FILLER: Address = ethrex_common::H160([0x42; 20]);

fn setting(name: &str, default: u64) -> u64 {
    env::var(name).map_or(default, |v| v.parse().unwrap())
}

fn signed(
    key: &SecretKey,
    chain_id: u64,
    nonce: u64,
    gas: u64,
    to: TxKind,
    data: Bytes,
) -> Transaction {
    let value = match to {
        TxKind::Call(to) if to != FILLER => U256::one(),
        _ => U256::zero(),
    };
    let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::from(1_000_000_000u64),
        max_fee_per_gas: U256::from(100_000_000_000u64),
        gas_limit: gas,
        to,
        value,
        data,
        ..Default::default()
    });
    let (payload, _) = tx.signing_payload().unwrap().unwrap();
    let (id, signature) = SECP256K1
        .sign_ecdsa_recoverable(&Message::from_digest(keccak(&payload).0), key)
        .serialize_compact();
    let Transaction::EIP1559Transaction(inner) = &mut tx else {
        unreachable!()
    };
    inner.signature_r = U256::from_big_endian(&signature[..32]);
    inner.signature_s = U256::from_big_endian(&signature[32..]);
    inner.signature_y_parity = U256::from(i32::from(id) as u64);
    tx
}

/// New accounts, new storage slots and new contracts, all unique across the chain.
fn transactions(key: &SecretKey, chain_id: u64, round: u64) -> Vec<Transaction> {
    let count = TRANSFERS + FILLS + DEPLOYMENTS;
    (0..count)
        .into_par_iter()
        .map(|i| {
            let nonce = round * count + i;
            let seed = keccak(nonce.to_be_bytes());
            if i < TRANSFERS {
                let to = Address::from_slice(&seed.as_bytes()[12..]);
                return signed(key, chain_id, nonce, 21_000, TxKind::Call(to), Bytes::new());
            }
            if i < TRANSFERS + FILLS {
                let start = 1 + (round * FILLS + i - TRANSFERS) * SLOTS_PER_FILL;
                let data = [start, start + SLOTS_PER_FILL].map(|n| U256::from(n).to_big_endian());
                let gas = 100_000 + 23_000 * SLOTS_PER_FILL;
                return signed(
                    key,
                    chain_id,
                    nonce,
                    gas,
                    TxKind::Call(FILLER),
                    data.concat().into(),
                );
            }
            // Return everything after these ten bytes as the runtime code.
            let size = (CODE_BYTES as u16).to_be_bytes();
            let mut code = vec![
                0x61, size[0], size[1], 0x80, 0x60, 10, 0x5f, 0x39, 0x5f, 0xf3,
            ];
            code.push(0);
            while code.len() < CODE_BYTES + 10 {
                let left = CODE_BYTES + 10 - code.len();
                code.extend_from_slice(&seed.as_bytes()[..left.min(32)]);
            }
            signed(key, chain_id, nonce, 2_000_000, TxKind::Create, code.into())
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "builds a multi-gigabyte database"]
async fn generate() {
    let dir = PathBuf::from(env::var("CLONE_SCALE_DIR").unwrap());
    let blocks = setting("CLONE_SCALE_BLOCKS", 100_000);
    let budget = setting("CLONE_SCALE_SECONDS", 3_600);
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/genesis/perf-ci.json"
    );
    let mut genesis = Genesis::try_from(std::path::Path::new(fixture)).unwrap();
    let key = SecretKey::from_slice(&[7; 32]).unwrap();
    let sender = Address::from_slice(
        &keccak(&key.public_key(SECP256K1).serialize_uncompressed()[1..])[12..],
    );
    genesis.gas_limit = 500_000_000;
    let account = |code: &'static [u8], balance| GenesisAccount {
        code: Bytes::from_static(code),
        storage: Default::default(),
        balance,
        nonce: 0,
    };
    genesis
        .alloc
        .insert(sender, account(&[], U256::one() << 120));
    // for i in calldata[0]..calldata[1] { sstore(i, i) }
    genesis.alloc.insert(
        FILLER,
        account(
            &[
                0x5f, 0x35, 0x60, 0x20, 0x35, 0x5b, 0x80, 0x82, 0x10, 0x60, 0x0d, 0x57, 0x00, 0x5b,
                0x90, 0x80, 0x80, 0x55, 0x60, 0x01, 0x01, 0x90, 0x60, 0x05, 0x56,
            ],
            U256::zero(),
        ),
    );
    fs::write(
        dir.join("genesis.json"),
        serde_json::to_vec(&genesis).unwrap(),
    )
    .unwrap();

    let mut store = Store::new(dir.join("source"), EngineType::EthrexDbPureRust).unwrap();
    store.add_initial_state(genesis.clone()).await.unwrap();
    let chain = Arc::new(Blockchain::default_with_store(store.clone()));
    let chain_id = genesis.config.chain_id;
    let mut parent = genesis.get_block().header;
    let genesis_hash = parent.hash();
    let mut recent = VecDeque::from([(0, genesis_hash, parent.state_root)]);
    let (start, mut round, mut last, mut cut) = (Instant::now(), 0, blocks, false);
    let mut number = 0;
    while number < last {
        number += 1;
        if !cut && start.elapsed().as_secs() > budget {
            cut = true;
            last = blocks.min(number + FULL_TAIL);
            println!("time budget reached at block {number}, stopping at {last}");
        }
        let txs = if number.is_multiple_of(FULL_EVERY) || number + FULL_TAIL > last {
            round += 1;
            transactions(&key, chain_id, round - 1)
        } else {
            vec![]
        };
        let count = txs.len();
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 12,
            fee_recipient: Address::repeat_byte(1),
            random: H256::zero(),
            withdrawals: Some(vec![]),
            beacon_root: Some(keccak(number.to_be_bytes())),
            slot_number: None,
            version: 3,
            elasticity_multiplier: 2,
            gas_ceil: parent.gas_limit,
        };
        let payload = create_payload(&args, &store, Bytes::new()).unwrap();
        let block = chain
            .build_payload_with_transactions(payload, txs)
            .unwrap()
            .payload;
        assert_eq!(block.body.transactions.len(), count);
        parent = block.header.clone();
        chain.add_block(block).unwrap();
        recent.push_back((number, parent.hash(), parent.state_root));
        if recent.len() > 1_000 {
            recent.pop_front();
        }
        // Finality trails the head, as on a live network.
        let finalized = recent[recent.len().saturating_sub(300)].1;
        apply_fork_choice_with_deep_reorg(&chain, parent.hash(), finalized, finalized)
            .await
            .unwrap();
        if count != 0 {
            // A revert would leave less state than reported below.
            let receipts = store.get_receipts_for_block(&parent.hash()).await.unwrap();
            assert!(receipts.iter().all(|r| r.succeeded), "revert in #{number}");
        }
        if number.is_multiple_of(5_000) {
            println!("block {number}, {round} full, {:.0?}", start.elapsed());
        }
    }
    drop(chain);
    store.shutdown().await.unwrap();
    let anchors: String = recent
        .iter()
        .map(|(n, hash, root)| format!("{n} {hash:#x} {root:#x}\n"))
        .collect();
    fs::write(dir.join("anchors.txt"), anchors).unwrap();
    println!(
        "blocks={number} transactions={} accounts={} slots={} contracts={} chain_id={chain_id} genesis={genesis_hash:#x} generated_in={:.0?}",
        round * (TRANSFERS + FILLS + DEPLOYMENTS),
        round * (TRANSFERS + DEPLOYMENTS),
        round * FILLS * SLOTS_PER_FILL,
        round * DEPLOYMENTS,
        start.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a copy made from the generated datadir"]
async fn replay() {
    let dir = PathBuf::from(env::var("CLONE_SCALE_DIR").unwrap());
    let copy = PathBuf::from(env::var("CLONE_SCALE_REPLAY").unwrap());
    let genesis = Genesis::try_from(dir.join("genesis.json").as_path()).unwrap();
    let durable = Store::open_read_only(&copy)
        .unwrap()
        .get_latest_block_number()
        .unwrap();
    let start = Instant::now();
    let mut store = Store::new(&copy, EngineType::EthrexDbPureRust).unwrap();
    store.add_initial_state(genesis).await.unwrap();
    let opened = start.elapsed();
    let chain = Arc::new(Blockchain::default_with_store(store.clone()));
    let start = Instant::now();
    ethrex::initializers::regenerate_head_state(&store, &chain)
        .await
        .unwrap();
    let replayed = start.elapsed();
    let head = store.get_latest_block_header();
    let anchors = fs::read_to_string(dir.join("anchors.txt")).unwrap();
    let tip = format!("{} {:#x} {:#x}", head.number, head.hash(), head.state_root);
    assert_eq!(anchors.lines().last(), Some(tip.as_str()));
    assert!(store.has_state_root(head.state_root).unwrap());
    println!(
        "opened in {opened:.2?}, replayed {} blocks in {replayed:.2?}",
        head.number - durable
    );
    drop(chain);
    store.shutdown().await.unwrap();
}

/// Import the blocks that the source holds beyond a downloaded copy, as full sync would after
/// fetching them. `CLONE_SCALE_SOURCE` names the source, `CLONE_SCALE_COPY` the copy,
/// `CLONE_SCALE_TIP` the last block and `CLONE_SCALE_GENESIS` the genesis file.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a copy downloaded from the generated datadir"]
async fn catch_up() {
    let path = |name| PathBuf::from(env::var(name).unwrap());
    let source = HistoryArchive::open(&path("CLONE_SCALE_SOURCE")).unwrap();
    let genesis = Genesis::try_from(path("CLONE_SCALE_GENESIS").as_path());
    let copy = path("CLONE_SCALE_COPY");
    let start = Instant::now();
    let mut store = Store::new(&copy, EngineType::EthrexDbPureRust).unwrap();
    store.add_initial_state(genesis.unwrap()).await.unwrap();
    let chain = Arc::new(Blockchain::default_with_store(store.clone()));
    ethrex::initializers::regenerate_head_state(&store, &chain)
        .await
        .unwrap();
    println!("opened in {:.2?}", start.elapsed());
    let first = store.get_latest_block_number().unwrap() + 1;
    let tip = env::var("CLONE_SCALE_TIP").unwrap().parse::<u64>().unwrap();
    let blocks: Vec<_> = source
        .canonical_headers(first..=tip)
        .unwrap()
        .into_iter()
        .map(|header| {
            let (body, _) = source.block_data(&header).unwrap().unwrap();
            Block::new(header, body)
        })
        .collect();
    let last = blocks
        .last()
        .map(|block| (block.header.number, block.hash()));
    let last = last.expect("the source has no newer blocks");
    let start = Instant::now();
    for block in blocks {
        let hash = block.hash();
        chain.add_block(block).unwrap();
        apply_fork_choice_with_deep_reorg(&chain, hash, H256::zero(), H256::zero())
            .await
            .unwrap();
    }
    let elapsed = start.elapsed();
    let head = store.get_latest_block_header();
    assert_eq!((head.number, head.hash()), last);
    println!("caught up {} blocks in {elapsed:.2?}", tip + 1 - first);
    drop(chain);
    store.shutdown().await.unwrap();
}
