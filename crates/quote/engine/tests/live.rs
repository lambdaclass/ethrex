//! Real blocks on an EthrexDB store. After every one, the engine's quotes must equal what the
//! deployed contracts answer in LEVM on that block's state.
#![cfg(feature = "ethrexdb")]

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain,
    fork_choice::apply_fork_choice_with_deep_reorg,
    payload::{BuildPayloadArgs, create_payload},
    vm::StoreVmDatabase,
};
use ethrex_common::{
    Address, H256, U256,
    types::{
        Block, BlockHeader, EIP1559Transaction, GenericTransaction, Genesis, GenesisAccount,
        Transaction, TxKind,
    },
    utils::keccak,
};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_quote_engine::{Kind, QuoteEngine, State, Update};
use ethrex_storage::{EngineType, Store};
use ethrex_vm::{Evm, ExecutionResult, backends::ExecutionGasCap};
use secp256k1::{Message, PublicKey, SECP256K1, SecretKey};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::Path,
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};

const DATA: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../../tooling/fork/testdata/"
);
const WETH: &str = "c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2";
const USDC: &str = "a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";
const PAIR: &str = "b4e16d0168e52d35cacd2c6185b44281ec28c9dc";
const V3_LOW: &str = "88e6a0c2ddd26feeb64f039a2c41296fcb3f5640";
const V3_MID: &str = "8ad599c3a0ff1de082011efddc58f1908eb6e6d8";
const V2_ROUTER: &str = "7a250d5630b4cf539739df2c5dacb4c659f2488d";
const V3_QUOTER: &str = "61ffe014ba17989e743c5f6cb21bf9697530b21e";
/// Test contract. Calldata is a target and the call to make on it. It pays what the V3 swap and
/// mint callbacks ask for.
const EXECUTOR: &str = "2222222222222222222222222222222222222222";
const EXECUTOR_CODE: &str = include_str!("executor.hex");
const E18: u128 = 10u128.pow(18);

fn address(s: &str) -> Address {
    Address::from_str(s).unwrap()
}
fn unhex(v: &Value) -> &str {
    v.as_str().unwrap().trim_start_matches("0x")
}
fn number(v: &Value) -> U256 {
    U256::from_str_radix(unhex(v), 16).unwrap()
}
fn slot_of(key: H256, slot: u64) -> U256 {
    U256::from_big_endian(&keccak([key.0, H256::from_low_u64_be(slot).0].concat()).0)
}
fn signed(n: i32) -> H256 {
    let mut b = [if n < 0 { 0xff } else { 0 }; 32];
    b[28..].copy_from_slice(&n.to_be_bytes());
    H256(b)
}
fn secret() -> SecretKey {
    SecretKey::from_byte_array(&[0x11; 32]).unwrap()
}
fn sender() -> Address {
    let public = PublicKey::from_secret_key(SECP256K1, &secret()).serialize_uncompressed();
    Address::from_slice(&NativeCrypto.keccak256(&public[1..])[12..])
}

/// The mainnet pools, tokens, factories, router and quoter, on a local chain.
fn genesis() -> Genesis {
    let json = |name: &str| -> Value {
        serde_json::from_slice(&std::fs::read(format!("{DATA}{name}")).unwrap()).unwrap()
    };
    let (pools, factories) = (
        json("quote-block-26687146.json"),
        json("uniswap-factories.json"),
    );
    let mut genesis = Genesis::try_from(Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../fixtures/genesis/l1.json"
    )))
    .unwrap();
    let mut storage: BTreeMap<Address, BTreeMap<U256, U256>> = BTreeMap::new();
    for file in [&pools, &factories] {
        for s in file["storage"].as_array().unwrap() {
            storage
                .entry(address(unhex(&s[0])))
                .or_default()
                .insert(number(&s[1]), number(&s[2]));
        }
    }
    // The saved data covers part of each bitmap word. Clear the bits of ticks it lacks, so the
    // chain, LEVM and the engine all see the same pool.
    for pool in pools["pools"].as_object().unwrap().values() {
        let slots = storage.get_mut(&address(unhex(&pool["addr"]))).unwrap();
        let spacing = pool["spacing"].as_i64().unwrap() as i32;
        let mut words: BTreeMap<i32, U256> = BTreeMap::new();
        for tick in pool["ticks"].as_array().unwrap() {
            let n = tick.as_i64().unwrap() as i32 / spacing;
            *words.entry(n.div_euclid(256)).or_default() |= U256::one() << n.rem_euclid(256);
        }
        for word in -400..400 {
            let slot = slot_of(signed(word), 6);
            if slots.contains_key(&slot) || words.contains_key(&word) {
                slots.insert(slot, words.get(&word).copied().unwrap_or_default());
            }
        }
    }
    // The V3 pools need spare tokens: without the ticks far from the price, their liquidity
    // reaches further than the real one. Prices do not depend on it.
    let funds = U256::one() << 100;
    for holder in [EXECUTOR, V3_LOW, V3_MID] {
        for (token, balances) in [(WETH, 3), (USDC, 9)] {
            storage
                .entry(address(token))
                .or_default()
                .insert(slot_of(address(holder).into(), balances), funds);
        }
    }
    // The saved data only covers what quotes read. A V2 swap also needs the pair's re-entrancy
    // lock open, and the pair to hold its reserves.
    let pair = storage.get_mut(&address(PAIR)).unwrap();
    pair.insert(U256::from(12), U256::one());
    let reserves = pair[&U256::from(8)];
    let low = (U256::one() << 112) - 1;
    for (token, balances, held) in [
        (USDC, 9, reserves & low),
        (WETH, 3, (reserves >> 112) & low),
    ] {
        storage
            .entry(address(token))
            .or_default()
            .insert(slot_of(address(PAIR).into(), balances), held);
    }
    let mut add = |at: Address, code: &str, balance: U256, nonce: u64| {
        let account = GenesisAccount {
            code: Bytes::from(hex::decode(code).unwrap()),
            storage: storage
                .remove(&at)
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, v)| !v.is_zero())
                .collect(),
            balance,
            nonce,
        };
        genesis.alloc.insert(at, account);
    };
    for file in [&pools, &factories] {
        for a in file["accounts"].as_array().unwrap() {
            add(
                address(unhex(&a["a"])),
                unhex(&a["code"]),
                number(&a["balance"]),
                number(&a["nonce"]).low_u64(),
            );
        }
    }
    add(address(EXECUTOR), EXECUTOR_CODE.trim(), U256::zero(), 1);
    add(sender(), "", U256::from(10).pow(24.into()), 0);
    assert!(storage.is_empty(), "storage without an account");
    genesis
}

struct Chain {
    store: Store,
    blockchain: Arc<Blockchain>,
    crypto: Arc<dyn Crypto>,
}

impl Chain {
    /// Executes, stores and makes canonical a block with these executor calls.
    async fn block(&self, parent: &BlockHeader, calls: &[(&str, String)]) -> BlockHeader {
        let view = self.store.state_view(parent.state_root).unwrap().unwrap();
        let first = view.account_state(sender()).unwrap().unwrap().nonce;
        let txs = calls
            .iter()
            .zip(first..)
            .map(|((to, data), nonce)| self.sign(nonce, to, data))
            .collect();
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 12,
            fee_recipient: Address::repeat_byte(0xcb),
            random: H256::zero(),
            withdrawals: Some(vec![]),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 3,
            elasticity_multiplier: 2,
            gas_ceil: 30_000_000,
        };
        let payload = create_payload(&args, &self.store, Bytes::new()).unwrap();
        let block: Block = self
            .blockchain
            .build_payload_with_transactions(payload, txs)
            .unwrap()
            .payload;
        let header = block.header.clone();
        let chain = Arc::clone(&self.blockchain);
        tokio::task::spawn_blocking(move || chain.add_block_pipeline(block, None))
            .await
            .unwrap()
            .unwrap();
        let receipts = self
            .store
            .get_receipts_for_block(&header.hash())
            .await
            .unwrap();
        assert_eq!(receipts.len(), calls.len());
        assert!(
            receipts.iter().all(|r| r.succeeded),
            "a transaction reverted: {receipts:?}"
        );
        header
    }

    /// Makes a block the canonical head, as the consensus client would.
    async fn commit(&self, header: &BlockHeader) {
        let zero = H256::zero();
        apply_fork_choice_with_deep_reorg(&self.blockchain, header.hash(), zero, zero)
            .await
            .unwrap_or_else(|e| panic!("block {} {:#x}: {e:?}", header.number, header.hash()));
    }

    fn sign(&self, nonce: u64, target: &str, data: &str) -> Transaction {
        let mut tx = EIP1559Transaction {
            chain_id: self.store.get_chain_config().chain_id,
            nonce,
            max_priority_fee_per_gas: 1,
            max_fee_per_gas: 100_000_000_000,
            gas_limit: 5_000_000,
            to: TxKind::Call(address(EXECUTOR)),
            data: hex::decode(format!("{target:0>64}{data}")).unwrap().into(),
            ..Default::default()
        };
        let (payload, _) = Transaction::EIP1559Transaction(tx.clone())
            .signing_payload()
            .unwrap()
            .unwrap();
        let message = Message::from_digest(NativeCrypto.keccak256(&payload));
        let (id, sig) = SECP256K1
            .sign_ecdsa_recoverable(&message, &secret())
            .serialize_compact();
        tx.signature_r = U256::from_big_endian(&sig[..32]);
        tx.signature_s = U256::from_big_endian(&sig[32..]);
        tx.signature_y_parity = U256::from(u8::from(i32::from(id) != 0));
        Transaction::EIP1559Transaction(tx)
    }

    /// What the deployed router or quoter answers on `header`'s state.
    fn contract_quote(
        &self,
        header: &BlockHeader,
        kind: Kind,
        amount: u128,
        zero_for_one: bool,
    ) -> u128 {
        let (a, b) = if zero_for_one {
            (USDC, WETH)
        } else {
            (WETH, USDC)
        };
        let (to, data, at) = match kind {
            Kind::V2 => (
                V2_ROUTER,
                format!("d06ca61f{amount:064x}{:064x}{:064x}{a:0>64}{b:0>64}", 64, 2),
                96,
            ),
            Kind::V3 { fee, .. } => (
                V3_QUOTER,
                format!("c6a5026a{a:0>64}{b:0>64}{amount:064x}{fee:064x}{:064x}", 0),
                0,
            ),
        };
        let tx = GenericTransaction {
            from: Address::repeat_byte(0x11),
            to: TxKind::Call(address(to)),
            gas: Some(30_000_000),
            input: hex::decode(data).unwrap().into(),
            ..Default::default()
        };
        let db = StoreVmDatabase::new_with_state_view(self.store.clone(), header.clone()).unwrap();
        let mut evm = Evm::new_for_l1_pooled(db, Arc::clone(&self.crypto));
        match evm
            .simulate_tx_from_generic(&tx, header, ExecutionGasCap::Lifted)
            .unwrap()
        {
            ExecutionResult::Success { output, .. } => {
                U256::from_big_endian(&output[at..at + 32]).low_u128()
            }
            other => panic!("{other:?}"),
        }
    }

    /// Compares every pool, both ways, small to huge. Returns how many quotes were compared.
    fn check(&self, engine: &QuoteEngine, header: &BlockHeader) -> usize {
        let snapshot = engine.snapshot().unwrap();
        assert_eq!(
            (snapshot.number, snapshot.hash),
            (header.number, header.hash())
        );
        assert_eq!(snapshot.pools.len(), 3);
        let mut compared = 0;
        for pool in &snapshot.pools {
            for zero_for_one in [true, false] {
                let max = match &pool.state {
                    State::V2(_) => {
                        if zero_for_one {
                            10u128.pow(13)
                        } else {
                            5_000 * E18
                        }
                    }
                    State::V3(v3) => v3.max_in(zero_for_one),
                };
                for i in 1..=40 {
                    let amount = ((max as f64).powf(f64::from(i) / 40.0) as u128).clamp(1, max);
                    let ours = pool.quote(amount, zero_for_one);
                    // The V2 router reverts instead of answering zero only for zero input.
                    let theirs = self.contract_quote(header, pool.kind, amount, zero_for_one);
                    assert_eq!(
                        ours,
                        Some(theirs),
                        "{:?} {amount} {zero_for_one} block {}",
                        pool.kind,
                        header.number
                    );
                    compared += 1;
                }
            }
        }
        // Every leg of a route is a swap on the pool as it is, so the contracts must agree.
        for (from, to, amount) in [(WETH, USDC, 800 * E18), (USDC, WETH, 10u128.pow(12))] {
            let route = snapshot
                .route(address(from), address(to), amount, 0)
                .unwrap();
            let (_, single) = snapshot.best(address(from), address(to), amount).unwrap();
            assert!(route.amount_out >= single);
            for leg in &route.legs {
                let kind = snapshot.pools[leg.pool].kind;
                let theirs = self.contract_quote(header, kind, leg.amount_in, leg.zero_for_one);
                assert_eq!(leg.amount_out, theirs, "{leg:?}");
                compared += 1;
            }
        }
        compared
    }
}

/// A name, the block's executor calls, and what the engine should do about it.
type Step = (&'static str, Vec<(&'static str, String)>, Update);

fn swap(zero_for_one: bool, amount: u128) -> String {
    let limit = if zero_for_one {
        U256::from(4_295_128_740u64)
    } else {
        U256::from_dec_str("1461446703485210103287273052203988822378723970341").unwrap()
    };
    format!(
        "128acb08{EXECUTOR:0>64}{:064x}{amount:064x}{limit:064x}{:064x}{:064x}",
        u8::from(zero_for_one),
        0xa0,
        0
    )
}
fn mint(lower: i32, upper: i32, liquidity: u128) -> String {
    format!(
        "3c8a7d8d{EXECUTOR:0>64}{lower:064x}{upper:064x}{liquidity:064x}{:064x}{:064x}",
        0xa0, 0
    )
}
fn burn(lower: i32, upper: i32, liquidity: u128) -> String {
    format!("a34123a7{lower:064x}{upper:064x}{liquidity:064x}")
}
/// Sells WETH on the V2 pair: pay first, then take the output.
fn v2_sale(weth: u128, usdc_out: u128) -> [(&'static str, String); 2] {
    [
        (WETH, format!("a9059cbb{PAIR:0>64}{weth:064x}")),
        (
            PAIR,
            format!(
                "022c0d9f{usdc_out:064x}{:064x}{EXECUTOR:0>64}{:064x}{:064x}",
                0, 0x80, 0
            ),
        ),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quotes_follow_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).unwrap();
    store.add_initial_state(genesis()).await.unwrap();
    let chain = Chain {
        blockchain: Arc::new(Blockchain::default_with_store(store.clone())),
        store: store.clone(),
        crypto: Arc::new(NativeCrypto),
    };
    let mut head = store.get_block_header(0).unwrap().unwrap();
    let t = Instant::now();
    let engine = Arc::new(QuoteEngine::new(
        store.clone(),
        &[(address(WETH), address(USDC))],
    ));
    assert!(engine.snapshot().is_none());
    engine.update().unwrap();
    println!("first load: {:?}", t.elapsed());
    let mut compared = chain.check(&engine, &head);

    let sale = engine
        .snapshot()
        .unwrap()
        .pools
        .iter()
        .find(|p| p.kind == Kind::V2)
        .unwrap()
        .quote(20 * E18, false)
        .unwrap();
    let nothing = Update::default();
    let moved = |moved| Update { moved, ..nothing };
    let steps: Vec<Step> = vec![
        (
            "one V3 swap",
            vec![(V3_LOW, swap(false, 50 * E18))],
            moved(1),
        ),
        ("empty block", vec![], nothing),
        ("V2 swap", v2_sale(20 * E18, sale).to_vec(), moved(1)),
        (
            "both V3 pools, both ways",
            vec![
                (V3_LOW, swap(true, 3_000_000_000_000)),
                (V3_MID, swap(false, 900 * E18)),
                (V3_LOW, swap(false, 700 * E18)),
            ],
            moved(2),
        ),
        (
            "mint in range",
            vec![(V3_LOW, mint(203_000, 203_800, 3 * E18))],
            Update {
                moved: 0,
                loaded: 1,
            },
        ),
        (
            "swap over the new ticks",
            vec![(V3_LOW, swap(true, 5_000_000_000_000))],
            moved(1),
        ),
        (
            "burn half, and swap",
            vec![
                (V3_LOW, burn(203_000, 203_800, E18)),
                (V3_LOW, swap(false, 30 * E18)),
                (V3_MID, swap(true, 1_000_000)),
            ],
            Update {
                moved: 1,
                loaded: 1,
            },
        ),
    ];
    for (name, calls, expected) in steps {
        head = chain.block(&head, &calls).await;
        chain.commit(&head).await;
        let t = Instant::now();
        let update = engine.update().unwrap();
        println!("{name}: {update:?} in {:?}", t.elapsed());
        assert_eq!(update, expected, "{name}");
        compared += chain.check(&engine, &head);
    }

    println!("two blocks, one update");
    // Two blocks before one update.
    for amount in [40 * E18, 60 * E18] {
        head = chain.block(&head, &[(V3_LOW, swap(false, amount))]).await;
        chain.commit(&head).await;
    }
    assert_eq!(engine.update().unwrap(), moved(1));
    compared += chain.check(&engine, &head);

    println!("reorg");
    // A reorg: a different block replaces the head, and nothing may be left of the old one.
    let parent = store
        .get_block_header_by_hash(head.parent_hash)
        .unwrap()
        .unwrap();
    let side = chain
        .block(&parent, &[(V3_MID, swap(true, 2_000_000_000_000))])
        .await;
    chain.commit(&side).await;
    assert_eq!(
        engine.update().unwrap(),
        Update {
            moved: 0,
            loaded: 3
        }
    );
    compared += chain.check(&engine, &side);
    head = side;

    // On its own: from the committed head to the published snapshot.
    let cancel = tokio_util::sync::CancellationToken::new();
    let task = tokio::spawn(Arc::clone(&engine).run(cancel.clone()));
    let mut waits = Vec::new();
    for i in 0..40u128 {
        let calls = [
            (
                V3_LOW,
                swap(
                    i % 2 == 0,
                    if i % 2 == 0 { 90_000_000_000 } else { 40 * E18 },
                ),
            ),
            (
                V3_MID,
                swap(
                    i % 2 == 1,
                    if i % 2 == 1 { 90_000_000_000 } else { 40 * E18 },
                ),
            ),
        ];
        head = chain.block(&head, &calls).await;
        chain.commit(&head).await;
        let t = Instant::now();
        while engine.snapshot().unwrap().hash != head.hash() {
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "the engine did not follow the head"
            );
            std::hint::spin_loop();
        }
        waits.push(t.elapsed());
        if i % 10 == 0 {
            compared += chain.check(&engine, &head);
        }
    }
    waits.sort_unstable();
    println!(
        "commit to snapshot, 2 pools moved: median {:?}, worst {:?}",
        waits[waits.len() / 2],
        waits[waits.len() - 1]
    );
    println!("quotes compared with the contracts: {compared}, all equal");
    cancel.cancel();
    task.await.unwrap();
}
