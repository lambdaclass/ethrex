//! Independent soundness audit (2026-12-29) failing reproduction tests for `ethrex-quote-engine`.
//!
//! Asserts the required sound invariant and FAILS against `1d9fd957c` to prove HIGH-7
//! without modifying any product code.

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use ethrex_common::{
    Address, U256,
    types::{
        EIP1559Transaction, Genesis, GenesisAccount, MempoolTransaction, Transaction, TxKind,
    },
};
use ethrex_quote_engine::QuoteEngine;
use ethrex_storage::{EngineType, Store};

/// HIGH-7 (`crates/quote/engine/src/pending.rs:257-338`):
/// `QuoteEngine::run_ahead` acquires `self.known.lock()` BEFORE executing up to 64 transactions
/// (with no `PATIENCE` timeout when `all == true` and no deduplication) and BEFORE `settle()`,
/// stalling concurrent `QuoteEngine::update()` on canonical blocks for the entire EVM replay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn high_quote_run_ahead_must_not_hold_known_mutex_across_evm_replay() {
    let sender = Address::repeat_byte(0x11);
    let burner = Address::repeat_byte(0x22);
    // Tight JUMPDEST(5b) PUSH1 0x00(60 00) JUMP(56) infinite gas-burn loop.
    // Burns its entire gas_limit (15M gas) per tx cleanly inside LEVM.
    let loop_code = Bytes::from_static(&[0x5b, 0x60, 0x00, 0x56]);

    let mut alloc = BTreeMap::new();
    alloc.insert(
        sender,
        GenesisAccount {
            balance: U256::from(10u64).pow(U256::from(22)),
            nonce: 0,
            code: Bytes::new(),
            storage: BTreeMap::new(),
        },
    );
    alloc.insert(
        burner,
        GenesisAccount {
            balance: U256::zero(),
            nonce: 1,
            code: loop_code,
            storage: BTreeMap::new(),
        },
    );
    let genesis = Genesis {
        alloc,
        gas_limit: 500_000_000,
        ..Default::default()
    };

    let mut store = Store::new("", EngineType::InMemory).unwrap();
    store.add_initial_state(genesis).await.unwrap();

    let engine = Arc::new(QuoteEngine::new(store, &[]));
    engine.update().unwrap();

    // 32 sequential 15M-gas loop transactions (~480M gas total, exceeds PATIENCE=300ms
    // because `all == true` in `run_ahead` ignores `PATIENCE`!).
    let txs: Vec<MempoolTransaction> = (0..32u64)
        .map(|nonce| {
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                nonce,
                max_priority_fee_per_gas: U256::from(1),
                max_fee_per_gas: U256::from(1_000_000_000),
                gas_limit: 15_000_000,
                to: TxKind::Call(burner),
                ..Default::default()
            });
            MempoolTransaction::new(tx, sender)
        })
        .collect();

    let engine_bg = Arc::clone(&engine);
    let started = Instant::now();
    let handle = std::thread::spawn(move || engine_bg.after(txs));

    // Give `run_ahead` a brief moment to enter EVM execution, then measure how long `update()`
    // is blocked on `self.known.lock()`.
    std::thread::sleep(Duration::from_millis(15));
    let update_start = Instant::now();
    engine.update().unwrap();
    let update_blocked = update_start.elapsed();
    let ahead = handle.join().unwrap().expect("run_ahead must execute all 32 txs");
    let total_after = started.elapsed();
    assert_eq!(ahead.transactions, 32);

    // `update()` with no new block should take < 5ms; if it waited for `run_ahead`'s EVM loop,
    // `update_blocked` will be a large fraction of `total_after` (hundreds of milliseconds).
    assert!(
        update_blocked < Duration::from_millis(50),
        "SOUNDNESS FAILURE (QUOTE-C): QuoteEngine::update() was blocked for {update_blocked:?} (total run_ahead={total_after:?}) because run_ahead holds self.known.lock() across unbounded EVM replay!"
    );
}
