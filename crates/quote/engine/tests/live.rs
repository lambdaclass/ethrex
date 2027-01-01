//! Real blocks on an EthrexDB store. After every one, the engine's quotes must equal what the
//! deployed contracts answer in LEVM on that block's state.
#![cfg(feature = "ethrexdb")]

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain,
    fork_choice::apply_fork_choice_with_deep_reorg,
    mempool::Mempool,
    payload::{BuildPayloadArgs, PayloadBuildResult, create_payload},
    vm::StoreVmDatabase,
};
use ethrex_common::{
    Address, H256, U256,
    types::{
        AccountUpdate, Block, BlockHeader, EIP1559Transaction, GenericTransaction, Genesis,
        GenesisAccount, Log, MempoolTransaction, Transaction, TxKind, Withdrawal,
    },
    utils::keccak,
};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_quote_engine::{
    Ahead, AheadError, BuildingQuotes, Exchange, Feed, Kind, Lacks, MAKERS, MakerByRequest,
    MakerPrices, Order, Pool, QuoteEngine, Request, SWAP_GAS, Signed, Snapshot, State, Update,
    Venue, router,
    stream::{self, Book},
};
use ethrex_storage::{EngineType, Store, backend::ethrexdb_hybrid::EthrexDbHybridBackend};
use ethrex_vm::{Evm, ExecutionResult, backends::ExecutionGasCap};
use secp256k1::{Message, PublicKey, SECP256K1, SecretKey};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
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
/// The V4 pool manager, the quoter, and the storage of the position manager.
const V4_MANAGER: &str = "000000000004444c5dc75cb358380d2e3de08a90";
const V4_QUOTER: &str = "52f0e24d1c21c8a0cb1e5a5dd6198556bd9e1203";
const V4_POSITIONS: &str = "bd216513d74c8cf14cf4747e6aaa6420ff64ee9e";
/// Test contract. It passes its calldata on to the V4 manager. When the manager calls back, it
/// makes the calls listed there: target, value, length and data of each.
const V4_EXECUTOR: &str = "3333333333333333333333333333333333333333";
const V4_EXECUTOR_CODE: &str = include_str!("executor-v4.hex");
const ETH: &str = "0000000000000000000000000000000000000000";
/// V4 pools on the local chain, as fee and spacing. The last has unusual settings, so only its
/// events give it away.
const V4_POOLS: [(u32, i32); 3] = [(500, 10), (3_000, 60), (1_005, 20)];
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
    // The V4 manager holds every pool, and ETH itself.
    let market = json("market.json");
    let manager = v4_storage(&market, &mut storage);
    storage.insert(address(V4_MANAGER), manager);
    for (token, balances) in [(WETH, 3), (USDC, 9)] {
        let slots = storage.entry(address(token)).or_default();
        for holder in [V4_MANAGER, V4_EXECUTOR] {
            slots.insert(slot_of(address(holder).into(), balances), funds);
        }
    }
    let v4_code = json("uniswap-v4-code.json");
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
    for (at, code) in v4_code.as_object().unwrap() {
        let at = at.trim_start_matches("0x");
        add(address(at), unhex(code), U256::from(1_000_000 * E18), 1);
    }
    add(address(V4_POSITIONS), "00", U256::zero(), 1);
    let ether = U256::from(1_000_000 * E18);
    add(address(V4_EXECUTOR), V4_EXECUTOR_CODE.trim(), ether, 1);
    add(sender(), "", U256::from(10).pow(24.into()), 0);
    assert!(storage.is_empty(), "storage without an account");
    genesis
}

/// Storage of the V4 manager, and of the position manager for the pool with unusual settings.
fn v4_storage(
    market: &Value,
    storage: &mut BTreeMap<Address, BTreeMap<U256, U256>>,
) -> BTreeMap<U256, U256> {
    let decimal = |v: &Value| U256::from_dec_str(v.as_str().unwrap()).unwrap();
    let mut slots = BTreeMap::new();
    // Who may set protocol fees.
    slots.insert(U256::from(2), U256::from_big_endian(&address(EXECUTOR).0));
    for (fee, spacing) in V4_POOLS {
        let id = keccak(hex::decode(v4_key(fee, spacing)).unwrap());
        let pool = market["pools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"].as_str().is_some_and(|s| s == format!("{id:#x}")))
            .unwrap();
        let base = slot_of(id, 6);
        let tick = pool["tick"].as_i64().unwrap() as i32;
        let slot0 = decimal(&pool["sqrt_price"])
            | U256::from(tick as u32 & 0xff_ffff) << 160
            | U256::from(pool["protocol_fee"].as_u64().unwrap()) << 184
            | U256::from(fee) << 208;
        slots.insert(base, slot0);
        slots.insert(base + 3, decimal(&pool["liquidity"]));
        let entry = |key: i32, field: u64| {
            let slot = (base + field).to_big_endian();
            U256::from_big_endian(&keccak([signed(key).0, slot].concat()).0)
        };
        for t in pool["ticks"].as_array().unwrap() {
            let tick = t[0].as_i64().unwrap() as i32;
            let net: i128 = t[1].as_str().unwrap().parse().unwrap();
            let gross = net.unsigned_abs().max(1);
            slots.insert(
                entry(tick, 4),
                U256::from(net as u128) << 128 | U256::from(gross),
            );
            let n = tick / spacing;
            *slots.entry(entry(n.div_euclid(256), 5)).or_default() |=
                U256::one() << n.rem_euclid(256);
        }
        if (fee, spacing) == V4_POOLS[2] {
            let mut short = [0; 32];
            short[..25].copy_from_slice(&id.0[..25]);
            let base = slot_of(H256(short), 10);
            let usdc = U256::from_big_endian(&address(USDC).0);
            let middle = usdc | U256::from(fee) << 160 | U256::from(spacing) << 184;
            storage
                .entry(address(V4_POSITIONS))
                .or_default()
                .insert(base + 1, middle);
        }
    }
    slots
}

/// The settings of an ETH/USDC pool, as calldata.
fn v4_key(fee: u32, spacing: i32) -> String {
    format!("{ETH:0>64}{USDC:0>64}{fee:064x}{spacing:064x}{:064x}", 0)
}

/// A client that has only the messages of a feed, each written as JSON and read again.
struct Client {
    feed: Feed,
    book: Book,
}

impl Client {
    fn new(pairs: &[(&str, &str)]) -> Self {
        let pairs = pairs.iter().map(|(a, b)| (address(a), address(b)));
        Self {
            feed: Feed::new(pairs.collect()),
            book: Book::default(),
        }
    }

    /// Brings it up to the engine's snapshot. Returns the messages that took.
    fn catch_up(&mut self, engine: &QuoteEngine) -> Vec<stream::Update> {
        let snapshot = engine.snapshot().unwrap();
        // It can turn true meanwhile, if the engine runs on its own.
        let complete = snapshot.complete();
        let mut messages = Vec::new();
        while let Some(update) = self.feed.next(&snapshot) {
            let text = serde_json::to_string(&update).unwrap();
            let read: stream::Update = serde_json::from_str(&text).unwrap();
            assert_eq!(read, update);
            self.book.apply(read).unwrap();
            messages.push(update);
        }
        if complete {
            let block = Some((snapshot.number, snapshot.hash.0));
            assert_eq!(self.book.block(), block, "every block is told of");
            assert!(self.book.complete());
        }
        messages
    }

    /// It must quote every pool as the engine does. Returns how many quotes were compared.
    fn check(&self, snapshot: &Snapshot, wanted: impl Fn(&Pool) -> bool) -> usize {
        let key = |address, id, token0, token1| (address, id, token0, token1);
        let mut book = BTreeMap::new();
        for pool in self.book.pools().values() {
            let about = &pool.about;
            let id = about.v4.as_ref().map(|v4| v4.id);
            let old = book.insert(key(about.address, id, about.token0, about.token1), pool);
            assert!(old.is_none(), "twice: {about:?}");
        }
        let mut quotes = 0;
        for pool in snapshot.pools.iter().filter(|pool| wanted(pool)) {
            let id = match pool.kind {
                Kind::V4 { id, .. } => Some(id.0),
                _ => None,
            };
            let at = key(pool.address.0, id, pool.token0.0, pool.token1.0);
            let copy = book.remove(&at).unwrap_or_else(|| panic!("lacks {at:?}"));
            for zero_for_one in [true, false] {
                for i in 0..100 {
                    let amount = 3u128.pow(i % 60) + u128::from(i);
                    let real = pool.quote(amount, zero_for_one);
                    assert_eq!(copy.quote(amount, zero_for_one), real, "{at:?} {amount}");
                    quotes += usize::from(real.is_some());
                }
            }
        }
        assert!(book.is_empty(), "too many: {:?}", book.keys());
        quotes
    }
}

thread_local! {
    /// One client for each engine that a test checks.
    static CLIENTS: std::cell::RefCell<BTreeMap<usize, Client>> = Default::default();
}

/// Has the client of this engine catch up, and compares the two.
fn check_client(engine: &QuoteEngine) {
    CLIENTS.with_borrow_mut(|clients| {
        let key = std::ptr::from_ref(engine).addr();
        let client = clients.entry(key).or_insert_with(|| Client::new(&[]));
        client.catch_up(engine);
        client.check(&engine.snapshot().unwrap(), |_| true);
    });
}

struct Chain {
    store: Store,
    blockchain: Arc<Blockchain>,
    crypto: Arc<dyn Crypto>,
}

impl Chain {
    async fn new(path: &Path, genesis: Genesis) -> Self {
        let mut store = Store::new(path, EngineType::EthrexDbHybrid).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        Self {
            blockchain: Arc::new(Blockchain::default_with_store(store.clone())),
            store,
            crypto: Arc::new(NativeCrypto),
        }
    }

    /// Executes, stores and makes canonical a block with these executor calls.
    async fn block(&self, parent: &BlockHeader, calls: &[(&str, String)]) -> BlockHeader {
        let view = self.store.state_view(parent.state_root).unwrap().unwrap();
        let first = view.account_state(sender()).unwrap().unwrap().nonce;
        let txs = calls
            .iter()
            .zip(first..)
            .map(|((to, data), nonce)| self.sign(nonce, to, data))
            .collect();
        let block = self.build(parent, txs).payload;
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

    /// The block after `parent` with these transactions, by the node's own builder.
    fn build(&self, parent: &BlockHeader, txs: Vec<Transaction>) -> PayloadBuildResult {
        self.blockchain
            .build_payload_with_transactions(self.template(parent, 0), txs)
            .unwrap()
    }

    /// What the consensus client asks for: a block after `parent`. `random` tells them apart.
    fn template(&self, parent: &BlockHeader, random: u64) -> Block {
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 12,
            fee_recipient: Address::repeat_byte(0xcb),
            random: H256::from_low_u64_be(random),
            withdrawals: Some(vec![]),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 3,
            elasticity_multiplier: 2,
            gas_ceil: 30_000_000,
        };
        create_payload(&args, &self.store, Bytes::new()).unwrap()
    }

    /// Makes a block the canonical head, as the consensus client would.
    async fn commit(&self, header: &BlockHeader) {
        let zero = H256::zero();
        apply_fork_choice_with_deep_reorg(&self.blockchain, header.hash(), zero, zero)
            .await
            .unwrap_or_else(|e| panic!("block {} {:#x}: {e:?}", header.number, header.hash()));
    }

    fn sign(&self, nonce: u64, target: &str, data: &str) -> Transaction {
        self.sign_with_gas(nonce, target, data, 5_000_000)
    }

    fn sign_with_gas(&self, nonce: u64, target: &str, data: &str, gas_limit: u64) -> Transaction {
        let v4 = target == V4_EXECUTOR;
        let data = if v4 {
            data.to_owned()
        } else {
            format!("{target:0>64}{data}")
        };
        let mut tx = EIP1559Transaction {
            chain_id: self.store.get_chain_config().chain_id,
            nonce,
            max_priority_fee_per_gas: U256::one(),
            max_fee_per_gas: U256::from(100_000_000_000_u64),
            gas_limit,
            to: TxKind::Call(address(if v4 { V4_EXECUTOR } else { EXECUTOR })),
            data: hex::decode(data).unwrap().into(),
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
            Kind::V2 { .. } => (
                V2_ROUTER,
                format!("d06ca61f{amount:064x}{:064x}{:064x}{a:0>64}{b:0>64}", 64, 2),
                96,
            ),
            Kind::V3 { fee, .. } => (
                V3_QUOTER,
                format!("c6a5026a{a:0>64}{b:0>64}{amount:064x}{fee:064x}{:064x}", 0),
                0,
            ),
            Kind::V4 { fee, spacing, .. } => (
                V4_QUOTER,
                format!(
                    "aa9d21cb{:064x}{}{:064x}{amount:064x}{:064x}{:064x}",
                    32,
                    v4_key(fee, spacing),
                    u8::from(zero_for_one),
                    256,
                    0
                ),
                0,
            ),
            Kind::Curve { .. }
            | Kind::Ekubo { .. }
            | Kind::Fluid { .. }
            | Kind::Vault
            | Kind::CurveTried { .. }
            | Kind::Balancer
            | Kind::Maverick
            | Kind::Converter(_)
            | Kind::Maker => {
                unreachable!("not in this test")
            }
        };
        let (output, _) = self.simulate(header, Address::repeat_byte(0x11), to, &data);
        U256::from_big_endian(&output[at..at + 32]).low_u128()
    }

    /// What a call gives on `header`'s state, if it succeeds.
    fn try_call(&self, header: &BlockHeader, from: Address, to: &str, data: &str) -> Option<Bytes> {
        let tx = GenericTransaction {
            from,
            to: TxKind::Call(address(to)),
            gas: Some(30_000_000),
            input: hex::decode(data).unwrap().into(),
            ..Default::default()
        };
        let state = self.store.state_view(header.state_root).unwrap();
        assert!(state.is_some());
        let db = StoreVmDatabase::new_with_state_view(self.store.clone(), header.clone()).unwrap();
        let mut evm = Evm::new_for_l1_pooled(db, Arc::clone(&self.crypto));
        match evm.simulate_tx_from_generic(&tx, header, ExecutionGasCap::Lifted) {
            Ok(ExecutionResult::Success { output, .. }) => Some(output),
            _ => None,
        }
    }

    /// What a call gives on `header`'s state: its output and logs.
    fn simulate(
        &self,
        header: &BlockHeader,
        from: Address,
        to: &str,
        data: &str,
    ) -> (Bytes, Vec<Log>) {
        let tx = GenericTransaction {
            from,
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
            ExecutionResult::Success { output, logs, .. } => (output, logs),
            other => panic!("{other:?}"),
        }
    }

    /// Compares every pool, both ways, small to huge. Returns how many quotes were compared.
    fn check(&self, engine: &QuoteEngine, header: &BlockHeader, pools: usize) -> usize {
        let snapshot = engine.snapshot().unwrap();
        assert_eq!(
            (snapshot.number, snapshot.hash),
            (header.number, header.hash())
        );
        assert_eq!(snapshot.pools.len(), pools);
        check_client(engine);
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
                    _ => unreachable!("not in this test"),
                };
                for i in 1..=40 {
                    let amount = ((max as f64).powf(f64::from(i) / 40.0) as u128).clamp(1, max);
                    let ours = pool.quote(amount, zero_for_one);
                    let theirs = self.contract_quote(header, pool.kind, amount, zero_for_one);
                    // Uniswap's helper answers zero where a V2 pair refuses to pay nothing.
                    let refused = theirs == 0 && matches!(pool.kind, Kind::V2 { .. });
                    assert_eq!(
                        ours,
                        (!refused).then_some(theirs),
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
                .route(address(from), address(to), amount, 0.0)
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
type Step = (&'static str, Vec<Call>, Update);
/// A contract, and what to call it with.
type Call = (&'static str, String);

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

/// One call for the V4 executor to make.
fn call(target: &str, value: u128, data: &str) -> String {
    format!("{target:0>64}{value:064x}{:064x}{data}", data.len() / 2)
}
/// Has the V4 executor make these calls while it holds the manager's lock.
fn unlock(calls: &[String]) -> String {
    let list = calls.concat();
    // Zeros end the list and fill the last word.
    let words = list.len().div_ceil(64) + 1;
    format!(
        "48c89491{:064x}{:064x}{list:0<2$}",
        32,
        words * 32,
        words * 64
    )
}
/// Sells ETH for USDC on a V4 pool. The manager reverts unless what is paid and taken is exactly
/// what the swap came to, so `usdc_out` has to be right.
fn v4_sale((fee, spacing): (u32, i32), eth: u128, usdc_out: u128) -> String {
    let key = v4_key(fee, spacing);
    let sold = U256::zero().overflowing_sub(eth.into()).0;
    let limit = 4_295_128_740u64;
    unlock(&[
        call(
            V4_MANAGER,
            0,
            &format!(
                "f3cd914c{key}{:064x}{sold:064x}{limit:064x}{:064x}{:064x}",
                1, 288, 0
            ),
        ),
        call(V4_MANAGER, eth, "11da60b4"),
        take(USDC, usdc_out),
    ])
}
fn take(token: &str, amount: u128) -> String {
    let data = format!("0b0d9c09{token:0>64}{V4_EXECUTOR:0>64}{amount:064x}");
    call(V4_MANAGER, 0, &data)
}
/// Adds liquidity to a V4 pool around its price, paying exactly what that takes.
fn v4_mint(
    (fee, spacing): (u32, i32),
    price: ruint::aliases::U256,
    (lower, upper): (i32, i32),
    liquidity: u128,
) -> String {
    use ethrex_quote::math::{div_up, mul_div_up, sqrt_price_at_tick};
    use ruint::aliases::U256 as Word;
    let [low, high] = [lower, upper].map(|tick| sqrt_price_at_tick(tick).unwrap());
    let liquid = Word::from(liquidity);
    let eth = mul_div_up(liquid << 96, high - price, high).and_then(|x| div_up(x, price));
    let usdc = mul_div_up(liquid, price - low, Word::ONE << 96);
    let [eth, usdc] = [eth, usdc].map(|x| x.unwrap().to::<u128>());
    let key = v4_key(fee, spacing);
    let [lower, upper] = [lower, upper].map(signed);
    unlock(&[
        call(
            V4_MANAGER,
            0,
            &format!(
                "5a6bcfda{key}{lower:064x}{upper:064x}{liquidity:064x}{:064x}{:064x}{:064x}",
                0, 320, 0
            ),
        ),
        call(V4_MANAGER, eth, "11da60b4"),
        call(V4_MANAGER, 0, &format!("a5841194{USDC:0>64}")),
        call(USDC, 0, &format!("a9059cbb{V4_MANAGER:0>64}{usdc:064x}")),
        call(V4_MANAGER, 0, "11da60b4"),
    ])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quotes_follow_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis()).await;
    let store = chain.store.clone();
    let mut head = store.get_block_header(0).unwrap().unwrap();
    let t = Instant::now();
    let engine = Arc::new(QuoteEngine::new(
        store.clone(),
        &[(address(WETH), address(USDC))],
    ));
    assert!(engine.snapshot().is_none());
    engine.update().unwrap();
    println!("first load: {:?}", t.elapsed());
    // The V4 pool with unusual settings has not been heard of yet.
    let mut compared = chain.check(&engine, &head, 5);

    let sale = engine
        .snapshot()
        .unwrap()
        .pools
        .iter()
        .find(|p| matches!(p.kind, Kind::V2 { .. }))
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
                loaded: 1,
                ..nothing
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
                ..nothing
            },
        ),
    ];
    // One client hears of every block, and one is too slow for that.
    let (mut quick, mut slow) = (Client::new(&[]), Client::new(&[]));
    slow.catch_up(&engine);
    let first = quick.catch_up(&engine);
    assert_eq!((first.len(), first[0].added.len()), (1, 5));
    println!(
        "all pools in {} bytes",
        serde_json::to_string(&first).unwrap().len()
    );
    for (name, calls, expected) in steps {
        let ahead = ahead_of(&chain, &engine, &head, &calls);
        head = chain.block(&head, &calls).await;
        chain.commit(&head).await;
        let t = Instant::now();
        let update = engine.update().unwrap();
        println!("{name}: {update:?} in {:?}", t.elapsed());
        same_pools(&engine, &ahead);
        assert_eq!(update, expected, "{name}");
        compared += chain.check(&engine, &head, 5);
        // Only what changed, and ticks only when liquidity did.
        let told = quick.catch_up(&engine);
        let [message] = &told[..] else {
            panic!("{name}: {told:?}")
        };
        let ticks = message
            .changed
            .iter()
            .filter(|pool| matches!(&pool.state, stream::State::V3(v3) if v3.ticks.is_some()));
        let changed = message.changed.len();
        assert_eq!(
            (changed, ticks.count()),
            (update.moved + update.loaded, update.loaded),
            "{name}"
        );
        assert!(message.complete && message.added.is_empty() && message.removed.is_empty());
        assert!(quick.catch_up(&engine).is_empty());
        let size = serde_json::to_string(message).unwrap().len();
        println!("  {changed} pools told of in {size} bytes");
    }

    compared += v4_steps(&chain, &engine, &mut head).await;

    println!("two blocks, one update");
    // Two blocks before one update.
    for amount in [40 * E18, 60 * E18] {
        head = chain.block(&head, &[(V3_LOW, swap(false, amount))]).await;
        chain.commit(&head).await;
    }
    assert_eq!(engine.update().unwrap(), moved(1));
    compared += chain.check(&engine, &head, 6);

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
            loaded: 6,
            ..nothing
        }
    );
    compared += chain.check(&engine, &side, 6);
    for client in [&mut quick, &mut slow] {
        assert_eq!(client.catch_up(&engine).len(), 1);
        let quotes = client.check(&engine.snapshot().unwrap(), |_| true);
        assert!(quotes > 500, "{quotes}");
    }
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
        let ahead = ahead_of(&chain, &engine, &head, &calls);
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
        same_pools(&engine, &ahead);
        if i % 10 == 0 {
            compared += chain.check(&engine, &head, 6);
        }
    }
    waits.sort_unstable();
    let trades = [
        (USDC, WETH, 3_000 * 1_000_000_000),
        (WETH, USDC, 2_000 * E18),
        (ETH, USDC, 500 * E18),
        (USDC, ETH, 300_000_000_000),
    ];
    println!("{:?}", check_swaps(&engine, &trades));
    println!(
        "commit to snapshot, 2 pools moved: median {:?}, worst {:?}",
        waits[waits.len() / 2],
        waits[waits.len() - 1]
    );
    println!("quotes compared with the contracts: {compared}, all equal");
    cancel.cancel();
    task.await.unwrap();
}

/// Swaps, a new pool, a mint and a fee change on V4.
async fn v4_steps(chain: &Chain, engine: &QuoteEngine, head: &mut BlockHeader) -> usize {
    let pool = |settings: (u32, i32)| {
        let snapshot = engine.snapshot().unwrap();
        let this = |p: &&ethrex_quote_engine::Pool| matches!(p.kind, Kind::V4 { fee, spacing, .. } if (fee, spacing) == settings);
        snapshot.pools.iter().find(this).cloned()
    };
    let sale = |settings, eth| {
        let out = pool(settings).unwrap().quote(eth, true).unwrap();
        (V4_EXECUTOR, v4_sale(settings, eth, out))
    };
    let [usual, other, unusual] = V4_POOLS;
    let nothing = Update::default();
    let mut compared = 0;
    for step in 0..6 {
        let (name, calls, expected, pools) = match step {
            0 => (
                "V4 swaps on two pools",
                vec![sale(usual, 30 * E18), sale(other, 20 * E18)],
                Update {
                    moved: 2,
                    ..nothing
                },
                5,
            ),
            1 => {
                assert!(pool(unusual).is_none());
                // Its price is not known here, so ask the contract what it gives.
                let kind = Kind::V4 {
                    id: H256::zero(),
                    fee: unusual.0,
                    spacing: unusual.1,
                    hooks: Address::zero(),
                };
                let out = chain.contract_quote(head, kind, E18 / 1_000, true);
                (
                    "V4 swap on a pool not seen before",
                    vec![(V4_EXECUTOR, v4_sale(unusual, E18 / 1_000, out))],
                    Update {
                        found: 1,
                        ..nothing
                    },
                    6,
                )
            }
            2 => {
                let State::V3(state) = pool(usual).unwrap().state else {
                    unreachable!()
                };
                let tick = tick_near(state.sqrt_price()) / usual.1 * usual.1;
                let range = (tick - 200, tick + 200);
                (
                    "V4 mint in range",
                    vec![(
                        V4_EXECUTOR,
                        v4_mint(usual, state.sqrt_price(), range, 2 * E18),
                    )],
                    Update {
                        loaded: 1,
                        ..nothing
                    },
                    6,
                )
            }
            3 => (
                "V4 swap over the new ticks",
                vec![sale(usual, 200 * E18)],
                Update {
                    moved: 1,
                    ..nothing
                },
                6,
            ),
            4 => (
                "V4 protocol fees change, not the same both ways",
                vec![(
                    V4_MANAGER,
                    format!(
                        "7e87ce7d{}{:064x}",
                        v4_key(usual.0, usual.1),
                        700 << 12 | 300
                    ),
                )],
                Update {
                    loaded: 1,
                    ..nothing
                },
                6,
            ),
            _ => (
                "V4 swap with the new fees",
                vec![sale(usual, 10 * E18)],
                Update {
                    moved: 1,
                    ..nothing
                },
                6,
            ),
        };
        let ahead = ahead_of(chain, engine, head, &calls);
        *head = chain.block(head, &calls).await;
        chain.commit(head).await;
        let t = Instant::now();
        let update = engine.update().unwrap();
        println!("{name}: {update:?} in {:?}", t.elapsed());
        same_pools(engine, &ahead);
        assert_eq!(update, expected, "{name}");
        compared += chain.check(engine, head, pools);
    }
    compared
}

/// The tick of a price, near enough to place a position around it.
fn tick_near(sqrt_price: ruint::aliases::U256) -> i32 {
    let root = f64::from(sqrt_price) / 2f64.powi(96);
    (2.0 * root.ln() / 1.0001f64.ln()) as i32
}

const USDT: &str = "dac17f958d2ee523a2206206994597c13d831ec7";
const DAI: &str = "6b175474e89094c44da98b954eedeac495271d0f";
const CRVUSD: &str = "f939e0a03fb07f59a73314e73794be0e57ac1b4e";
/// Where the crvUSD token keeps balances.
const CRVUSD_BALANCES: u64 = 1;
const CURVE_FACTORY: &str = "6a8cbed756804b16e05e741edabd5cb544ae21bf";
/// The three generations of Curve pools.
const THREE_POOL: &str = "bebc44782c7db0a1a60cb6fe97d0b483032ff1c7";
const CRVUSD_POOL: &str = "4dece678ceceb27446b35c672dc7d61f30bad69e";
const NEW_POOL: &str = "4f493b7de8aac7d55f71853688b1f7c8f0243c85";
/// Listed by the factory, but not to be followed: one is tiny, one holds a staked token, one
/// holds shares of another pool.
const DECOYS: [&str; 3] = [
    "4444444444444444444444444444444444444441",
    "4444444444444444444444444444444444444442",
    "4444444444444444444444444444444444444443",
];

/// Slot of `mapping[key]` in a Vyper contract.
fn vyper_slot(slot: u64, key: U256) -> U256 {
    let words = [H256::from_low_u64_be(slot).0, key.to_big_endian()].concat();
    U256::from_big_endian(&keccak(words).0)
}

/// The usual chain with Curve pools, their tokens, and a factory that also lists the decoys.
/// The amplification of two pools is on the move.
fn curve_genesis() -> Genesis {
    let mut genesis = genesis();
    let saved = std::fs::read(format!("{DATA}curve-pools.json")).unwrap();
    let saved: Value = serde_json::from_slice(&saved).unwrap();
    let mut storage: BTreeMap<Address, BTreeMap<U256, U256>> = BTreeMap::new();
    for s in saved["storage"].as_array().unwrap() {
        let slots = storage.entry(address(unhex(&s[0]))).or_default();
        slots.insert(number(&s[1]), number(&s[2]));
    }
    let word = |a: &str| U256::from_big_endian(&address(a).0);
    let factory = storage.get_mut(&address(CURVE_FACTORY)).unwrap();
    let (data, list) = ((1u64 << 32) + 4, (2u64 << 32) + 14);
    let pair = word(USDC) ^ word(USDT);
    let real = vyper_slot(data, word(NEW_POOL));
    let entry: Vec<_> = (0..32)
        .filter_map(|i| Some((i, *factory.get(&(real + i))?)))
        .collect();
    for (i, pool) in DECOYS.iter().chain([&NEW_POOL]).enumerate() {
        factory.insert(vyper_slot(list, pair) + i, word(pool));
        let base = vyper_slot(data, word(pool));
        factory.extend(entry.iter().map(|(i, value)| (base + *i, *value)));
    }
    factory.insert(vyper_slot(list + 1, pair), 4.into());
    factory.insert(vyper_slot(data, word(DECOYS[1])) + 24, 3.into());
    factory.insert(vyper_slot(data, word(DECOYS[2])), word(THREE_POOL));
    // All the decoys hold the same as the real pool, but the first a millionth of it.
    let real = storage[&address(NEW_POOL)].clone();
    for (i, pool) in DECOYS.iter().enumerate() {
        let mut slots = real.clone();
        if i == 0 {
            for slot in [2, 3, 17, 18] {
                *slots.get_mut(&slot.into()).unwrap() /= 1_000_000;
            }
        }
        storage.insert(address(pool), slots);
    }
    // From one amplification to another, ending a few blocks in.
    let end = genesis.timestamp + 52;
    for (pool, slot, from) in [(THREE_POOL, 6, 1_000), (NEW_POOL, 12, 90_000)] {
        let slots = storage.get_mut(&address(pool)).unwrap();
        slots.insert(slot.into(), from.into());
        slots.insert(
            (slot + 2).into(),
            genesis.timestamp.saturating_sub(100).into(),
        );
        slots.insert((slot + 3).into(), end.into());
    }
    // The third changed its own long ago, though after this chain's first block.
    let slots = storage.get_mut(&address(CRVUSD_POOL)).unwrap();
    slots.insert(12.into(), U256::zero());
    // Tokens for the swapper, and for the pools to pay out.
    let funds = U256::one() << 100;
    let holders = [EXECUTOR, THREE_POOL, CRVUSD_POOL, NEW_POOL];
    for holder in holders {
        let own = U256::from_big_endian(&H256::from(address(holder)).0);
        for token in [USDT, DAI] {
            let slots = storage.entry(address(token)).or_default();
            slots.insert(slot_of(address(holder).into(), 2), funds);
        }
        let slots = storage.entry(address(CRVUSD)).or_default();
        slots.insert(vyper_slot(CRVUSD_BALANCES, own), funds);
        let usdc = genesis.alloc.get_mut(&address(USDC)).unwrap();
        usdc.storage
            .insert(slot_of(address(holder).into(), 9), funds);
    }
    let mut codes: Vec<(Address, String)> = saved["code"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(at, code)| (address(at.trim_start_matches("0x")), unhex(code).to_owned()))
        .collect();
    codes.push((address(CURVE_FACTORY), "00".to_owned()));
    codes.extend(DECOYS.map(|pool| (address(pool), "00".to_owned())));
    for (at, code) in codes {
        let slots = storage.remove(&at).unwrap_or_default().into_iter();
        let account = GenesisAccount {
            code: hex::decode(code).unwrap().into(),
            storage: slots.filter(|(_, v)| !v.is_zero()).collect(),
            balance: U256::zero(),
            nonce: 1,
        };
        genesis.alloc.insert(at, account);
    }
    assert!(storage.is_empty(), "storage without an account");
    genesis
}

fn exchange(from: usize, to: usize, amount: u128) -> String {
    format!("3df02124{from:064x}{to:064x}{amount:064x}{:064x}", 0)
}

/// Makes every swap for real, on a copy of the state, and compares what it paid with the quote.
fn check_curve(chain: &Chain, engine: &QuoteEngine, header: &BlockHeader) -> usize {
    let sold = keccak(b"TokenExchange(address,int128,uint256,int128,uint256)");
    let snapshot = engine.snapshot().unwrap();
    assert_eq!(snapshot.hash, header.hash());
    check_client(engine);
    // 3pool serves three pairs, the others one each.
    assert_eq!(snapshot.pools.len(), 5);
    // Quotes are for the next block, and some pools move with time.
    let mut next = header.clone();
    next.timestamp += 12;
    let mut compared = 0;
    for pool in &snapshot.pools {
        let (Kind::Curve { tokens: [a, b] }, State::Stable(stable)) = (pool.kind, &pool.state)
        else {
            panic!("{pool:?}")
        };
        for (from, to, zero_for_one) in [(a, b, true), (b, a, false)] {
            let max = stable.state().balances[from] as f64 * 3.0;
            for i in 1..=40 {
                let amount = max.powf(f64::from(i) / 40.0) as u128;
                let target = format!("{:x}", pool.address);
                let data = exchange(from, to, amount);
                let swapper = address(EXECUTOR);
                let (_, logs) = chain.simulate(&next, swapper, &target, &data);
                let log = logs.iter().find(|log| log.topics[0] == sold).unwrap();
                let paid = U256::from_big_endian(&log.data[96..128]).low_u128();
                assert_eq!(
                    pool.quote(amount, zero_for_one),
                    Some(paid),
                    "{target} {from}->{to} {amount} block {}",
                    header.number
                );
                compared += 1;
            }
        }
    }
    compared
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn curve_quotes_follow_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), curve_genesis()).await;
    let mut head = chain.store.get_block_header(0).unwrap().unwrap();
    let pairs = [(USDC, USDT), (DAI, USDC), (USDT, DAI), (CRVUSD, USDC)];
    let pairs = pairs.map(|(a, b)| (address(a), address(b)));
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    let t = Instant::now();
    let first = engine.update().unwrap();
    println!("first load: {first:?} in {:?}", t.elapsed());
    assert_eq!((first.loaded, first.found), (4, 1));
    let approvals: Vec<_> = [
        (USDC, THREE_POOL),
        (USDT, THREE_POOL),
        (DAI, THREE_POOL),
        (USDC, NEW_POOL),
        (USDT, NEW_POOL),
        (USDC, CRVUSD_POOL),
        (CRVUSD, CRVUSD_POOL),
    ]
    .map(|(token, spender)| {
        let all = U256::one() << 200;
        (token, format!("095ea7b3{spender:0>64}{all:064x}"))
    })
    .into();
    const M: u128 = 1_000_000_000_000;
    let deposit = |usdc: u128, usdt: u128| {
        // `add_liquidity(uint256[],uint256)`
        format!(
            "b72df5de{:064x}{:064x}{:064x}{usdc:064x}{usdt:064x}",
            64, 0, 2
        )
    };
    // How many pools each block makes the engine read. 3pool is read every time, and the new
    // pool as long as its amplification moves: up to block 4.
    let steps: Vec<(&str, Vec<Call>, usize)> = vec![
        ("approvals", approvals, 2),
        ("new pool", vec![(NEW_POOL, exchange(0, 1, M / 3))], 2),
        ("3pool", vec![(THREE_POOL, exchange(2, 0, 20 * M))], 2),
        ("nothing, but time passes", vec![], 2),
        ("nothing", vec![], 1),
        (
            "all pools, back and forth",
            vec![
                (THREE_POOL, exchange(0, 1, 9_000_000 * E18)),
                (THREE_POOL, exchange(1, 2, M)),
                (CRVUSD_POOL, exchange(0, 1, M)),
                (NEW_POOL, exchange(1, 0, M / 2)),
                (NEW_POOL, exchange(0, 1, 77)),
            ],
            3,
        ),
        ("deposit", vec![(NEW_POOL, deposit(M, 3 * M))], 2),
        (
            "crvUSD",
            vec![(CRVUSD_POOL, exchange(1, 0, 400_000 * E18))],
            2,
        ),
    ];
    let mut compared = 0;
    for (name, calls, read) in steps {
        let ahead = ahead_of(&chain, &engine, &head, &calls);
        // In a block that comes much later the amplification is at rest. That block is never
        // proposed, so the engine must still see to it that the pool moves with time.
        let mut late = chain.build(&head, Vec::new());
        late.payload.header.timestamp += 100_000;
        engine.after_block(&late).unwrap();
        head = chain.block(&head, &calls).await;
        chain.commit(&head).await;
        let t = Instant::now();
        let update = engine.update().unwrap();
        println!("{name}: {update:?} in {:?}", t.elapsed());
        same_pools(&engine, &ahead);
        assert_eq!(
            (update.moved, update.loaded, update.found),
            (read, 0, 0),
            "{name}"
        );
        compared += check_curve(&chain, &engine, &head);
    }
    // A reorg loads everything again, the pool from the factory included.
    let parent = chain.store.get_block_header_by_hash(head.parent_hash);
    let calls = [(THREE_POOL, exchange(1, 0, 5 * M))];
    let side = chain.block(&parent.unwrap().unwrap(), &calls).await;
    chain.commit(&side).await;
    assert_eq!(engine.update().unwrap().loaded, 5);
    compared += check_curve(&chain, &engine, &side);
    let trades = [
        (USDC, USDT, 9_000 * 1_000_000_000),
        (USDT, DAI, 9_000 * 1_000_000_000),
        (DAI, USDC, 900_000 * E18),
        (CRVUSD, USDC, 900_000 * E18),
    ];
    println!("{:?}", check_swaps(&engine, &trades));
    println!("Curve quotes compared with real swaps: {compared}, all equal");
}

/// Like [`EXECUTOR`], for pools that call back by PancakeSwap's name.
const PANCAKE_EXECUTOR: &str = "4444444444444444444444444444444444444444";

/// One USDC/WETH pool of each exchange that shares Uniswap's design, with the contracts that
/// set Slipstream's fee. The clock starts at the block they were read at.
fn relatives_genesis() -> (Genesis, BTreeMap<String, String>) {
    let mut genesis = genesis();
    let file: Value =
        serde_json::from_slice(&std::fs::read(format!("{DATA}uniswap-relatives.json")).unwrap())
            .unwrap();
    genesis.timestamp = file["timestamp"].as_u64().unwrap();
    // Only these exchanges' pools.
    for factory in [
        "5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f",
        "1f98431c8ad98523631ae4a59f267346ea31f984",
        V4_MANAGER,
        V4_POSITIONS,
    ] {
        genesis
            .alloc
            .get_mut(&address(factory))
            .unwrap()
            .storage
            .clear();
    }
    for a in file["accounts"].as_array().unwrap() {
        let storage = a["storage"].as_object().unwrap().iter();
        let account = GenesisAccount {
            code: hex::decode(unhex(&a["code"])).unwrap().into(),
            storage: storage
                .map(|(slot, value)| {
                    let slot = U256::from_str_radix(slot.trim_start_matches("0x"), 16).unwrap();
                    (slot, number(value))
                })
                .collect(),
            balance: U256::zero(),
            nonce: 1,
        };
        genesis.alloc.insert(address(unhex(&a["address"])), account);
    }
    let pancake = GenesisAccount {
        code: hex::decode(EXECUTOR_CODE.trim().replace("fa461e33", "23a69e75"))
            .unwrap()
            .into(),
        nonce: 1,
        ..genesis.alloc[&address(EXECUTOR)].clone()
    };
    genesis.alloc.insert(address(PANCAKE_EXECUTOR), pancake);
    let pools: BTreeMap<String, String> = file["pools"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, pool)| (name.clone(), unhex(pool).to_owned()))
        .collect();
    let pair = &genesis.alloc[&address(&pools["sushi2"])];
    let reserves = pair.storage[&U256::from(8)];
    let low = (U256::one() << 112) - 1;
    for (token, balances, held) in [
        (USDC, 9, reserves & low),
        (WETH, 3, (reserves >> 112) & low),
    ] {
        let slots = &mut genesis.alloc.get_mut(&address(token)).unwrap().storage;
        for holder in [
            &pools["sushi3"],
            &pools["cake3"],
            &pools["slip"],
            PANCAKE_EXECUTOR,
        ] {
            slots.insert(
                slot_of(address(holder).into(), balances),
                U256::one() << 100,
            );
        }
        slots.insert(slot_of(address(&pools["sushi2"]).into(), balances), held);
    }
    (genesis, pools)
}

/// Compares every V3 pool with the swap itself, made in the block after `header`. Returns how
/// many quotes were compared, and Slipstream's fee.
fn check_relatives(chain: &Chain, engine: &QuoteEngine, header: &BlockHeader) -> (usize, u32) {
    let snapshot = engine.snapshot().unwrap();
    assert_eq!(snapshot.hash, header.hash());
    check_client(engine);
    assert_eq!(snapshot.pools.len(), 4);
    let next = BlockHeader {
        number: header.number + 1,
        timestamp: header.timestamp + 12,
        ..header.clone()
    };
    let (mut compared, mut moving_fee) = (0, 0);
    for pool in &snapshot.pools {
        let (Kind::V3 { exchange, fee, .. }, State::V3(v3)) = (pool.kind, &pool.state) else {
            continue;
        };
        let executor = match exchange {
            Exchange::Pancake => PANCAKE_EXECUTOR,
            _ => EXECUTOR,
        };
        if exchange == Exchange::Slipstream {
            moving_fee = fee;
        }
        for zero_for_one in [true, false] {
            let max = v3.max_in(zero_for_one);
            for i in 1..=40 {
                let amount = ((max as f64).powf(f64::from(i) / 40.0) as u128).clamp(1, max);
                let call = swap(zero_for_one, amount);
                let data = format!("{:0>24}{:x}{call}", "", pool.address);
                let (_, logs) = chain.simulate(&next, sender(), executor, &data);
                let log = logs
                    .iter()
                    .rfind(|log| log.address == pool.address)
                    .unwrap();
                let amounts = [0, 32].map(|at| U256::from_big_endian(&log.data[at..at + 32]));
                let [paid, out] = if zero_for_one {
                    amounts
                } else {
                    [amounts[1], amounts[0]]
                };
                let out = (!out).overflowing_add(U256::one()).0.low_u128();
                assert_eq!(paid, U256::from(amount));
                assert_eq!(
                    pool.quote(amount, zero_for_one),
                    Some(out),
                    "{:?} {amount} {zero_for_one} block {}",
                    pool.kind,
                    header.number
                );
                compared += 1;
            }
        }
    }
    (compared, moving_fee)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quotes_of_other_exchanges_follow_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    let (genesis, pools) = relatives_genesis();
    let chain = Chain::new(dir.path(), genesis).await;
    let mut head = chain.store.get_block_header(0).unwrap().unwrap();
    let engine = QuoteEngine::new(chain.store.clone(), &[(address(WETH), address(USDC))]);
    engine.update().unwrap();
    let (mut compared, first) = check_relatives(&chain, &engine, &head);
    let mut fees = vec![first];
    let slip: &'static str = pools["slip"].clone().leak();
    let sushi: &'static str = pools["sushi3"].clone().leak();
    let pair: &'static str = pools["sushi2"].clone().leak();
    let sale = engine.snapshot().unwrap().pools[0]
        .quote(5 * E18, false)
        .unwrap();
    let pay = format!("a9059cbb{pair:0>64}{:064x}", 5 * E18);
    let [_, (_, take)] = v2_sale(0, sale);
    let steps: Vec<Vec<Call>> = vec![
        vec![(slip, swap(false, 20 * E18))],
        vec![],
        vec![(slip, swap(false, 60 * E18)), (sushi, swap(false, 5 * E18))],
        vec![(WETH, pay), (pair, take)],
        vec![],
        vec![(slip, swap(true, 200_000_000_000))],
        vec![(slip, swap(true, 10_000_000)), (slip, swap(false, E18))],
        vec![],
        vec![],
        vec![(slip, swap(false, 10 * E18))],
    ];
    let mut times = Vec::new();
    for calls in steps {
        let ahead = ahead_of(&chain, &engine, &head, &calls);
        head = chain.block(&head, &calls).await;
        chain.commit(&head).await;
        let t = Instant::now();
        engine.update().unwrap();
        times.push(t.elapsed());
        same_pools(&engine, &ahead);
        let (more, fee) = check_relatives(&chain, &engine, &head);
        compared += more;
        fees.push(fee);
    }
    let trades = [
        (USDC, WETH, 3_000 * 1_000_000_000),
        (WETH, USDC, 2_000 * E18),
        (ETH, USDC, 30 * E18),
        (USDC, ETH, 30_000_000_000),
    ];
    println!("{:?}", check_swaps(&engine, &trades));
    println!("quotes of other exchanges compared with real swaps: {compared}, all equal");
    println!("Slipstream fee by block: {fees:?}, updates {times:?}");
    fees.dedup();
    assert!(fees.len() > 2, "the fee never moved");
}

/// Lista's USDC/USDT pool, added to a chain that has both tokens.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lista_quotes_equal_real_swaps() {
    let dir = tempfile::tempdir().unwrap();
    let mut genesis = fluid_genesis();
    let file: Value =
        serde_json::from_slice(&std::fs::read(format!("{DATA}lista.json")).unwrap()).unwrap();
    for a in file["accounts"].as_array().unwrap() {
        let word = |s: &str| U256::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
        let storage = a["storage"].as_object().unwrap().iter();
        let account = GenesisAccount {
            code: hex::decode(unhex(&a["code"])).unwrap().into(),
            storage: storage
                .map(|(slot, value)| (word(slot), number(value)))
                .collect(),
            balance: U256::zero(),
            nonce: 1,
        };
        genesis.alloc.insert(address(unhex(&a["address"])), account);
    }
    let lista = address(unhex(&file["pool"]));
    // No Fluid pools here.
    let fluid = address(FLUID_FACTORY);
    genesis.alloc.get_mut(&fluid).unwrap().storage.clear();
    for (token, balances) in [(USDC, 9), (USDT, 2)] {
        let slots = &mut genesis.alloc.get_mut(&address(token)).unwrap().storage;
        slots.insert(slot_of(lista.into(), balances), U256::one() << 100);
    }
    let chain = Chain::new(dir.path(), genesis).await;
    let engine = QuoteEngine::new(chain.store.clone(), &[(address(USDC), address(USDT))]);
    engine.update().unwrap();
    let snapshot = engine.snapshot().unwrap();
    let pool = snapshot.pools.iter().find(|p| p.address == lista).unwrap();
    let State::V3(v3) = &pool.state else {
        panic!("{pool:?}")
    };
    assert_eq!(snapshot.pools.len(), 1);
    for (token_in, token_out, zero_for_one) in [(USDC, USDT, true), (USDT, USDC, false)] {
        let max = v3.max_in(zero_for_one).min(10_000_000_000_000);
        for i in 1..=100 {
            let share = f64::from(i) / 100.0;
            let amount_in = ((1_000.0 * (max as f64 / 1_000.0).powf(share)) as u128).min(max);
            let order = Order {
                token_in: address(token_in),
                token_out: address(token_out),
                amount_in,
                gas_price: 0.0,
                sender: None,
                recipient: None,
                slippage: 0,
                deadline: None,
                tip: 0,
            };
            let Some(quote) = pool.quote(amount_in, zero_for_one).filter(|out| *out > 0) else {
                panic!("no quote for {amount_in}")
            };
            let swap = engine.swap(&order).unwrap();
            assert_eq!(swap.amount_out, quote, "{amount_in} {zero_for_one}");
        }
    }
}

/// PancakeSwap V2 has a fee of its own. Ring's pool holds wrapped tokens, and pays no more than
/// its wrappers have. Each is on a chain without other pools.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quotes_of_relatives_of_v2_equal_real_swaps() {
    let file: Value =
        serde_json::from_slice(&std::fs::read(format!("{DATA}v2-relatives.json")).unwrap())
            .unwrap();
    for name in ["cake", "ring"] {
        let dir = tempfile::tempdir().unwrap();
        let mut genesis = genesis();
        for factory in [
            "5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f",
            "1f98431c8ad98523631ae4a59f267346ea31f984",
            V4_MANAGER,
            V4_POSITIONS,
        ] {
            let account = genesis.alloc.get_mut(&address(factory)).unwrap();
            account.storage.clear();
        }
        let other = if name == "cake" {
            "eb2a625b704d73e82946d8d026e1f588eed06416"
        } else {
            "1097053fd2ea711dad45caccc45eff7548fcb362"
        };
        for a in file["accounts"].as_array().unwrap() {
            let place = address(unhex(&a["address"]));
            if place == address(other) {
                continue;
            }
            let word = |s: &str| U256::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
            let storage = a["storage"].as_object().unwrap().iter();
            let account = GenesisAccount {
                code: hex::decode(unhex(&a["code"])).unwrap().into(),
                storage: storage
                    .map(|(slot, value)| (word(slot), number(value)))
                    .collect(),
                balance: U256::zero(),
                nonce: 1,
            };
            genesis.alloc.insert(place, account);
        }
        for held in file["held"].as_array().unwrap() {
            let token = address(unhex(&held[0]));
            let balances = if token == address(WETH) { 3 } else { 9 };
            let slot = slot_of(address(unhex(&held[1])).into(), balances);
            let slots = &mut genesis.alloc.get_mut(&token).unwrap().storage;
            slots.insert(slot, number(&held[2]));
        }
        let chain = Chain::new(dir.path(), genesis).await;
        let head = chain.store.get_block_header(0).unwrap().unwrap();
        let engine = QuoteEngine::new(chain.store.clone(), &[(address(USDC), address(WETH))]);
        engine.update().unwrap();
        let snapshot = engine.snapshot().unwrap();
        let [pool] = &snapshot.pools[..] else {
            panic!("{name}: {:?}", snapshot.pools)
        };
        assert_eq!(pool.address, address(unhex(&file[name])));
        let State::V2(v2) = &pool.state else {
            panic!("{pool:?}")
        };
        let mut gas = Vec::new();
        for (token_in, token_out, least, most) in [
            (USDC, WETH, 1_000, 10u128.pow(14)),
            (WETH, USDC, E18 / 1_000_000, 100_000 * E18),
        ] {
            let zero_for_one = pool.token0 == address(token_in);
            let limit = v2.most[usize::from(zero_for_one)];
            let (mut filled, mut refused) = (0, 0);
            for i in 0..=100 {
                let share = f64::from(i) / 100.0;
                let amount_in = (least as f64 * (most as f64 / least as f64).powf(share)) as u128;
                let order = Order {
                    token_in: address(token_in),
                    token_out: address(token_out),
                    amount_in,
                    gas_price: 0.0,
                    sender: None,
                    recipient: None,
                    slippage: 0,
                    deadline: None,
                    tip: 0,
                };
                match pool.quote(amount_in, zero_for_one) {
                    Some(quote) => {
                        let swap = engine.swap(&order).unwrap();
                        assert_eq!(swap.amount_out, quote, "{name} {amount_in} {token_in}");
                        gas.push(swap.gas);
                        filled += 1;
                    }
                    None => {
                        assert_eq!(name, "ring");
                        assert!(engine.swap(&order).is_err());
                        refused += 1;
                    }
                }
            }
            println!("{name}: {filled} quotes equal real swaps, {refused} past {limit}");
            assert!(filled > 30 && (refused > 0) == (name == "ring"));
        }
        println!(
            "{name}: gas {:?} to {:?}",
            gas.iter().min(),
            gas.iter().max()
        );
        let guess = snapshot
            .route(address(WETH), address(USDC), E18, 0.0)
            .unwrap()
            .gas
            + SWAP_GAS;
        assert!(gas.iter().all(|gas| gas.abs_diff(guess) < guess / 5));
        if name == "ring" {
            // The wrapper can get more without any word from the pool.
            let holder = unhex(&file["held"][0][1]);
            let pay = format!("a9059cbb{holder:0>64}{:064x}", 3 * E18);
            let next = chain.block(&head, &[(WETH, pay)]).await;
            chain.commit(&next).await;
            engine.update().unwrap();
            let after = engine.snapshot().unwrap();
            let State::V2(now) = &after.pools[0].state else {
                panic!("{after:?}")
            };
            let weth = usize::from(pool.token1 == address(WETH));
            assert_eq!(now.most[weth], v2.most[weth] + 3 * E18);
        }
    }
}

/// Market makers, and the prices a builder had for the next block. `alone` leaves all other
/// pools out.
fn makers_genesis(file: &Value, alone: bool) -> (Genesis, MakerPrices) {
    let word = |s: &str| U256::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
    let mut genesis = genesis();
    // Metric's prices are signed for a chain.
    genesis.config.chain_id = 1;
    genesis.timestamp = file["timestamp"].as_u64().unwrap();
    for factory in [
        "5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f",
        "1f98431c8ad98523631ae4a59f267346ea31f984",
        V4_MANAGER,
        V4_POSITIONS,
    ]
    .into_iter()
    .filter(|_| alone)
    {
        let account = genesis.alloc.get_mut(&address(factory)).unwrap();
        account.storage.clear();
    }
    for a in file["accounts"].as_array().unwrap() {
        let storage = a["storage"].as_object().unwrap().iter();
        let storage = storage.map(|(slot, value)| (word(slot), number(value)));
        let place = address(unhex(&a["address"]));
        if let Some(token) = genesis.alloc.get_mut(&place) {
            token.storage.extend(storage);
            continue;
        }
        let account = GenesisAccount {
            code: hex::decode(unhex(&a["code"])).unwrap().into(),
            storage: storage.collect(),
            balance: number(&a["balance"]),
            nonce: 1,
        };
        genesis.alloc.insert(place, account);
    }
    for (token, slot, decimals) in [(WETH, 2, 18), (USDC, 6, 6)] {
        let token = genesis.alloc.get_mut(&address(token)).unwrap();
        token.storage.insert(U256::from(slot), U256::from(decimals));
    }
    let mut changes: BTreeMap<Address, AccountUpdate> = BTreeMap::new();
    // The chain here starts at the block before.
    let mut prices = MakerPrices {
        number: 1,
        time: 0,
        changes: Vec::new(),
        venues: Vec::new(),
    };
    for venue in file["feed"]["result"]["venues"].as_array().unwrap() {
        prices.time = 1_606_824_023 + 12 * venue["slot"].as_u64().unwrap();
        for (account, change) in venue["stateOverride"].as_object().unwrap() {
            let account = address(account.trim_start_matches("0x"));
            let update = changes
                .entry(account)
                .or_insert_with(|| AccountUpdate::new(account));
            for (slot, value) in change["stateDiff"].as_object().unwrap() {
                let slot = H256(word(slot).to_big_endian());
                update.added_storage.insert(slot, number(value));
            }
        }
    }
    prices.changes = changes.into_values().collect();
    // The builder has no say over tokens: this would leave USDC without decimals.
    let mut bad = AccountUpdate::new(address(USDC));
    bad.added_storage
        .insert(H256::from_low_u64_be(6), U256::zero());
    prices.changes.push(bad);
    (genesis, prices)
}

/// Makers against what mainnet's own node answered for the same swaps.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn makers_give_what_mainnet_says() {
    let file: Value =
        serde_json::from_slice(&std::fs::read(format!("{DATA}makers.json")).unwrap()).unwrap();
    let word = |s: &str| U256::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
    let (genesis, prices) = makers_genesis(&file, true);
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis).await;
    let engine = QuoteEngine::new(chain.store.clone(), &[(address(USDC), address(WETH))]);
    engine.update().unwrap();
    assert!(engine.snapshot().unwrap().pools.is_empty());
    assert!(engine.makers().is_none());
    let late = MakerPrices {
        number: 2,
        ..prices.clone()
    };
    assert!(matches!(
        engine.price_makers(&late),
        Err(AheadError::OtherBlock(2))
    ));
    let t = Instant::now();
    let makers = engine.price_makers(&prices).unwrap();
    println!(
        "{} makers priced in {:?}",
        makers.snapshot.pools.len(),
        t.elapsed()
    );
    assert!(Arc::ptr_eq(&engine.makers().unwrap(), &makers));
    let pools = &makers.snapshot.pools;
    let (mut close, mut refused, mut worst) = (0, 0, 0.0f64);
    let mut best: BTreeMap<(Address, u128), u128> = BTreeMap::new();
    for answer in file["answers"].as_array().unwrap() {
        let maker = address(unhex(&answer["maker"]));
        let token_in = address(unhex(&answer["tokenIn"]));
        let amount_in = number(&answer["amount"]).as_u128();
        let theirs = answer["out"].as_str().map_or(0, |out| word(out).as_u128());
        let name = MAKERS.iter().find(|m| m.1 == maker).unwrap().0;
        let Some(pool) = pools.iter().find(|pool| pool.address == maker) else {
            // It takes prices for one block number only, and this chain starts at zero.
            assert_eq!(name, "stelaxis");
            continue;
        };
        let Some(ours) = pool.quote(amount_in, pool.token0 == token_in) else {
            // Kipseli fills one more, at a price far below everybody's.
            assert!(theirs == 0 || (name, amount_in) == ("kipseli", 300_000_000_000));
            refused += 1;
            continue;
        };
        let off = (ours as f64 / theirs as f64 - 1.0).abs();
        assert!(off < 1e-4, "{name} {amount_in}: {ours}, not {theirs}");
        worst = worst.max(off);
        close += 1;
        let best = best.entry((token_in, amount_in)).or_default();
        *best = theirs.max(*best);
    }
    println!("{close} quotes at most {worst:.1e} off, {refused} refused");
    assert_eq!((close, refused), (37, 13));
    // Whole swaps, which can split over several makers.
    for ((token_in, amount_in), best) in best {
        let order = Order {
            token_in,
            token_out: address(if token_in == address(WETH) {
                USDC
            } else {
                WETH
            }),
            amount_in,
            gas_price: 0.0,
            sender: None,
            recipient: None,
            slippage: 2,
            deadline: None,
            tip: 0,
        };
        let swap = engine.swap_after(&order, &makers).unwrap();
        let gain = swap.amount_out as f64 / best as f64 - 1.0;
        println!(
            "{amount_in}: {} makers give {:.2} bps more than the best alone, {} gas, {} expected",
            swap.route.legs.len(),
            gain * 1e4,
            swap.gas,
            swap.route.gas + SWAP_GAS
        );
        assert!(gain > -1e-4);
        // Without the prices nobody fills it.
        assert!(engine.swap(&order).is_err());
    }
}

/// A maker that only the feed names is found by trying what the feed says is its.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn makers_that_only_the_feed_names_are_found() {
    let file: Value =
        serde_json::from_slice(&std::fs::read(format!("{DATA}makers.json")).unwrap()).unwrap();
    let (mut genesis, mut prices) = makers_genesis(&file, true);
    // Sends the token bought: the amount times slot 0, in 1e-18. Half of it if there is a tip.
    let code = "63a9059cbb60e01b5f52608435600452483a11600101670de0b6b3a76400005f54604435020404602452\
                5f5f60445f5f6024355af100";
    let [maker, twin, part] = [0x71, 0x72, 0x73].map(Address::repeat_byte);
    for place in [maker, twin] {
        let account = GenesisAccount {
            code: hex::decode(code).unwrap().into(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        };
        genesis.alloc.insert(place, account);
        let usdc = genesis.alloc.get_mut(&address(USDC)).unwrap();
        usdc.storage
            .insert(slot_of(place.into(), 9), U256::from(9_000_000_000_000u64));
        let mut price = AccountUpdate::new(place);
        price
            .added_storage
            .insert(H256::zero(), U256::from(9_000_000_000u64));
        prices.changes.push(price);
    }
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis).await;
    let engine = QuoteEngine::new(chain.store.clone(), &[(address(USDC), address(WETH))]);
    engine.update().unwrap();
    let found = |prices: &MakerPrices| {
        let pools = &engine.price_makers(prices).unwrap().snapshot.pools;
        let ours = pools.iter().filter(|p| [maker, twin].contains(&p.address));
        (pools.len(), ours.cloned().collect::<Vec<_>>())
    };
    let (named, none) = found(&prices);
    assert!(named > 2 && none.is_empty(), "{named} {none:?}");
    // It lists parts that do not trade, and even a token.
    prices.venues = vec![Venue {
        name: "New".to_owned(),
        contracts: vec![part, address(USDC), maker, twin],
        pairs: vec![(address(WETH), address(USDC))],
    }];
    for _ in 0..2 {
        let (all, ours) = found(&prices);
        assert_eq!((all, ours.len()), (named + 2, 2));
        let sells_weth = ours[0].token0 == address(WETH);
        assert_eq!(ours[0].quote(E18, sells_weth), Some(9_000_000_000));
    }
    // Both contracts trade, but it is one maker: a route takes one of them, for all it needs.
    let makers = engine.price_makers(&prices).unwrap();
    let route = makers
        .snapshot
        .route(address(WETH), address(USDC), 500 * E18, 0.0);
    let route = route.unwrap();
    let legs = route
        .legs
        .iter()
        .map(|leg| makers.snapshot.pools[leg.pool].address);
    assert_eq!(legs.filter(|a| [maker, twin].contains(a)).count(), 1);
    // A round without its price does not send it away.
    let without = MakerPrices {
        changes: Vec::new(),
        ..prices.clone()
    };
    assert_eq!(found(&without).1.len(), 0);
    assert_eq!(found(&prices).1.len(), 2);
    // The run of a swap pays the sender's tip, and this maker gives half for that.
    let makers = engine.price_makers(&prices).unwrap();
    let [plain, tipped] = [0, 1_000_000_000].map(|tip| {
        let order = Order {
            token_in: address(WETH),
            token_out: address(USDC),
            amount_in: E18,
            gas_price: 0.0,
            sender: None,
            recipient: None,
            slippage: 9_990,
            deadline: None,
            tip,
        };
        engine.swap_after(&order, &makers).unwrap().amount_out
    });
    assert!(tipped * 10 < plain * 6, "{plain} {tipped}");
    // For another pair it is not asked.
    prices.venues[0].pairs = vec![(address(WETH), Address::repeat_byte(9))];
    assert_eq!(found(&prices).0, named);
}

/// Shows one price and signs for another, at a contract that pays what it is told.
struct Signer {
    shows: Arc<AtomicU64>,
    signs: Arc<AtomicU64>,
    pays: Arc<AtomicU64>,
    asked: Arc<AtomicU64>,
    until: Arc<AtomicU64>,
}

impl MakerByRequest for Signer {
    fn name(&self) -> &'static str {
        "signer"
    }

    fn trades(&self, _: &Request) -> bool {
        true
    }

    fn about(&self, _: &Request, decimals: [u32; 2]) -> Option<u128> {
        assert_eq!(decimals, [18, 6]);
        Some(self.shows.load(Ordering::Relaxed).into())
    }

    fn sign(&self, request: &Request) -> Option<Signed> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        let words = [
            request.sold.into(),
            request.bought.into(),
            H256::from_low_u64_be(self.pays.load(Ordering::Relaxed)),
            H256::zero(),
            H256::from(request.recipient),
        ];
        Some(Signed {
            to: Address::repeat_byte(0x74),
            data: [&[0; 4][..], &words.map(|word| word.0).concat()]
                .concat()
                .into(),
            amount_out: self.signs.load(Ordering::Relaxed).into(),
            until: self.until.load(Ordering::Relaxed),
        })
    }
}

/// A maker's signed order takes the place of a route only if it gives more, and keeps its word.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orders_by_request_have_to_beat_the_route() {
    let mut genesis = genesis();
    for (token, slot, decimals) in [(WETH, 2, 18), (USDC, 6, 6)] {
        let token = genesis.alloc.get_mut(&address(token)).unwrap();
        token.storage.insert(U256::from(slot), U256::from(decimals));
    }
    // Sends the third word of the token in the second to the fifth, and answers with the amount.
    let code = "63a9059cbb60e01b5f526084356004526044356024525f5f60445f5f6024355af1506044355f525f6020\
                525f60405260605ff3";
    let filler = Address::repeat_byte(0x74);
    let account = GenesisAccount {
        code: hex::decode(code).unwrap().into(),
        storage: BTreeMap::new(),
        balance: U256::zero(),
        nonce: 1,
    };
    genesis.alloc.insert(filler, account);
    let usdc = genesis.alloc.get_mut(&address(USDC)).unwrap();
    usdc.storage
        .insert(slot_of(filler.into(), 9), U256::from(9_000_000_000_000u64));
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis).await;
    let engine = QuoteEngine::new(chain.store.clone(), &[(address(USDC), address(WETH))]);
    engine.update().unwrap();
    let order = Order {
        token_in: address(WETH),
        token_out: address(USDC),
        amount_in: E18,
        gas_price: 0.0,
        sender: Some(Address::repeat_byte(0x55)),
        recipient: Some(Address::repeat_byte(0x56)),
        slippage: 10,
        deadline: None,
        tip: 0,
    };
    let route = engine.swap(&order).unwrap();
    // Nobody to ask.
    let same = engine.or_by_request(&order, engine.swap(&order)).unwrap();
    assert_eq!((same.data, same.filled), (route.data.clone(), None));
    let [shows, signs, pays, asked, until]: [Arc<AtomicU64>; 5] = Default::default();
    let head = engine.snapshot().unwrap().number;
    let now = chain
        .store
        .get_block_header(head)
        .unwrap()
        .unwrap()
        .timestamp;
    until.store(now + 30, Ordering::Relaxed);
    engine.ask_maker(Box::new(Signer {
        shows: Arc::clone(&shows),
        signs: Arc::clone(&signs),
        pays: Arc::clone(&pays),
        asked: Arc::clone(&asked),
        until: Arc::clone(&until),
    }));
    let best = route.amount_out as u64;
    // What it shows, signs for and pays, whether it is asked, and whether that is taken.
    for (show, sign, pay, asks, taken) in [
        (best - 1, best + 9, best + 9, false, false),
        (best + 9, best - 1, best - 1, true, false),
        (best + 9, best + 9, best + 8, true, false),
        (best + 9, best + 9, 0, true, false),
        (best + 9, best + 5, best + 5, true, true),
    ] {
        shows.store(show, Ordering::Relaxed);
        signs.store(sign, Ordering::Relaxed);
        pays.store(pay, Ordering::Relaxed);
        let before = asked.load(Ordering::Relaxed);
        let swap = engine.or_by_request(&order, engine.swap(&order)).unwrap();
        assert_eq!(asked.load(Ordering::Relaxed) - before, u64::from(asks));
        assert_eq!(swap.filled.is_some(), taken, "{show} {sign} {pay}");
        if taken {
            assert_eq!((swap.to, swap.amount_out), (filler, u128::from(pay)));
            assert_eq!((swap.min_out, swap.route.legs.len()), (u128::from(sign), 0));
            // It has to be allowed at the maker's contract.
            assert_eq!(
                swap.lacks,
                Some(Lacks {
                    balance: true,
                    approval: true
                })
            );
        } else {
            assert_eq!(swap.data, route.data);
        }
    }
    // Better than the route still, but nothing after the sender's deadline: not a late order, and
    // no question at all once it has passed.
    for (deadline, asks, taken) in [(now + 40, 1, true), (now + 20, 1, false), (1, 0, false)] {
        let order = Order {
            deadline: Some(deadline),
            ..order
        };
        let before = asked.load(Ordering::Relaxed);
        let swap = engine.or_by_request(&order, engine.swap(&order));
        assert_eq!(asked.load(Ordering::Relaxed) - before, asks);
        assert_eq!(swap.is_ok_and(|swap| swap.filled.is_some()), taken);
    }
    // Without a sender there is nobody to sign for.
    let nobody = Order {
        sender: None,
        ..order
    };
    let swap = engine.or_by_request(&nobody, engine.swap(&nobody)).unwrap();
    assert!(swap.filled.is_none());
}

/// A swap through market makers brings a second route for blocks without their prices.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swaps_through_makers_fall_back_to_other_pools() {
    let file: Value =
        serde_json::from_slice(&std::fs::read(format!("{DATA}makers.json")).unwrap()).unwrap();
    let (mut genesis, prices) = makers_genesis(&file, false);
    let deployed = GenesisAccount {
        code: hex::decode(include_str!("../contracts/Router.hex").trim())
            .unwrap()
            .into(),
        storage: BTreeMap::new(),
        balance: U256::zero(),
        nonce: 1,
    };
    genesis.alloc.insert(router(), deployed);
    let executor = address(EXECUTOR);
    for (token, allowances) in [(WETH, 4), (USDC, 10)] {
        let by_spender = H256(slot_of(executor.into(), allowances).to_big_endian());
        let slot = keccak([H256::from(router()).0, by_spender.0].concat());
        let token = genesis.alloc.get_mut(&address(token)).unwrap();
        let slot = U256::from_big_endian(&slot.0);
        token.storage.insert(slot, U256::one() << 100);
    }
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis).await;
    let engine = QuoteEngine::new(chain.store.clone(), &[(address(USDC), address(WETH))]);
    engine.update().unwrap();
    let makers = engine.price_makers(&prices).unwrap();
    let recipient = Address::repeat_byte(0x55);
    let orders = [
        (WETH, USDC, E18),
        (WETH, USDC, 50 * E18),
        (USDC, WETH, 3_000_000_000),
        (USDC, WETH, 100_000_000_000),
    ]
    .map(|(token_in, token_out, amount_in)| Order {
        token_in: address(token_in),
        token_out: address(token_out),
        amount_in,
        gas_price: 0.0,
        sender: Some(executor),
        recipient: Some(recipient),
        slippage: 0,
        deadline: None,
        tip: 0,
    });
    let mut swaps = Vec::new();
    for order in orders {
        let swap = engine.swap_after(&order, &makers).unwrap();
        let plain = engine.swap(&order).unwrap();
        let Some(fallback) = &swap.fallback else {
            assert_eq!(swap.data, plain.data);
            continue;
        };
        println!(
            "{}: {} with makers in {} gas, {} without in {} gas, {} gas for the plain swap",
            order.amount_in,
            swap.amount_out,
            swap.gas,
            fallback.amount_out,
            fallback.gas,
            plain.gas
        );
        // The better route where there are prices, and no less than the plain one elsewhere.
        assert!(swap.amount_out > plain.amount_out);
        assert_eq!(fallback.amount_out, plain.amount_out);
        assert_eq!(swap.min_out, plain.min_out);
        assert!(swap.gas < swap.gas_limit && fallback.gas < swap.gas_limit);
        // Where gas costs more than the makers add, the plain route stays.
        let dear = Order {
            gas_price: swap.amount_out as f64,
            ..order
        };
        assert!(
            engine
                .swap_after(&dear, &makers)
                .unwrap()
                .fallback
                .is_none()
        );
        swaps.push((order, swap, plain));
    }
    assert!(!swaps.is_empty(), "no maker beats the pools");
    // For real, in blocks without the prices.
    let mut head = chain.store.get_block_header(0).unwrap().unwrap();
    let target: &'static str = hex::encode(router()).leak();
    let (order, swap, plain) = &swaps[0];
    let slot = |token| {
        let balances = if token == address(WETH) { 3 } else { 9 };
        H256(slot_of(recipient.into(), balances).to_big_endian())
    };
    let got = |head: &BlockHeader| {
        let view = chain.store.state_view(head.state_root).unwrap().unwrap();
        let got = view.storage_at(order.token_out, slot(order.token_out));
        got.unwrap().unwrap_or_default().as_u128()
    };
    head = chain
        .block(&head, &[(target, hex::encode(&swap.data))])
        .await;
    chain.commit(&head).await;
    let mut had = got(&head);
    assert_eq!(had, plain.amount_out);
    // Where the first route works, but for what it is asked for or the gas it gets. The second
    // is no good in the first case, so there the first has to do.
    engine.update().unwrap();
    let legs_at = 4 + 8 * 32;
    let bad = |good: &[u8]| {
        let mut bad = good.to_vec();
        bad[1] = 0x3f;
        bad
    };
    for (least, gas, first_works) in [
        (1, 3_000_000, true),
        (u128::MAX, 3_000_000, false),
        (1, 60_000, false),
    ] {
        let order = Order {
            slippage: 1,
            ..*order
        };
        let plain = engine.swap(&order).unwrap();
        let length =
            usize::try_from(U256::from_big_endian(&plain.data[legs_at - 32..legs_at])).unwrap();
        let good = &plain.data[legs_at..legs_at + length];
        let second = if first_works {
            bad(good)
        } else {
            good.to_vec()
        };
        let mut legs = vec![2];
        legs.extend(u128::to_be_bytes(least));
        legs.extend(u32::to_be_bytes(gas));
        legs.extend(&u32::try_from(length).unwrap().to_be_bytes()[1..]);
        legs.extend(good);
        legs.extend(second);
        let mut data = plain.data[..legs_at - 32].to_vec();
        data.extend(U256::from(legs.len()).to_big_endian());
        data.extend(legs);
        data.resize(data.len().next_multiple_of(32) + 4, 0);
        head = chain.block(&head, &[(target, hex::encode(data))]).await;
        chain.commit(&head).await;
        let now = got(&head);
        assert_eq!(now - had, plain.amount_out, "{least} {gas}");
        had = now;
        engine.update().unwrap();
    }
}

/// Curve's pools for unequal tokens, Balancer's and Maverick's: found through the registries that
/// mainnet has, and compared with what mainnet answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn registries_lead_to_pools_that_give_what_mainnet_says() {
    const DAI: &str = "6b175474e89094c44da98b954eedeac495271d0f";
    const USDS: &str = "dc035d45d973e3ec169d2276ddab16f1e407384f";
    const USDT: &str = "dac17f958d2ee523a2206206994597c13d831ec7";
    const WBTC: &str = "2260fac5e5542a773aa44fbcfedf7c193bc2c599";
    let file: Value =
        serde_json::from_slice(&std::fs::read(format!("{DATA}registries.json")).unwrap()).unwrap();
    let mut genesis = genesis();
    genesis.timestamp = file["timestamp"].as_u64().unwrap();
    let word = |s: &str| U256::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
    for a in file["accounts"].as_array().unwrap() {
        let storage = a["storage"].as_object().unwrap().iter();
        let storage = storage.map(|(slot, value)| (word(slot), number(value)));
        let place = address(unhex(&a["address"]));
        let account = genesis
            .alloc
            .entry(place)
            .or_insert_with(|| GenesisAccount {
                code: hex::decode(unhex(&a["code"])).unwrap().into(),
                storage: BTreeMap::new(),
                balance: number(&a["balance"]),
                nonce: 1,
            });
        account.storage.extend(storage);
    }
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis).await;
    let pairs = [
        (WETH, USDC),
        (WETH, USDT),
        (WETH, WBTC),
        (WBTC, USDT),
        (WBTC, USDC),
        (USDC, USDT),
        (USDC, USDS),
        (DAI, USDS),
        (DAI, USDC),
        (DAI, USDT),
    ]
    .map(|(a, b)| (address(a), address(b)));
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    let t = Instant::now();
    engine.update().unwrap();
    println!("found and tried in {:?}", t.elapsed());
    let snapshot = engine.snapshot().unwrap();
    let (mut close, mut refused, mut worst) = (BTreeMap::new(), 0, 0.0f64);
    for answer in file["answers"].as_array().unwrap() {
        let at = |name: &str| address(unhex(&answer[name]));
        let count = |name: &str| answer[name].as_str().unwrap().parse::<u128>().unwrap();
        let (token_in, token_out) = (at("tokenIn"), at("tokenOut"));
        let (amount, theirs) = (count("amount"), count("out"));
        let pool = snapshot.pools.iter().find(|pool| {
            let tokens = [pool.token0, pool.token1];
            pool.address == at("pool") && tokens.contains(&token_in) && tokens.contains(&token_out)
        });
        let pool = pool.unwrap_or_else(|| panic!("not found: {answer}"));
        let ours = pool.quote(amount, pool.token0 == token_in);
        let name = match pool.kind {
            Kind::CurveTried { unequal: true, .. } => "curve",
            Kind::Balancer => "balancer",
            Kind::Maverick => "maverick",
            kind => panic!("{kind:?}"),
        };
        let Some(ours) = ours else {
            // Either mainnet refuses as well, or the pool pays less than half its first price.
            refused += 1;
            continue;
        };
        // Between two trials the engine counts on a little less than the pool pays.
        let off = 1.0 - ours as f64 / theirs as f64;
        assert!((-1e-6..3e-4).contains(&off), "{answer}: {ours}");
        worst = worst.max(off);
        *close.entry(name).or_insert(0) += 1;
    }
    println!("{close:?} quotes at most {worst:.1e} under, {refused} refused");
    let expected = [("balancer", 24), ("curve", 68), ("maverick", 17)];
    assert_eq!((close, refused), (BTreeMap::from(expected), 17));

    // Whole swaps, small and large.
    let mut used = BTreeMap::new();
    for (token_in, token_out, one) in [
        (USDT, WBTC, 1e6),
        (WBTC, USDT, 2e3),
        (USDC, WBTC, 1e6),
        (WETH, WBTC, 6e14),
        (WBTC, WETH, 2e3),
        (WETH, USDT, 6e14),
        (USDT, DAI, 1e6),
        (DAI, USDC, 1e18),
        (USDS, DAI, 1e18),
        (USDC, USDS, 1e6),
        (USDC, USDT, 1e6),
    ] {
        for dollars in [20.0, 900.0, 5_000.0, 200_000.0] {
            let order = Order {
                token_in: address(token_in),
                token_out: address(token_out),
                amount_in: (one * dollars) as u128,
                gas_price: 0.0,
                sender: None,
                recipient: None,
                slippage: 10,
                deadline: None,
                tip: 0,
            };
            // The small pools here cannot take the large trades.
            let Ok(swap) = engine.swap(&order) else {
                assert!(dollars > 900.0, "{token_in} {token_out} {dollars}");
                continue;
            };
            let more = swap.amount_out as f64 / swap.route.amount_out as f64 - 1.0;
            assert!((-1e-5..1e-3).contains(&more), "{more}");
            for leg in &swap.route.legs {
                let pool = &swap.snapshot.pools[leg.pool];
                *used.entry(pool.address).or_insert(0) += 1;
            }
            println!(
                "{dollars}: {} legs, {:.2} bps more than planned, {} gas, {} expected",
                swap.route.legs.len(),
                more * 1e4,
                swap.gas,
                swap.route.gas + SWAP_GAS
            );
        }
    }
    println!("used {used:?}");
    let tried = |pool: &&Pool| {
        matches!(
            pool.kind,
            Kind::CurveTried { .. } | Kind::Balancer | Kind::Maverick
        )
    };
    let tried: BTreeSet<_> = snapshot
        .pools
        .iter()
        .filter(tried)
        .map(|p| p.address)
        .collect();
    let unused: Vec<_> = tried
        .iter()
        .filter(|pool| !used.contains_key(*pool))
        .collect();
    assert!(unused.is_empty(), "{unused:?}");
}

/// Staking and Sky's contracts, at the rates mainnet's own contracts told.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn converters_give_their_own_rates() {
    const DAI: &str = "6b175474e89094c44da98b954eedeac495271d0f";
    const USDS: &str = "dc035d45d973e3ec169d2276ddab16f1e407384f";
    const WSTETH: &str = "7f39c581f595b53c5cb19bd0b3f8da6c935e2ca0";
    const WEETH: &str = "cd5fe23c85820f7b72d0926fc9b05b43e359b7ee";
    const RETH: &str = "ae78736cd615f374d3085123a210448e74fc6393";
    let file: Value =
        serde_json::from_slice(&std::fs::read(format!("{DATA}converters.json")).unwrap()).unwrap();
    let mut genesis = genesis();
    genesis.timestamp = file["timestamp"].as_u64().unwrap();
    for factory in [
        "5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f",
        "1f98431c8ad98523631ae4a59f267346ea31f984",
        V4_MANAGER,
        V4_POSITIONS,
    ] {
        let account = genesis.alloc.get_mut(&address(factory)).unwrap();
        account.storage.clear();
    }
    let word = |s: &str| U256::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
    for a in file["accounts"].as_array().unwrap() {
        let storage = a["storage"].as_object().unwrap().iter();
        let storage = storage.map(|(slot, value)| (word(slot), number(value)));
        let place = address(unhex(&a["address"]));
        let account = genesis
            .alloc
            .entry(place)
            .or_insert_with(|| GenesisAccount {
                code: hex::decode(unhex(&a["code"])).unwrap().into(),
                storage: BTreeMap::new(),
                balance: number(&a["balance"]),
                nonce: 1,
            });
        account.storage.extend(storage);
    }
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis).await;
    let pairs = [
        (WETH, WSTETH),
        (WETH, WEETH),
        (WETH, RETH),
        (DAI, USDS),
        (USDC, DAI),
        (USDC, USDS),
    ]
    .map(|(a, b)| (address(a), address(b)));
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    engine.update().unwrap();
    let snapshot = engine.snapshot().unwrap();
    for pool in &snapshot.pools {
        println!("{:?}", pool.kind);
    }
    let rate = |name: &str| number(&file["rates"][name]).as_u128() as f64 / 1e18;
    // Rocket Pool keeps 0.05% of deposits.
    let rates = [
        (WETH, WSTETH, 1e18, rate("wsteth")),
        (WETH, WEETH, 1e18, rate("weeth")),
        (WETH, RETH, 1e18, rate("reth") * 0.9995),
        (DAI, USDS, 1e18, 1.0),
        (USDS, DAI, 1e18, 1.0),
        (USDC, DAI, 1e6, 1e12),
        (DAI, USDC, 1e18, 1e-12),
        (USDC, USDS, 1e6, 1e12),
        (USDS, USDC, 1e18, 1e-12),
    ];
    let order = |token_in, token_out, amount_in| Order {
        token_in: address(token_in),
        token_out: address(token_out),
        amount_in,
        gas_price: 0.0,
        sender: None,
        recipient: None,
        slippage: 1,
        deadline: None,
        tip: 0,
    };
    for (token_in, token_out, one, rate) in rates {
        for amount in [0.03, 1.0, 77.7, 900.0] {
            let amount = (amount * one) as u128;
            let direct = snapshot.best(address(token_in), address(token_out), amount);
            let (pool, quote) = direct.unwrap_or_else(|| panic!("{token_in} {token_out}"));
            let swap = engine.swap(&order(token_in, token_out, amount)).unwrap();
            let fair = amount as f64 * rate;
            println!(
                "{:?} {amount}: quote {quote}, swap {}, fair {fair:.0}, {} gas, {} expected",
                pool.kind,
                swap.amount_out,
                swap.gas,
                swap.route.gas + SWAP_GAS
            );
            for got in [quote, swap.amount_out] {
                assert!((got as f64 / fair - 1.0).abs() < 2e-6);
            }
        }
    }
    // No way back: Lido and ether.fi make people wait, and Rocket Pool has nothing at hand.
    for token in [WSTETH, WEETH, RETH] {
        assert!(engine.swap(&order(token, WETH, E18)).is_err());
    }
}

/// Builds transactions for trades of these tokens, small to huge and both ways. On the exchanges'
/// own contracts, each must give exactly what the route promises. Returns the kinds of pool
/// that took part, with how many swaps there were in each.
fn check_swaps(engine: &QuoteEngine, trades: &[(&str, &str, u128)]) -> BTreeMap<String, usize> {
    check_client(engine);
    let mut kinds = BTreeMap::new();
    for (token_in, token_out, most) in trades {
        for share in [1, 40, 1_000, 30_000] {
            let order = Order {
                token_in: address(token_in),
                token_out: address(token_out),
                amount_in: most / share,
                gas_price: 0.0,
                sender: None,
                recipient: None,
                slippage: 0,
                deadline: None,
                tip: 0,
            };
            let t = Instant::now();
            let swap = engine
                .swap(&order)
                .unwrap_or_else(|e| panic!("{order:?}: {e}"));
            let took = t.elapsed();
            let legs = &swap.route.legs;
            let used: Vec<String> = legs
                .iter()
                .map(|leg| {
                    let kind = format!("{:?}", swap.snapshot.pools[leg.pool].kind);
                    let loan = if leg.borrowed { " borrowed" } else { "" };
                    format!("{}{loan}", kind.split(" {").next().unwrap())
                })
                .collect();
            assert_eq!(swap.amount_out, swap.route.amount_out, "{order:?} {used:?}");
            let guess = swap.route.gas + SWAP_GAS;
            assert!(
                swap.gas / 2 < guess && guess < swap.gas * 3 / 2,
                "{guess} gas expected, {} taken: {used:?}",
                swap.gas
            );
            if share == 1 {
                println!("swap of {} legs, {} gas, {took:?}", legs.len(), swap.gas);
            }
            for kind in used {
                *kinds.entry(kind).or_default() += 1;
            }
        }
    }
    kinds
}

/// What the engine expects of these calls while they wait in the mempool.
fn ahead_of(
    chain: &Chain,
    engine: &QuoteEngine,
    head: &BlockHeader,
    calls: &[(&str, String)],
) -> Arc<Ahead> {
    let view = chain.store.state_view(head.state_root).unwrap().unwrap();
    let first = view.account_state(sender()).unwrap().unwrap().nonce;
    let mempool = Mempool::new(100);
    let mut waiting = Vec::new();
    for ((to, data), nonce) in calls.iter().zip(first..) {
        let transaction = MempoolTransaction::new(chain.sign(nonce, to, data), sender());
        let hash = transaction.transaction().hash(&NativeCrypto);
        waiting.push(transaction.clone());
        mempool
            .add_transaction(hash, sender(), transaction, None, None)
            .unwrap();
    }
    let ahead = engine.after_mempool(&mempool).unwrap();
    assert_eq!(ahead.transactions, calls.len());
    let given = engine.after(waiting.clone()).unwrap();
    assert_eq!(pools(&given.snapshot, true), pools(&ahead.snapshot, true));
    // The node's own builder has run them too, and nothing needs to run again.
    let txs = waiting.iter().map(|tx| tx.transaction().clone()).collect();
    let built = engine.after_block(&chain.build(head, txs)).unwrap();
    assert_eq!(built.transactions, calls.len());
    assert_eq!(pools(&built.snapshot, true), pools(&ahead.snapshot, true));
    // A route has to work right after them.
    let deep = ahead.snapshot.pools.iter().find(|pool| {
        matches!(
            pool.kind,
            Kind::V3 { .. } | Kind::Curve { .. } | Kind::Fluid { .. }
        )
    });
    if let Some(pool) = deep {
        let order = Order {
            token_in: pool.token0,
            token_out: pool.token1,
            amount_in: if pool.token0 == address(USDC) {
                50_000_000
            } else {
                E18
            },
            gas_price: 0.0,
            sender: None,
            recipient: None,
            slippage: 0,
            deadline: None,
            tip: 0,
        };
        let swap = engine.swap_after(&order, &ahead).unwrap();
        assert_eq!(swap.amount_out, swap.route.amount_out);
        let same = engine.swap_after(&order, &built).unwrap();
        assert_eq!(same.amount_out, swap.amount_out);
    }
    if waiting.len() > 1 {
        waiting.remove(0);
        assert!(matches!(
            engine.after(waiting),
            Err(AheadError::CannotRun(..))
        ));
    }
    ahead
}

/// The pools of a snapshot. Without `all`, only those that time alone does not move.
fn pools(snapshot: &Snapshot, all: bool) -> BTreeMap<String, String> {
    let slipstream = Exchange::Slipstream;
    let pools = snapshot.pools.iter().filter(|pool| match pool.kind {
        Kind::V2 { .. } | Kind::V4 { .. } => !matches!(pool.state, State::Sampled(_)),
        Kind::V3 { exchange, .. } => all || exchange != slipstream,
        _ => all,
    });
    let name = |pool: &Pool| format!("{:?} {} {}", pool.kind, pool.address, pool.token0);
    pools
        .map(|pool| (name(pool), format!("{:?}", pool.state)))
        .collect()
}

/// The block has to leave the pools as expected before it.
fn same_pools(engine: &QuoteEngine, ahead: &Ahead) {
    let mut real = pools(&engine.snapshot().unwrap(), false);
    let expected = pools(&ahead.snapshot, false);
    // Those that the block brought to light are new.
    real.retain(|name, _| expected.contains_key(name));
    assert!(real == expected);
}

/// Tokens that are copies of USDC, and their pools with WETH: copies of [`PAIR`], [`V3_LOW`] and
/// [`V3_MID`].
const TOKENS: [(&str, [&str; 3]); 2] = [
    (
        "a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1",
        [
            "b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1",
            "b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2",
            "b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3",
        ],
    ),
    (
        "a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2",
        [
            "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1",
            "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2",
            "c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3",
        ],
    ),
];

/// The usual chain with [`TOKENS`].
fn tokens_genesis() -> Genesis {
    let mut genesis = genesis();
    let factories = [
        ("5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f", 2, None),
        ("1f98431c8ad98523631ae4a59f267346ea31f984", 5, Some(500)),
        ("1f98431c8ad98523631ae4a59f267346ea31f984", 5, Some(3_000)),
    ];
    let word = |a: &str| U256::from_big_endian(&address(a).0);
    for (token, copies) in TOKENS {
        let mut coin = genesis.alloc[&address(USDC)].clone();
        for ((original, copy), (factory, slot, fee)) in
            [PAIR, V3_LOW, V3_MID].iter().zip(copies).zip(factories)
        {
            let mut pool = genesis.alloc[&address(original)].clone();
            // The V3 pools have their tokens and their own address in their code.
            let code = hex::encode(&pool.code);
            let code = code.replace(USDC, token).replace(original, copy);
            pool.code = hex::decode(code).unwrap().into();
            for value in pool.storage.values_mut() {
                if *value == word(USDC) {
                    *value = word(token);
                }
            }
            genesis.alloc.insert(address(copy), pool);
            let weth = genesis.alloc.get_mut(&address(WETH)).unwrap();
            for (slots, slot) in [(&mut weth.storage, 3), (&mut coin.storage, 9)] {
                let held = slots[&slot_of(address(original).into(), slot)];
                slots.insert(slot_of(address(copy).into(), slot), held);
            }
            let nested = |a: Address, base: U256| {
                U256::from_big_endian(&keccak([H256::from(a).0, base.to_big_endian()].concat()).0)
            };
            let mut place = nested(address(WETH), nested(address(token), slot.into()));
            if let Some(fee) = fee {
                let key = [H256::from_low_u64_be(fee).0, place.to_big_endian()];
                place = U256::from_big_endian(&keccak(key.concat()).0);
            }
            let factory = genesis.alloc.get_mut(&address(factory)).unwrap();
            factory.storage.insert(place, word(copy));
        }
        genesis.alloc.insert(address(token), coin);
    }
    genesis
}

/// An engine that is asked for tokens as it goes must know the same as one that was told of them
/// at the start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn follows_any_token_once_asked() {
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), tokens_genesis()).await;
    let mut head = chain.store.get_block_header(0).unwrap().unwrap();
    let [(one, ones), (two, twos)] = TOKENS;
    // Of all three tokens, and of those that a route for one or the other can go through.
    let told = [&[USDC, one, two][..], &[USDC, one], &[USDC, two]].map(|tokens| {
        let pairs = tokens.iter().map(|token| (address(token), address(WETH)));
        QuoteEngine::new(chain.store.clone(), &pairs.collect::<Vec<_>>())
    });
    let update = || {
        for told in &told {
            told.update().unwrap();
        }
    };
    let engine = QuoteEngine::for_any_token(chain.store.clone(), &[]).with_at_most(3);
    update();
    engine.update().unwrap();
    let count = || engine.snapshot().unwrap().pools.len();
    let follow = |a: &str, b: &str| {
        let t = Instant::now();
        engine.follow_tokens(address(a), address(b)).unwrap();
        println!("followed in {:?}", t.elapsed());
    };
    let route = |engine: &QuoteEngine, a: &str, b: &str, amount| {
        let snapshot = engine.snapshot().unwrap();
        snapshot.route(address(a), address(b), amount, 0.0)
    };
    let core = count();
    assert!(core >= 5);
    assert!(engine.follows(address(USDC), Address::zero()));
    assert!(!engine.follows(address(one), address(USDC)));
    assert!(route(&engine, one, USDC, E18).is_none());

    // An address that is no token leaves nothing behind.
    follow(USDC, "dddddddddddddddddddddddddddddddddddddddd");
    assert_eq!(count(), core);

    follow(one, USDC);
    assert!(engine.follows(address(one), address(USDC)));
    assert!(engine.follows(address(one), Address::zero()));
    assert_eq!(count(), core + 3);
    // Nothing links the two directly, so only their pools with WETH come.
    follow(one, two);
    assert_eq!(count(), core + 6);

    const M: u128 = 1_000_000_000_000;
    // The swapper pays in WETH and USDC only.
    let steps: Vec<Vec<Call>> = vec![
        vec![(ones[1], swap(false, 50 * E18))],
        vec![],
        vec![
            (ones[2], swap(false, 90 * E18)),
            (twos[2], swap(false, 200 * E18)),
            (V3_LOW, swap(true, 3 * M)),
        ],
        vec![(V3_LOW, mint(203_000, 203_800, 3 * E18))],
        vec![(twos[1], swap(false, 2_000 * E18))],
    ];
    // A client that wants one pair has the pools that its routes can use, and finds the same.
    let client = std::cell::RefCell::new(Client::new(&[(one, two)]));
    let mut compared = 0;
    let compare = |compared: &mut usize| {
        let mut client = client.borrow_mut();
        client.catch_up(&engine);
        let snapshot = engine.snapshot().unwrap();
        assert!(client.check(&snapshot, |_| true) > 0);
        for share in [1, 30, 1_000] {
            let route = route(&engine, one, two, 5 * M / share).unwrap();
            let own = client
                .book
                .route(address(one).0, address(two).0, 5 * M / share, 0.0);
            let off = own.unwrap().amount_out as f64 / route.amount_out as f64 - 1.0;
            assert!(off.abs() < 1e-6, "{off}");
        }
        let (ours, theirs) = (engine.snapshot().unwrap(), told[0].snapshot().unwrap());
        assert_eq!(ours.hash, theirs.hash);
        assert!(pools(&ours, true) == pools(&theirs, true));
        for (a, b, most, same) in [
            (one, USDC, 5 * M, 1),
            (USDC, one, 5 * M, 1),
            (one, two, 5 * M, 0),
            (two, WETH, 5 * M, 2),
            (WETH, one, 900 * E18, 1),
        ] {
            let told = &told[same];
            for share in [1, 30, 1_000, 100_000] {
                let [ours, theirs] = [&engine, told].map(|engine| {
                    let route = route(engine, a, b, most / share);
                    route.unwrap_or_else(|| panic!("no route for {} {a} in {b}", most / share))
                });
                let (ours, theirs) = (ours.amount_out as f64, theirs.amount_out as f64);
                assert!((ours / theirs - 1.0).abs() < 1e-6, "{ours} {theirs}");
                *compared += 1;
            }
            let worth = |engine: &QuoteEngine| {
                let snapshot = engine.snapshot().unwrap();
                snapshot.worth_of_wei(address(b)).unwrap()
            };
            // It prices gas. Going by the deepest pool is close enough while others are off.
            let off = worth(&engine) / worth(told) - 1.0;
            assert!(off.abs() < 0.03, "{a} {b} {off}");
        }
    };
    compare(&mut compared);
    for calls in steps {
        let ahead = ahead_of(&chain, &engine, &head, &calls);
        head = chain.block(&head, &calls).await;
        chain.commit(&head).await;
        engine.update().unwrap();
        update();
        same_pools(&engine, &ahead);
        compare(&mut compared);
    }
    println!("{compared} routes compared");
    // The router gets what the routes say.
    let trades = [(one, USDC, 5 * M), (USDC, two, 5 * M), (one, two, 5 * M)];
    println!("{:?}", check_swaps(&engine, &trades));

    // A reorg loads everything again, what was asked for too.
    let parent = chain.store.get_block_header_by_hash(head.parent_hash);
    let calls = [(ones[2], swap(false, 70 * E18))];
    let side = chain.block(&parent.unwrap().unwrap(), &calls).await;
    chain.commit(&side).await;
    engine.update().unwrap();
    update();
    compare(&mut compared);

    // Each client gets the pools of its tokens only, and pools go when their token does.
    let on = |pool: &Pool, token: &str| [pool.token0, pool.token1].contains(&address(token));
    let snapshot = engine.snapshot().unwrap();
    let mut first = Client::new(&[(USDC, one)]);
    first.catch_up(&engine);
    first.check(&snapshot, |pool| !on(pool, two));
    assert_eq!(first.book.pools().len(), core + 3);

    // Room for one: the token asked for last stays.
    let small = QuoteEngine::for_any_token(chain.store.clone(), &[]).with_at_most(1);
    small.update().unwrap();
    let mut client = Client::new(&[]);
    client.catch_up(&small);
    let mut numbers = Vec::new();
    for token in [one, two, one, two] {
        small.follow_tokens(address(token), address(USDC)).unwrap();
        let told = client.catch_up(&small);
        assert_eq!((told.len(), told[0].added.len()), (1, 3));
        assert_eq!(
            told[0].removed.len(),
            if numbers.is_empty() { 0 } else { 3 }
        );
        client.check(&small.snapshot().unwrap(), |_| true);
        numbers.push(
            told[0]
                .added
                .iter()
                .map(|pool| pool.pool)
                .collect::<BTreeSet<_>>(),
        );
        assert_eq!(small.snapshot().unwrap().pools.len(), core + 3);
        assert!(small.follows(address(token), address(USDC)));
        assert!(route(&small, token, USDC, M).is_some());
    }
    assert!(!small.follows(address(one), address(USDC)));
    assert!(route(&small, one, USDC, M).is_none());
    // No number is used again.
    let all: BTreeSet<_> = numbers.iter().flatten().collect();
    assert_eq!(all.len(), 12);

    // What a subscription is on stays, whatever else is asked for. There is not room for two.
    let small = Arc::new(small);
    let held = small.hold(&[(address(one), address(USDC))]).unwrap();
    let again = small.hold(&[(address(USDC), address(one))]);
    assert!(again.is_some() && small.hold(&[(address(two), address(USDC))]).is_none());
    for token in [one, two, one, two] {
        small.follow_tokens(address(token), address(USDC)).unwrap();
        assert!(small.follows(address(one), address(USDC)));
        assert!(!small.follows(address(two), address(USDC)));
    }
    drop(held);
    assert!(small.hold(&[(address(two), address(USDC))]).is_none());
    drop(again);
    assert!(small.hold(&[(address(two), address(USDC))]).is_some());
}

/// Pools of Curve and Fluid are listed by exchange rather than looked up by token. Those of a
/// token outside the core must still come when it is asked for, and go with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn follows_any_token_on_curve_and_fluid() {
    let mut fluid = fluid_genesis();
    let stable = fluid.alloc.get_mut(&address(FLUID_STABLE)).unwrap();
    let code = hex::encode(&stable.code);
    assert!(code.contains(USDT));
    stable.code = hex::decode(code.replace(USDT, CRVUSD)).unwrap().into();
    for (genesis, exchange) in [(curve_genesis(), "Curve"), (fluid, "Fluid")] {
        let dir = tempfile::tempdir().unwrap();
        let chain = Chain::new(dir.path(), genesis).await;
        let told = [(USDC, CRVUSD), (USDT, CRVUSD), (DAI, CRVUSD)];
        let told = told.map(|(a, b)| (address(a), address(b)));
        let told = QuoteEngine::new(chain.store.clone(), &told);
        let engine = QuoteEngine::for_any_token(chain.store.clone(), &[]);
        told.update().unwrap();
        engine.update().unwrap();
        let ours = |engine: &QuoteEngine| {
            let mut pools = pools(&engine.snapshot().unwrap(), true);
            pools.retain(|name, _| name.starts_with(exchange));
            pools
        };
        let core = ours(&engine);
        let follow = |engine: &QuoteEngine| {
            let usdc = address(USDC);
            engine.follow_tokens(address(CRVUSD), usdc).unwrap();
        };
        follow(&engine);
        let mut came = ours(&engine);
        came.retain(|name, _| !core.contains_key(name));
        assert_eq!(came.len(), 1, "{exchange}");
        assert!(came == ours(&told), "{exchange}");
        // With room for none, it goes at once, however often it is asked for.
        let none = QuoteEngine::for_any_token(chain.store.clone(), &[]).with_at_most(0);
        none.update().unwrap();
        follow(&none);
        follow(&none);
        assert!(ours(&none) == core, "{exchange}");
    }
}

const FLUID_STABLE: &str = "667701e51b4d1ca244f17c78f7ab8744b4c99f9b";
const FLUID_ETHER: &str = "836951eb21f3df98273517b7249dceff270d34bf";
/// Nearly empty.
const FLUID_SMALL: &str = "ea734b615888c669667038d11950f44b177f15c0";
const FLUID_FACTORY: &str = "91716c4eda1fb55e84bf8b4c7085f84285c19085";
const FLUID_LENDER: &str = "52aa899454998be5b000ad077a46bbe360f4e497";

/// Fluid's factory, lending contract and USDC pools, on a local chain.
fn fluid_genesis() -> Genesis {
    let mut genesis = genesis();
    let file: Value =
        serde_json::from_slice(&std::fs::read(format!("{DATA}fluid.json")).unwrap()).unwrap();
    genesis.timestamp = file["timestamp"].as_u64().unwrap();
    // No pools but Fluid's.
    for factory in [
        "5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f",
        "1f98431c8ad98523631ae4a59f267346ea31f984",
        V4_MANAGER,
        V4_POSITIONS,
    ] {
        let account = genesis.alloc.get_mut(&address(factory)).unwrap();
        account.storage.clear();
    }
    let words = |storage: &Value| -> BTreeMap<U256, U256> {
        let word = |s: &str| U256::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
        let storage = storage.as_object().unwrap().iter();
        storage
            .map(|(slot, value)| (word(slot), word(value.as_str().unwrap())))
            .collect()
    };
    for a in file["accounts"].as_array().unwrap() {
        let account = GenesisAccount {
            code: hex::decode(unhex(&a["code"])).unwrap().into(),
            storage: words(&a["storage"]),
            balance: U256::zero(),
            nonce: 1,
        };
        genesis.alloc.insert(address(unhex(&a["address"])), account);
    }
    genesis
        .alloc
        .get_mut(&address(FLUID_LENDER))
        .unwrap()
        .balance = number(&file["lender_ether"]);
    genesis.alloc.get_mut(&address(EXECUTOR)).unwrap().balance = U256::one() << 100;
    let deployed = GenesisAccount {
        code: hex::decode(include_str!("../contracts/Router.hex").trim())
            .unwrap()
            .into(),
        storage: BTreeMap::new(),
        balance: U256::zero(),
        nonce: 1,
    };
    genesis.alloc.insert(router(), deployed);
    let funds = U256::one() << 100;
    let executor = H256::from(address(EXECUTOR));
    for (token, balances, allowances) in [(USDC, 9, 10), (USDT, 2, 5)] {
        let slots = &mut genesis.alloc.get_mut(&address(token)).unwrap().storage;
        if token == USDC {
            slots.extend(words(&file["usdc"]));
        }
        slots.insert(slot_of(executor, balances), funds);
        let router = hex::encode(router());
        for pool in [FLUID_STABLE, FLUID_ETHER, FLUID_SMALL, &router] {
            let by_spender = H256(slot_of(executor, allowances).to_big_endian());
            let slot = keccak([H256::from(address(pool)).0, by_spender.0].concat());
            slots.insert(U256::from_big_endian(&slot.0), funds);
        }
    }
    genesis
}

fn fluid_swap(zero_for_one: bool, amount: u128) -> String {
    let to = U256::from_big_endian(&[0x77; 20]);
    format!(
        "2668dfaa{:064x}{amount:064x}{:064x}{to:064x}",
        u8::from(zero_for_one),
        0
    )
}

/// Compares quotes with real swaps in the block after `header`, from the smallest to several
/// times the largest that fits. Returns how many were equal, and how many both refused.
fn check_fluid(chain: &Chain, engine: &QuoteEngine, header: &BlockHeader) -> (usize, usize) {
    let snapshot = engine.snapshot().unwrap();
    assert_eq!(snapshot.hash, header.hash());
    check_client(engine);
    let next = BlockHeader {
        number: header.number + 1,
        timestamp: header.timestamp + 12,
        ..header.clone()
    };
    let (mut equal, mut refused) = (0, 0);
    for pool in &snapshot.pools {
        let State::Fluid(fluid) = &pool.state else {
            panic!("{pool:?}")
        };
        for zero_for_one in [true, false] {
            let ether = !zero_for_one && pool.token1.is_zero();
            let max = fluid.max_in(zero_for_one).max(1_000_000_000) as f64;
            let least = if ether { 1e11 } else { 10.0 };
            for i in 0..=60 {
                let share = f64::from(i) / 50.0;
                let amount = (least * (max / least).powf(share)) as u128;
                let tx = GenericTransaction {
                    from: address(EXECUTOR),
                    to: TxKind::Call(pool.address),
                    gas: Some(30_000_000),
                    input: hex::decode(fluid_swap(zero_for_one, amount))
                        .unwrap()
                        .into(),
                    value: if ether { amount.into() } else { U256::zero() },
                    ..Default::default()
                };
                let db = StoreVmDatabase::new_with_state_view(chain.store.clone(), header.clone())
                    .unwrap();
                let mut evm = Evm::new_for_l1_pooled(db, Arc::clone(&chain.crypto));
                let done = evm
                    .simulate_tx_from_generic(&tx, &next, ExecutionGasCap::Lifted)
                    .unwrap();
                let theirs = match &done {
                    ExecutionResult::Success { output, .. } => {
                        Some(U256::from_big_endian(output).low_u128())
                    }
                    _ => None,
                };
                let ours = pool.quote(amount, zero_for_one);
                // The nearly empty pool has less debt than the engine leaves in place.
                let left_out = address(FLUID_SMALL) == pool.address && !zero_for_one;
                assert!(
                    ours == theirs || (left_out && ours.is_none()),
                    "{:#x} {amount} {zero_for_one} max {max} block {}: {ours:?} {done:?}",
                    pool.address,
                    header.number
                );
                match ours {
                    Some(_) => equal += 1,
                    None => refused += 1,
                }
            }
        }
    }
    (equal, refused)
}

#[tokio::test(flavor = "multi_thread")]
async fn fluid_quotes_follow_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), fluid_genesis()).await;
    let mut head = chain.store.get_block_header(0).unwrap().unwrap();
    let pairs = [(USDC, USDT), (USDC, WETH)].map(|(a, b)| (address(a), address(b)));
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    let t = Instant::now();
    println!("found {:?} in {:?}", engine.update().unwrap(), t.elapsed());
    let (mut equal, mut refused) = check_fluid(&chain, &engine, &head);
    let million = 1_000_000_000_000;
    let steps: Vec<Vec<Call>> = vec![
        vec![(FLUID_STABLE, fluid_swap(true, million))],
        vec![],
        vec![(FLUID_STABLE, fluid_swap(false, 3 * million + 7))],
        vec![(FLUID_ETHER, fluid_swap(true, 9_000_000_001))],
        vec![
            (FLUID_STABLE, fluid_swap(true, 9 * million)),
            (FLUID_ETHER, fluid_swap(true, 1_000_000)),
        ],
        vec![],
        vec![(FLUID_STABLE, fluid_swap(true, 6 * million))],
        vec![(FLUID_STABLE, fluid_swap(false, 20 * million))],
        vec![],
    ];
    let mut times = Vec::new();
    for calls in steps {
        let ahead = ahead_of(&chain, &engine, &head, &calls);
        head = chain.block(&head, &calls).await;
        chain.commit(&head).await;
        let t = Instant::now();
        engine.update().unwrap();
        times.push(t.elapsed());
        same_pools(&engine, &ahead);
        let (more, less) = check_fluid(&chain, &engine, &head);
        (equal, refused) = (equal + more, refused + less);
    }
    let trades = [
        (USDC, USDT, 9_000 * 1_000_000_000),
        (USDT, USDC, 5_000 * 1_000_000_000),
        (USDC, ETH, 100_000_000_000),
        (USDC, WETH, 100_000_000_000),
        (ETH, USDT, 40 * E18),
        (WETH, USDC, 40 * E18),
    ];
    println!("{:?}", check_swaps(&engine, &trades));
    // Then for real, in a block.
    let executor = address(EXECUTOR);
    let recipient = Address::repeat_byte(0x55);
    let order = Order {
        token_in: address(USDC),
        token_out: address(USDT),
        amount_in: 2_000_000_000_000,
        gas_price: 0.0,
        sender: Some(executor),
        recipient: Some(recipient),
        slippage: 10,
        deadline: None,
        tip: 0,
    };
    let swap = engine.swap(&order).unwrap();
    assert!(!swap.undeployed);
    let ready = Lacks {
        balance: false,
        approval: false,
    };
    assert_eq!(swap.lacks, Some(ready));
    let target: &'static str = hex::encode(swap.to).leak();
    head = chain
        .block(&head, &[(target, hex::encode(&swap.data))])
        .await;
    chain.commit(&head).await;
    let view = chain.store.state_view(head.state_root).unwrap().unwrap();
    let slot = H256(slot_of(recipient.into(), 2).to_big_endian());
    let got = view.storage_at(address(USDT), slot).unwrap();
    assert_eq!(got, Some(swap.amount_out.into()));
    engine.update().unwrap();
    let stranger = Order {
        sender: Some(Address::repeat_byte(0x66)),
        ..order
    };
    let swap = engine.swap(&stranger).unwrap();
    let nothing = Lacks {
        balance: true,
        approval: true,
    };
    assert_eq!(swap.lacks, Some(nothing));
    println!("Fluid quotes compared with real swaps: {equal} equal, {refused} refused by both");
    println!("updates {times:?}");
}

const SDAI: &str = "83f20f44975d03b1b09e64809b757c47f942beea";

fn probe_file() -> Value {
    serde_json::from_slice(&std::fs::read(format!("{DATA}probe.json")).unwrap()).unwrap()
}

/// Mainnet's four busiest V4 pools of these tokens whose hooks change swaps, and Sky's savings
/// vault. As in the file, with the router in place and an executor that has all the tokens.
fn probe_genesis(file: &Value) -> Genesis {
    let mut genesis = genesis();
    genesis.timestamp = file["timestamp"].as_u64().unwrap();
    for factory in [
        "5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f",
        "1f98431c8ad98523631ae4a59f267346ea31f984",
    ] {
        let account = genesis.alloc.get_mut(&address(factory)).unwrap();
        account.storage.clear();
    }
    for a in file["accounts"].as_array().unwrap() {
        let storage = a["storage"].as_object().unwrap().iter();
        let word = |s: &str| U256::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
        let account = GenesisAccount {
            code: hex::decode(unhex(&a["code"])).unwrap().into(),
            storage: storage
                .map(|(slot, value)| (word(slot), word(value.as_str().unwrap())))
                .collect(),
            balance: word(a["balance"].as_str().unwrap()),
            nonce: 1,
        };
        genesis.alloc.insert(address(unhex(&a["address"])), account);
    }
    let code = include_str!("../contracts/Router.hex").trim();
    let deployed = GenesisAccount {
        code: hex::decode(code).unwrap().into(),
        storage: BTreeMap::new(),
        balance: U256::zero(),
        nonce: 1,
    };
    genesis.alloc.insert(router(), deployed);
    let funds = U256::one() << 100;
    let executor = H256::from(address(EXECUTOR));
    for (token, balances, allowances) in [
        (USDC, 9, 10),
        (USDT, 2, 5),
        (WETH, 3, 4),
        (DAI, 2, 3),
        (SDAI, 1, 2),
    ] {
        let storage = &mut genesis.alloc.get_mut(&address(token)).unwrap().storage;
        storage.insert(slot_of(executor, balances), funds);
        let of_executor = H256(slot_of(executor, allowances).to_big_endian());
        let slot = keccak([H256::from(router()).0, of_executor.0].concat());
        storage.insert(U256::from_big_endian(&slot.0), funds);
    }
    // What the position manager knows of the pools.
    let positions = genesis.alloc.get_mut(&address(V4_POSITIONS)).unwrap();
    for pool in file["pools"].as_array().unwrap() {
        let mut short = [0; 32];
        short[..25].copy_from_slice(&hex::decode(unhex(&pool["id"])).unwrap()[..25]);
        let base = slot_of(H256(short), 10);
        let word = |name: &str| U256::from_big_endian(address(unhex(&pool[name])).as_bytes());
        let number = |name: &str| U256::from(pool[name].as_u64().unwrap());
        let middle = word("token1") | number("fee") << 160 | number("spacing") << 184;
        positions.storage.insert(base, word("token0"));
        positions.storage.insert(base + 1, middle);
        positions.storage.insert(base + 2, word("hooks"));
    }
    genesis
}

/// A call to the router for one swap in one pool of the file, or in the vault.
fn probe_call(file: &Value, name: &str, token_in: &str, amount: u128) -> String {
    let as_token = |t: &str| if t == ETH { WETH } else { t }.to_owned();
    let pools = file["pools"].as_array().unwrap();
    let pool = pools
        .iter()
        .find(|pool| pool["id"].as_str().unwrap().starts_with(name));
    let (lock, kind, at, tokens, tail) = match pool {
        Some(pool) => (
            1,
            2,
            V4_MANAGER,
            [unhex(&pool["token0"]), unhex(&pool["token1"])],
            format!(
                "{:06x}{:06x}{}",
                pool["fee"].as_u64().unwrap(),
                pool["spacing"].as_u64().unwrap(),
                unhex(&pool["hooks"])
            ),
        ),
        None => (0, 5, SDAI, [DAI, SDAI], "0".repeat(52)),
    };
    let forward = as_token(tokens[0]) == token_in;
    let (sold, bought) = if forward {
        (tokens[0], tokens[1])
    } else {
        (tokens[1], tokens[0])
    };
    let kind = kind | if forward { 0x80 } else { 0 };
    let legs = format!("{lock:02x}{kind:02x}{at}{sold}{bought}{amount:032x}{amount:032x}{tail}");
    format!(
        "d475bd3b{token_in:0>64}{amount:064x}{:0>64}{:064x}{:0>64}{:064x}{:064x}{:064x}{legs:0<256}",
        as_token(bought),
        1,
        "55".repeat(20),
        u64::MAX,
        224,
        legs.len() / 2
    )
}

/// Compares the curves with real swaps, between the samples too. Returns the number of swaps
/// and the largest shares by which a curve was under and over.
fn check_probed(
    chain: &Chain,
    file: &Value,
    engine: &QuoteEngine,
    header: &BlockHeader,
) -> (usize, f64, f64) {
    let snapshot = engine.snapshot().unwrap();
    check_client(engine);
    let mut next = header.clone();
    next.timestamp += 12;
    next.number += 1;
    let (mut swaps, mut under, mut over) = (0, 0.0f64, 0.0f64);
    for pool in &snapshot.pools {
        let State::Sampled(curve) = &pool.state else {
            panic!("{pool:?}");
        };
        let name = match pool.kind {
            Kind::V4 { id, .. } => format!("{id:#x}"),
            _ => "vault".to_owned(),
        };
        for zero_for_one in [true, false] {
            let sold = if zero_for_one {
                pool.token0
            } else {
                pool.token1
            };
            let sold = if sold.is_zero() { address(WETH) } else { sold };
            let max = curve.max_in(zero_for_one);
            assert!(max > 0, "{pool:?} {zero_for_one}");
            for i in 12..=40 {
                let amount = (max as f64).powf(f64::from(i) / 40.0) as u128;
                let data = probe_call(file, &name, &hex::encode(sold), amount.min(max));
                let target = hex::encode(router());
                let real = chain.try_call(&next, address(EXECUTOR), &target, &data);
                let ours = pool.quote(amount.min(max), zero_for_one);
                // Dust gives nothing on either side.
                let (Some(real), Some(ours)) = (real, ours) else {
                    continue;
                };
                let real = U256::from_big_endian(&real).low_u128();
                // Below that, one unit of rounding is a large share.
                if real.min(amount) > 1_000_000 {
                    let share = ours as f64 / real as f64 - 1.0;
                    if share.abs() > 1e-4 {
                        println!("{name} {zero_for_one} {amount} of {max}: {share:.1e}");
                    }
                    (under, over) = (under.max(-share), over.max(share));
                }
                swaps += 1;
            }
        }
    }
    (swaps, under, over)
}

#[tokio::test(flavor = "multi_thread")]
async fn pools_with_rules_of_their_own_are_followed_by_trying_them() {
    let file = probe_file();
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), probe_genesis(&file)).await;
    let mut head = chain.store.get_block_header(0).unwrap().unwrap();
    // The router on this chain gives what mainnet answered. One pool only trades in blocks where
    // its owner has set a price, so this has to be the same block.
    let mut then = head.clone();
    then.number = file["block"].as_u64().unwrap();
    let target: &'static str = hex::encode(router()).leak();
    let answers = file["answers"].as_array().unwrap();
    for answer in answers {
        let text = |i: usize| answer[i].as_str().unwrap();
        let amount = text(2).parse().unwrap();
        let data = probe_call(&file, text(0), text(1).trim_start_matches("0x"), amount);
        let (output, _) = chain.simulate(&then, address(EXECUTOR), target, &data);
        assert_eq!(
            U256::from_big_endian(&output).to_string(),
            text(3),
            "{answer}"
        );
    }
    println!("{} answers of mainnet, all equal", answers.len());

    let pairs = [(USDC, WETH), (USDC, USDT), (DAI, SDAI)].map(|(a, b)| (address(a), address(b)));
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    let t = Instant::now();
    println!("vault: {:?} in {:?}", engine.update().unwrap(), t.elapsed());
    assert_eq!(engine.snapshot().unwrap().pools.len(), 1);
    // A swap in each other pool gives it away.
    let pools = file["pools"].as_array().unwrap();
    let id = |i: usize| pools[i]["id"].as_str().unwrap();
    let sale = |i: usize, token, amount| (target, probe_call(&file, id(i), token, amount));
    let usdc = 1_000_000;
    let steps = [
        (1..4).map(|i| sale(i, USDC, 100 * usdc)).collect(),
        vec![],
        vec![sale(1, USDC, 30_000 * usdc), sale(3, USDC, 40_000 * usdc)],
        vec![sale(1, WETH, 20 * E18)],
        vec![],
        vec![(target, probe_call(&file, "vault", DAI, 1_000_000 * E18))],
        vec![sale(2, USDC, 5_000 * usdc), sale(1, WETH, 5 * E18)],
    ];
    let mut all = 0;
    let mut again = 0;
    for calls in steps {
        let ahead = ahead_of(&chain, &engine, &head, &calls);
        // The block that comes next, as its builder has it: the pools it trades in are tried again.
        let view = chain.store.state_view(head.state_root).unwrap().unwrap();
        let nonce = view.account_state(sender()).unwrap().unwrap().nonce;
        let txs = calls.iter().zip(nonce..);
        let txs = txs.map(|((to, data), nonce)| chain.sign(nonce, to, data));
        let built = engine
            .after_block(&chain.build(&head, txs.collect()))
            .unwrap();
        let full = engine.with_all_pools(&built).unwrap();
        let known = engine.snapshot().unwrap().pools.len();
        let there = |ahead: &Ahead| ahead.snapshot.pools.len();
        assert!(there(&built) <= known);
        assert_eq!(full.is_some(), there(&built) < known);
        head = chain.block(&head, &calls).await;
        chain.commit(&head).await;
        let t = Instant::now();
        let update = engine.update().unwrap();
        let took = t.elapsed();
        same_pools(&engine, &ahead);
        let now = engine.snapshot().unwrap();
        assert_eq!(now.pools.len(), 4);
        if let Some(full) = full {
            assert_eq!(there(&full), known);
            for pool in &full.snapshot.pools {
                let same = |p: &&Pool| {
                    (p.address, p.kind, p.token0) == (pool.address, pool.kind, pool.token0)
                };
                let real = now.pools.iter().find(same).unwrap();
                for (side, amount) in [
                    (true, E18),
                    (false, E18),
                    (true, 1_000_000_000),
                    (false, 1_000_000_000),
                ] {
                    let quotes = [real, pool].map(|pool| pool.quote(amount, side));
                    if let [Some(real), Some(ours)] = quotes {
                        let off = ours as f64 / real as f64 - 1.0;
                        assert!(
                            off.abs() < 1e-4,
                            "{:?} {side} {amount}: {ours} {real}",
                            pool.kind
                        );
                        again += 1;
                    }
                }
            }
        }
        let (swaps, under, over) = check_probed(&chain, &file, &engine, &head);
        println!(
            "{} calls: {update:?} in {took:?}, at most {under:.1e} under and {over:.1e} over",
            calls.len()
        );
        assert!(under < 1e-4 && over < 1e-4);
        all += swaps;
    }
    println!("sampled quotes compared with real swaps: {all}, before the block landed: {again}");
    assert!(again > 20, "{again}");
    for (token_in, token_out, amount) in [
        (USDC, WETH, 200_000 * usdc),
        (ETH, USDC, 50 * E18),
        (USDC, USDT, 100_000 * usdc),
        (DAI, SDAI, 100_000 * E18),
        (SDAI, DAI, 77 * E18),
    ] {
        let order = Order {
            token_in: address(token_in),
            token_out: address(token_out),
            amount_in: amount,
            gas_price: 0.0,
            sender: None,
            recipient: None,
            slippage: 1,
            deadline: None,
            tip: 0,
        };
        let t = Instant::now();
        let swap = engine.swap(&order).unwrap();
        println!(
            "swap of {} legs in {:?}",
            swap.route.legs.len(),
            t.elapsed()
        );
        assert!(swap.amount_out + 9 >= swap.route.amount_out, "{swap:?}");
    }
}

/// Counts the database snapshots opened of one state.
struct Opened(Arc<std::sync::atomic::AtomicUsize>);

impl Opened {
    fn take(&self) -> usize {
        self.0.swap(0, std::sync::atomic::Ordering::SeqCst)
    }
}

/// The usual chain, and a count of the snapshots it opens of its first state.
async fn counted_chain(path: &Path) -> (Chain, BlockHeader, Opened) {
    let backend = Arc::new(EthrexDbHybridBackend::open(path, 64 * 1024 * 1024).unwrap());
    let mut store = Store::from_backend_for_test(backend.clone(), path).unwrap();
    store.add_initial_state(genesis()).await.unwrap();
    let head = store.get_block_header(0).unwrap().unwrap();
    let opened = Opened(Arc::default());
    let (count, wanted) = (Arc::clone(&opened.0), head.state_root);
    backend.set_snapshot_open_hook(Some(Arc::new(move |root| {
        if root == wanted {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    })));
    let chain = Chain {
        blockchain: Arc::new(Blockchain::default_with_store(store.clone())),
        store,
        crypto: Arc::new(NativeCrypto),
    };
    (chain, head, opened)
}

fn sell_weth(amount_in: u128) -> Order {
    Order {
        token_in: address(WETH),
        token_out: address(USDC),
        amount_in,
        gas_price: 0.0,
        sender: None,
        recipient: None,
        slippage: 0,
        deadline: None,
        tip: 0,
    }
}

/// On EthrexDB each snapshot costs as much as many reads, and what is read through one is lost
/// with it. So trying swaps, before or after waiting transactions, must not open its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trials_read_through_the_snapshot_of_the_head() {
    let dir = tempfile::tempdir().unwrap();
    let (chain, head, opened) = counted_chain(dir.path()).await;
    let pairs = [(address(WETH), address(USDC))];
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    engine.update().unwrap();
    opened.take();
    for amount in [E18, 700 * E18] {
        let swap = engine.swap(&sell_weth(amount)).unwrap();
        assert_eq!(swap.amount_out, swap.route.amount_out);
    }
    let first = chain.sign(0, V3_LOW, &swap(false, 50 * E18));
    let ahead = engine
        .after(vec![MempoolTransaction::new(first, sender())])
        .unwrap();
    engine.swap_after(&sell_weth(E18), &ahead).unwrap();
    assert_eq!(opened.take(), 0, "the update already opened the head's");
    // What a block being built reads must not stay in memory for others, so it has its own.
    let mut built = chain.build(&head, Vec::new());
    opened.take();
    let ahead = engine.after_block(&built).unwrap();
    assert_eq!(opened.take(), 2, "one for storage and one for contracts");
    engine.swap_after(&sell_weth(E18), &ahead).unwrap();
    assert_eq!(opened.take(), 1);
    // A block on another parent says nothing about these pools.
    built.payload.header.parent_hash = H256::repeat_byte(1);
    assert!(matches!(
        engine.after_block(&built),
        Err(AheadError::OtherParent(1))
    ));
    assert_eq!(engine.snapshot().unwrap().hash, head.hash());
}

/// The node's own block builder reads its parent's state through one snapshot, however much the
/// transactions read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_is_built_on_one_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let (chain, head, opened) = counted_chain(dir.path()).await;
    let mut counts = Vec::new();
    for many in [1, 4] {
        let txs = (0..many)
            .map(|nonce| chain.sign(nonce, V3_LOW, &swap(false, 5 * E18)))
            .collect();
        opened.take();
        let built = chain.build(&head, txs);
        assert_eq!(built.payload.body.transactions.len() as u64, many);
        assert!(built.receipts.iter().all(|receipt| receipt.succeeded));
        counts.push(opened.take());
        let block = built.payload;
        // What it built is what validation makes of it, state root included.
        let blockchain = Arc::clone(&chain.blockchain);
        tokio::task::spawn_blocking(move || blockchain.add_block_pipeline(block, None))
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(counts[0], counts[1], "more transactions, more snapshots");
}

/// Swaps tried while blocks land must work, and give what their own block's state gives. This
/// guards against mixing states; it does not depend on how many snapshots that takes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swaps_hold_while_blocks_land() {
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis()).await;
    let mut head = chain.store.get_block_header(0).unwrap().unwrap();
    let pairs = [(address(WETH), address(USDC))];
    let engine = Arc::new(QuoteEngine::new(chain.store.clone(), &pairs));
    engine.update().unwrap();
    let stop = tokio_util::sync::CancellationToken::new();
    let following = tokio::spawn(Arc::clone(&engine).run(stop.clone()));
    let trying: Vec<_> = (0..2u128)
        .map(|i| {
            let (engine, stop) = (Arc::clone(&engine), stop.clone());
            tokio::task::spawn_blocking(move || {
                let mut blocks = BTreeSet::new();
                while !stop.is_cancelled() {
                    let swap = engine.swap(&sell_weth((1 + 300 * i) * E18)).unwrap();
                    assert_eq!(swap.amount_out, swap.route.amount_out);
                    blocks.insert(swap.snapshot.hash);
                }
                blocks.len()
            })
        })
        .collect();
    for i in 0..60 {
        let calls = if i % 2 == 0 {
            [(V3_LOW, swap(true, 90_000_000_000))]
        } else {
            [(V3_LOW, swap(false, 40 * E18))]
        };
        head = chain.block(&head, &calls).await;
        chain.commit(&head).await;
    }
    stop.cancel();
    for blocks in trying {
        let blocks = blocks.await.unwrap();
        assert!(blocks > 10, "swaps were tried on {blocks} blocks only");
    }
    following.await.unwrap();
}

/// What a quote costs from outside the node and from inside it. For numbers that mean something:
/// `cargo test --release -p ethrex-quote-engine --features ethrexdb --test live -- --ignored
/// --nocapture latency`
#[ignore = "a benchmark"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn latency() {
    use axum::body::{Body, to_bytes};
    use std::hint::black_box;

    fn report(name: &str, runs: usize, mut run: impl FnMut()) {
        for _ in 0..runs / 10 {
            run();
        }
        let mut took: Vec<f64> = (0..runs)
            .map(|_| {
                let t = Instant::now();
                run();
                t.elapsed().as_secs_f64() * 1e6
            })
            .collect();
        took.sort_by(f64::total_cmp);
        let at = |share: usize| took[(runs * share / 100).min(runs - 1)];
        println!("LATENCY,{name},{:.2},{:.2},{:.2}", at(50), at(90), at(99));
    }

    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis()).await;
    let mut head = chain.store.get_block_header(0).unwrap().unwrap();
    let pairs = [(address(WETH), address(USDC))];
    let engine = Arc::new(QuoteEngine::new(chain.store.clone(), &pairs));
    engine.update().unwrap();
    for _ in 0..3 {
        head = chain.block(&head, &[(V3_LOW, swap(false, 5 * E18))]).await;
        chain.commit(&head).await;
        engine.update().unwrap();
    }
    let guard = ethrex_rpc::test_utils::context_without_p2p(chain.store.clone());
    guard.blockchain.set_synced();
    let mut context = (*guard).clone();
    context.quotes = Some(Arc::clone(&engine));

    // A request body in, a response body out: all a node does for a client but the socket.
    let runtime = tokio::runtime::Handle::current();
    let ask = |method: &str, params: Value| {
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
        })
        .to_string();
        let request = axum::http::Request::post("/")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let answer = runtime.block_on(async {
            let answer =
                ethrex_rpc::serve_read_only_http_request(&context, request, |_| true).await;
            to_bytes(answer.into_body(), usize::MAX).await.unwrap()
        });
        assert!(answer.windows(8).any(|w| w == b"\"result\""), "{answer:?}");
        answer
    };
    let amount = E18;
    let (weth, usdc) = (address(WETH), address(USDC));
    let quoter = format!(
        "c6a5026a{WETH:0>64}{USDC:0>64}{amount:064x}{:064x}{:064x}",
        500, 0
    );
    let call = GenericTransaction {
        to: TxKind::Call(address(V3_QUOTER)),
        gas: Some(30_000_000),
        input: hex::decode(&quoter).unwrap().into(),
        ..Default::default()
    };
    let evm = |db: StoreVmDatabase| {
        let mut vm = Evm::new_for_l1(db, Arc::clone(&chain.crypto));
        let done = vm.simulate_tx_from_generic(&call, &head, ExecutionGasCap::Lifted);
        assert!(matches!(done, Ok(ExecutionResult::Success { .. })));
    };
    let store = &chain.store;
    let snapshot = engine.snapshot().unwrap();
    let route = serde_json::json!([{
        "tokenIn": weth, "tokenOut": usdc, "amountIn": format!("{amount:#x}"),
    }]);
    let mut order = route.clone();
    order[0]["sender"] = serde_json::json!(sender());
    let txs = |many: u64| -> Vec<Transaction> {
        (3..3 + many)
            .map(|nonce| chain.sign_with_gas(nonce, V3_LOW, &swap(false, 5 * E18), 400_000))
            .collect()
    };
    let (ten, fifty) = (txs(10), txs(50));
    let waiting: Vec<_> = ten
        .iter()
        .map(|tx| MempoolTransaction::new(tx.clone(), sender()))
        .collect();

    println!("LATENCY,what,p50_us,p90_us,p99_us");
    tokio::task::block_in_place(|| {
        report("rpc eth_call of the V3 quoter (one pool)", 5_000, || {
            let call = serde_json::json!([
                {"to": address(V3_QUOTER), "data": format!("0x{quoter}")}, "latest"
            ]);
            black_box(ask("eth_call", call));
        });
        report("evm quoter; a snapshot per read", 2_000, || {
            evm(StoreVmDatabase::new(store.clone(), head.clone()).unwrap());
        });
        report("evm quoter; pinned head", 5_000, || {
            evm(StoreVmDatabase::new_with_state_view(store.clone(), head.clone()).unwrap());
        });
        report("native best pool of 5", 20_000, || {
            black_box(snapshot.best(weth, usdc, black_box(amount)));
        });
        report("native route over 5 pools", 20_000, || {
            black_box(snapshot.route(weth, usdc, black_box(amount), 0.0));
        });
        report("rpc quote_exactInput", 5_000, || {
            black_box(ask("quote_exactInput", route.clone()));
        });
        report("rpc quote_route", 5_000, || {
            black_box(ask("quote_route", route.clone()));
        });
        report("engine swap: route and trial", 2_000, || {
            black_box(engine.swap(&sell_weth(amount)).unwrap());
        });
        report("rpc quote_swap: route and trial", 2_000, || {
            black_box(ask("quote_swap", order.clone()));
        });
        report("engine after 10 waiting swaps", 500, || {
            black_box(engine.after(waiting.clone()).unwrap());
        });
        let candidate = chain.build(&head, ten.clone());
        report("engine after a built block of 10 swaps", 500, || {
            black_box(engine.after_block(&candidate).unwrap());
        });
        report("builder: block of 10 swaps", 500, || {
            black_box(chain.build(&head, ten.clone()));
        });
        report("builder: block of 50 swaps", 200, || {
            black_box(chain.build(&head, fifty.clone()));
        });
    });
    drop(context);
}

/// Waits for something that another task does.
async fn eventually<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "never: {what}");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Leaves a transaction for the node's builder.
fn wait_in(blockchain: &Blockchain, transaction: Transaction) {
    let hash = transaction.hash(&NativeCrypto);
    let transaction = MempoolTransaction::new(transaction, sender());
    blockchain
        .mempool
        .add_transaction(hash, sender(), transaction, None, None)
        .unwrap();
}

/// The node's own build loop feeds the quotes on the block being built, and nobody outside can
/// tell: every answer and every subscription goes by the last block of the chain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_node_sees_the_block_being_built() {
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis()).await;
    let genesis = chain.store.get_block_header(0).unwrap().unwrap();
    let pairs = [(address(WETH), address(USDC))];
    let engine = Arc::new(QuoteEngine::new(chain.store.clone(), &pairs));
    engine.update().unwrap();

    // As in `cmd/ethrex`: the node takes the feed before it serves anybody.
    let feed = chain.blockchain.follow_built_blocks().unwrap();
    let building = Arc::new(BuildingQuotes::new(Arc::clone(&engine)));
    let stop = tokio_util::sync::CancellationToken::new();
    let following = tokio::spawn(Arc::clone(&building).run(feed, stop.clone()));

    // What the RPC server has.
    let guard = ethrex_rpc::test_utils::context_without_p2p(chain.store.clone());
    let mut context = (*guard).clone();
    context.blockchain = Arc::clone(&chain.blockchain);
    context.blockchain.set_synced();
    context.quotes = Some(Arc::clone(&engine));
    let subscriptions = ethrex_rpc::SubscriptionManager::spawn(chain.store.clone());
    context.ws = Some(ethrex_rpc::WebSocketConfig {
        addr: ([127, 0, 0, 1], 0).into(),
        subscription_manager: subscriptions,
    });
    assert!(context.blockchain.follow_built_blocks().is_none());

    let request = |method: &str, params: Value| -> ethrex_rpc::utils::RpcRequest {
        serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
        }))
        .unwrap()
    };
    let trade = serde_json::json!({
        "tokenIn": address(WETH), "tokenOut": address(USDC), "amountIn": format!("{E18:#x}"),
    });
    let mut signed = trade.clone();
    signed["sender"] = serde_json::json!(sender());
    let methods = [
        ("quote_exactInput", serde_json::json!([trade])),
        ("quote_route", serde_json::json!([trade])),
        ("quote_swap", serde_json::json!([signed])),
        ("quote_pools", serde_json::json!([])),
    ];
    let answers = || async {
        let mut answers = Vec::new();
        for (method, params) in &methods {
            let request = request(method, params.clone());
            let answer = ethrex_rpc::map_http_requests(&request, context.clone()).await;
            answers.push(answer.unwrap_or_else(|e| panic!("{method}: {e:?}")));
        }
        answers
    };
    let (told, mut heard) = tokio::sync::mpsc::channel::<String>(64);
    let mut ids = Vec::new();
    for params in [
        serde_json::json!(["quoteRoute", trade]),
        serde_json::json!(["quotePools"]),
    ] {
        let request = request("eth_subscribe", params);
        ethrex_rpc::handle_eth_subscribe(&request, &context, &told, &mut ids)
            .await
            .unwrap();
    }
    // Which subscription a message is for, and the block it tells of.
    let mut hear = async || {
        let wait = Duration::from_secs(10);
        let message = tokio::time::timeout(wait, heard.recv()).await;
        let message = message.expect("no message").expect("no more messages");
        let message: Value = serde_json::from_str(&message).unwrap();
        let params = &message["params"];
        let id = params["subscription"].as_str().unwrap().to_owned();
        (id, params["result"].clone())
    };
    let [route_id, pools_id] = [ids[0].clone(), ids[1].clone()];
    // Both start with how things are.
    let (mut route, mut every_pool) = (false, false);
    while !(route && every_pool) {
        let (id, told) = hear().await;
        assert_eq!(told["blockHash"], serde_json::json!(genesis.hash()));
        if id == route_id {
            assert!(!told["legs"].as_array().unwrap().is_empty());
            route = true;
        } else {
            assert_eq!(id, pools_id);
            every_pool = told["complete"] == true;
        }
    }
    let before = answers().await;
    let confirmed = engine.snapshot().unwrap();
    let mut public = engine.changes();

    // The first block is ready at once, and a later transaction makes a better one.
    wait_in(
        &chain.blockchain,
        chain.sign(0, V3_LOW, &swap(false, 400 * E18)),
    );
    let blockchain = Arc::clone(&chain.blockchain);
    blockchain
        .initiate_payload_build(chain.template(&genesis, 1), 1)
        .await
        .unwrap();
    let with = |many| {
        let latest = building.latest();
        latest.filter(|latest| latest.ahead.transactions == many)
    };
    eventually("the first block", || with(1)).await;
    wait_in(
        &chain.blockchain,
        chain.sign(1, V3_MID, &swap(false, 400 * E18)),
    );
    let latest = eventually("a better block", || with(2)).await;

    // Nobody outside is any the wiser while the node has them.
    assert_eq!(answers().await, before);
    assert!(Arc::ptr_eq(&latest, &building.latest().unwrap()));
    let built = chain.blockchain.get_payload(1).await.unwrap();
    assert!(building.latest().is_none(), "nobody builds it any more");
    assert_eq!(latest.block, built.payload.header.hash());
    let again = engine.after_block(&built).unwrap();
    assert_eq!(
        pools(&latest.ahead.snapshot, true),
        pools(&again.snapshot, true)
    );
    assert_ne!(
        pools(&latest.ahead.snapshot, true),
        pools(&confirmed, true),
        "the block moves prices, or this test shows nothing"
    );
    // Too much to sell only in pools that the block leaves alone.
    let order = sell_weth(2_000 * E18);
    let inside = engine.swap_after(&order, &latest.ahead).unwrap();
    assert_eq!(inside.amount_out, inside.route.amount_out);
    assert!(inside.amount_out < engine.swap(&order).unwrap().amount_out);

    // Nor after swaps were tried in the block.
    assert!(Arc::ptr_eq(&confirmed, &engine.snapshot().unwrap()));
    assert_eq!(answers().await, before);
    for method in ["quote_building", "quote_afterBlock", "quote_latest"] {
        let request = request(method, serde_json::json!([trade]));
        let answer = ethrex_rpc::map_http_requests(&request, context.clone()).await;
        assert!(
            matches!(answer, Err(ethrex_rpc::RpcErr::MethodNotFound(_))),
            "{method}: {answer:?}"
        );
    }
    for wanted in ["building", "after_block"] {
        let mut asked = trade.clone();
        asked["after"] = serde_json::json!(wanted);
        let request = request("quote_route", serde_json::json!([asked]));
        let answer = ethrex_rpc::map_http_requests(&request, context.clone()).await;
        assert!(answer.is_err(), "{wanted}: {answer:?}");
        let request = request_subscription(wanted);
        let subscribed =
            ethrex_rpc::handle_eth_subscribe(&request, &context, &told, &mut ids).await;
        assert!(subscribed.is_err(), "{wanted}");
    }

    // Subscriptions wake up for this alone, and it says nothing.
    assert!(!public.has_changed().unwrap());
    public.mark_unchanged();
    // Once it is in the chain everybody hears. The next block is built before the engine knows,
    // and quoted when it does.
    let block = built.payload;
    let head = block.header.clone();
    let importing = Arc::clone(&chain.blockchain);
    tokio::task::spawn_blocking(move || importing.add_block_pipeline(block, None))
        .await
        .unwrap()
        .unwrap();
    chain.commit(&head).await;
    let blockchain = Arc::clone(&chain.blockchain);
    blockchain
        .initiate_payload_build(chain.template(&head, 2), 2)
        .await
        .unwrap();
    eventually("the old quotes are gone", || {
        building.latest().is_none().then_some(())
    })
    .await;
    engine.update().unwrap();
    let next = eventually("quotes on the next block", || building.latest()).await;
    assert_eq!(next.ahead.snapshot.hash, head.hash());
    // A build on a block that is not the head any more does not get in its way. Once it can be
    // fetched, it would have.
    let blockchain = Arc::clone(&chain.blockchain);
    blockchain
        .initiate_payload_build(chain.template(&genesis, 3), 3)
        .await
        .unwrap();
    chain.blockchain.get_payload(3).await.unwrap();
    assert!(Arc::ptr_eq(&next, &building.latest().unwrap()));
    assert_ne!(answers().await, before);
    // Messages come in order. So if one had told of the block before it was in the chain, it
    // would come before these.
    let (mut route, mut every_pool) = (false, false);
    while !(route && every_pool) {
        let (id, told) = hear().await;
        assert_eq!(told["blockHash"], serde_json::json!(head.hash()), "{told}");
        route |= id == route_id;
        every_pool |= id == pools_id && told["complete"] == true;
    }

    // Nothing is left when the node stops following.

    stop.cancel();
    following.await.unwrap();
    assert!(building.latest().is_none());
}

/// Quotes on the block being built come first without the pools that have to be tried again, and
/// then with them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pools_to_try_again_follow_the_first_quotes() {
    let file = probe_file();
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), probe_genesis(&file)).await;
    let head = chain.store.get_block_header(0).unwrap().unwrap();
    let engine = Arc::new(QuoteEngine::new(
        chain.store.clone(),
        &[(address(USDC), address(WETH))],
    ));
    engine.update().unwrap();
    let target: &'static str = hex::encode(router()).leak();
    let pool = file["pools"][1]["id"].as_str().unwrap();
    let call = probe_call(&file, pool, USDC, 100_000_000);
    // A swap gives the pool away.
    let head = chain.block(&head, &[(target, call.clone())]).await;
    chain.commit(&head).await;
    engine.update().unwrap();
    assert_eq!(engine.snapshot().unwrap().pools.len(), 1);

    let feed = chain.blockchain.follow_built_blocks().unwrap();
    let building = Arc::new(BuildingQuotes::new(Arc::clone(&engine)));
    let stop = tokio_util::sync::CancellationToken::new();
    let following = tokio::spawn(Arc::clone(&building).run(feed, stop.clone()));
    wait_in(&chain.blockchain, chain.sign(1, target, &call));
    Arc::clone(&chain.blockchain)
        .initiate_payload_build(chain.template(&head, 1), 1)
        .await
        .unwrap();
    let latest = eventually("all pools", || {
        let latest = building.latest().filter(|b| b.ahead.transactions == 1)?;
        let pools = latest.ahead.snapshot.pools.len();
        assert_eq!(pools, usize::from(latest.complete()));
        latest.complete().then_some(latest)
    })
    .await;
    // The swap in the block moved the price.
    let quote = |snapshot: &Snapshot| {
        let pool = &snapshot.pools[0];
        pool.quote(E18, pool.token1 == address(USDC))
    };
    let [before, after] = [&engine.snapshot().unwrap(), &latest.ahead.snapshot].map(|s| quote(s));
    assert!(before.is_some() && after.is_some(), "{before:?} {after:?}");
    assert_ne!(before, after);

    // A confirmed block that moved it leaves it out for a moment as well. A block built on that one
    // does not touch it, and still has no more than its parent.
    let mut next = head;
    for id in 2..6 {
        let call = probe_call(&file, pool, USDC, 100_000_000);
        next = chain.block(&next, &[(target, call)]).await;
        chain.commit(&next).await;
        Arc::clone(&chain.blockchain)
            .initiate_payload_build(chain.template(&next, id), id)
            .await
            .unwrap();
        let updated = {
            let engine = Arc::clone(&engine);
            tokio::task::spawn_blocking(move || engine.update().unwrap())
        };
        eventually("all pools again", || {
            let latest = building.latest()?;
            // Asked first: it can become true at any time.
            let complete = latest.complete();
            let pools = latest.ahead.snapshot.pools.len();
            let ours = latest.ahead.snapshot.hash == next.hash();
            assert!(!complete || pools == 1);
            (ours && complete).then_some(())
        })
        .await;
        updated.await.unwrap();
    }
    stop.cancel();
    following.await.unwrap();
    assert!(building.latest().is_none());
}

/// Withdrawals are paid after the last transaction, so a swap cannot spend them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_swap_in_the_block_being_built_comes_before_withdrawals() {
    let dir = tempfile::tempdir().unwrap();
    let (owner, spender) = (Address::repeat_byte(0x77), Address::repeat_byte(0x78));
    let mut genesis = genesis();
    let mut funded = genesis.alloc[&sender()].clone();
    funded.balance = U256::from(32 * E18);
    genesis.alloc.insert(spender, funded);
    let chain = Chain::new(dir.path(), genesis).await;
    let head = chain.store.get_block_header(0).unwrap().unwrap();
    let pairs = [(address(WETH), address(USDC))];
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    engine.update().unwrap();
    let withdrawal = |address| Withdrawal {
        index: 0,
        validator_index: 0,
        address,
        amount: 16_000_000_000,
    };
    let mut template = chain.template(&head, 0);
    template.body.withdrawals = Some([owner, owner, spender, spender].map(withdrawal).to_vec());
    let mut built = chain
        .blockchain
        .build_payload_with_transactions(template, vec![])
        .unwrap();
    let paid = built.account_updates.iter().find(|a| a.address == owner);
    let paid = paid.and_then(|a| a.info.as_ref()).unwrap().balance;
    assert_eq!(paid, U256::from(32 * E18));
    // As if it had spent all it had before, and got the same back. Of such an account only the
    // storage can have changed.
    let spent = built.account_updates.iter_mut();
    for account in spent.filter(|a| a.address == spender) {
        account.info = None;
        account.added_storage.insert(H256::zero(), U256::one());
    }
    let ahead = engine.after_block(&built).unwrap();
    for seller in [owner, spender] {
        let order = Order {
            token_in: address(ETH),
            sender: Some(seller),
            ..sell_weth(E18)
        };
        let swap = engine.swap_after(&order, &ahead).unwrap();
        assert!(swap.lacks.unwrap().balance, "{seller:#x}");
    }
}

/// Contracts tried in a block being built see that block, not a guess at the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swaps_in_the_block_being_built_run_under_its_header() {
    // Takes ETH only where the parent has a hash and the fee recipient is that of the block.
    let picky = "2424242424242424242424242424242424242424";
    let code = format!(
        "60014303401560245741{}{}18602457005b5f5ffd",
        "73",
        "cb".repeat(20)
    );
    let mut genesis = genesis();
    let account = GenesisAccount {
        code: hex::decode(code).unwrap().into(),
        storage: BTreeMap::new(),
        balance: U256::zero(),
        nonce: 1,
    };
    genesis.alloc.insert(address(picky), account);
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis).await;
    let head = chain.store.get_block_header(0).unwrap().unwrap();
    let pairs = [(address(WETH), address(USDC))];
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    engine.update().unwrap();
    let order = Order {
        token_in: address(USDC),
        token_out: address(ETH),
        amount_in: 1_000_000_000,
        recipient: Some(address(picky)),
        ..sell_weth(0)
    };
    let mut built = chain.build(&head, Vec::new());
    let ahead = engine.after_block(&built).unwrap();
    engine.swap_after(&order, &ahead).unwrap();
    // The contract does look.
    built.payload.header.coinbase = Address::zero();
    let ahead = engine.after_block(&built).unwrap();
    assert!(engine.swap_after(&order, &ahead).is_err());
}

/// The next block has a parent, and contracts can ask for its hash.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn swaps_in_the_next_block_see_the_hash_of_the_head() {
    // Takes ETH only where the parent has a hash.
    let picky = "2424242424242424242424242424242424242424";
    let mut genesis = genesis();
    let account = GenesisAccount {
        code: hex::decode("600143034015600a57005b5f5ffd").unwrap().into(),
        storage: BTreeMap::new(),
        balance: U256::zero(),
        nonce: 1,
    };
    genesis.alloc.insert(address(picky), account);
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis).await;
    let pairs = [(address(WETH), address(USDC))];
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    engine.update().unwrap();
    let order = Order {
        token_in: address(USDC),
        token_out: address(ETH),
        amount_in: 1_000_000_000,
        recipient: Some(address(picky)),
        ..sell_weth(0)
    };
    engine.swap(&order).unwrap();
}

/// Pools with settings that only their first log tells: one that trades before the engine gets to
/// that log, and one that a reorg takes away and a later block brings back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn odd_v4_pools_are_found_late_and_found_again() {
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis()).await;
    let start = chain.store.get_block_header(0).unwrap().unwrap();
    let pairs = [(address(WETH), address(USDC))];
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    engine.update().unwrap();
    let odd = (1_234, 17);
    let there = || {
        let pools = &engine.snapshot().unwrap().pools;
        let ours = |p: &&ethrex_quote_engine::Pool| matches!(p.kind, Kind::V4 { fee, spacing, .. } if (fee, spacing) == odd);
        pools.iter().filter(ours).count()
    };
    let pools = &engine.snapshot().unwrap().pools;
    let price = pools
        .iter()
        .find_map(|pool| match (&pool.kind, &pool.state) {
            (Kind::V4 { .. }, State::V3(state)) => Some(state.sqrt_price()),
            _ => None,
        });
    let price = price.unwrap();
    let tick = tick_near(price) / odd.1 * odd.1;
    let make = || {
        let key = v4_key(odd.0, odd.1);
        vec![(V4_MANAGER, format!("6276cbbe{key}{price:064x}"))]
    };
    let fill = || {
        let range = (tick - 20 * odd.1, tick + 20 * odd.1);
        vec![(V4_EXECUTOR, v4_mint(odd, price, range, E18))]
    };
    // Both blocks at once: the newer one only has the id.
    let one = chain.block(&start, &make()).await;
    chain.commit(&one).await;
    let two = chain.block(&one, &fill()).await;
    chain.commit(&two).await;
    engine.update().unwrap();
    assert_eq!(there(), 1);
    // Another branch without it, and then with it again.
    let mut other = chain.block(&start, &[]).await;
    chain.commit(&other).await;
    engine.update().unwrap();
    assert_eq!(there(), 0);
    for calls in [make(), fill()] {
        other = chain.block(&other, &calls).await;
        chain.commit(&other).await;
        engine.update().unwrap();
    }
    assert_eq!(there(), 1);
}

/// What has no pool is not looked up again at once, however often somebody asks, but after a while.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tokens_without_pools_are_not_looked_up_each_time() {
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis()).await;
    let engine = QuoteEngine::for_any_token(chain.store.clone(), &[]);
    engine.update().unwrap();
    let [none, other] = [0x91, 0x92].map(Address::repeat_byte);
    assert!(!engine.follows(none, address(WETH)));
    engine.follow_tokens(none, address(WETH)).unwrap();
    let pools = engine.snapshot().unwrap().pools.len();
    assert!(engine.follows(none, address(WETH)));
    // That says nothing of another token.
    assert!(!engine.follows(none, other));
    engine.follow_tokens(none, other).unwrap();
    assert!(engine.follows(none, other) && engine.follows(other, address(WETH)));
    let mut head = chain.store.get_block_header(0).unwrap().unwrap();
    for block in 1..=10 {
        head = chain.block(&head, &[]).await;
        chain.commit(&head).await;
        engine.update().unwrap();
        assert_eq!(engine.follows(none, address(WETH)), block < 10, "{block}");
    }
    assert_eq!(engine.snapshot().unwrap().pools.len(), pools);
}

/// A token whose answer never changes has no slot that decides it, even if the answer is one of
/// the values that slots are tried with.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_constant_answer_is_not_taken_for_a_balance() {
    let mut genesis = genesis();
    let token = genesis.alloc.get_mut(&address(USDC)).unwrap();
    // Reads slot 0, and answers 0x5e11e2f00d5e.
    token.code = hex::decode("5f5450655e11e2f00d5e5f5260205ff3")
        .unwrap()
        .into();
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis).await;
    let pairs = [(address(WETH), address(USDC))];
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    engine.update().unwrap();
    let order = Order {
        token_in: address(USDC),
        token_out: address(WETH),
        ..sell_weth(1_000_000_000)
    };
    let odd = engine.swap(&order);
    assert!(
        matches!(odd, Err(ethrex_quote_engine::SwapError::OddToken(token)) if token == address(USDC))
    );
}

/// Anybody can write a token that reads thousands of slots and answers as if one of them decided.
/// It must not take up the node, nor the turn of others, for longer than a moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_token_that_reads_a_lot_is_given_up_soon() {
    let mut genesis = genesis();
    let token = genesis.alloc.get_mut(&address(USDC)).unwrap();
    // Reads slots 7,000 to 0, and answers 0x5e11e2f00d5e.
    token.code = hex::decode("611b585b8054506001900380600357655e11e2f00d5e5f5260205ff3")
        .unwrap()
        .into();
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis).await;
    let pairs = [(address(WETH), address(USDC))];
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    engine.update().unwrap();
    let order = Order {
        token_in: address(USDC),
        token_out: address(WETH),
        ..sell_weth(1_000_000_000)
    };
    let started = std::time::Instant::now();
    let odd = engine.swap(&order);
    assert!(matches!(
        odd,
        Err(ethrex_quote_engine::SwapError::OddToken(_))
    ));
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");
}

/// The vault's rate moves with time, so it is tried again in each block, but not within one:
/// anybody can name tokens that do not exist, and that must not change what there is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn looking_up_nothing_leaves_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), probe_genesis(&probe_file())).await;
    let engine = QuoteEngine::for_any_token(chain.store.clone(), &[(address(DAI), address(SDAI))]);
    engine.update().unwrap();
    let before = engine.snapshot().unwrap();
    assert!(before.pools.iter().any(|pool| pool.kind == Kind::Vault));
    engine
        .follow_tokens(Address::repeat_byte(0x91), address(WETH))
        .unwrap();
    assert!(Arc::ptr_eq(&before, &engine.snapshot().unwrap()));
}

/// Transactions that run for somebody's question do not keep others from the engine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn others_need_not_wait_for_transactions_that_run_ahead() {
    const BUSY: &str = "00000000000000000000000000000000000b0577";
    let mut genesis = genesis();
    // Loops until the gas is gone.
    let busy = GenesisAccount {
        code: hex::decode("5b5f56").unwrap().into(),
        storage: BTreeMap::new(),
        balance: U256::zero(),
        nonce: 1,
    };
    genesis.alloc.insert(address(BUSY), busy);
    genesis.gas_limit = 200_000_000;
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis).await;
    let engine = Arc::new(QuoteEngine::for_any_token(chain.store.clone(), &[]));
    engine.update().unwrap();
    let waiting: Vec<_> = (0..12)
        .map(|nonce| chain.sign_with_gas(nonce, BUSY, "", 16_000_000))
        .map(|transaction| MempoolTransaction::new(transaction, sender()))
        .collect();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let runs = std::thread::spawn({
        let (engine, done) = (Arc::clone(&engine), Arc::clone(&done));
        move || {
            let ahead = engine.after(waiting).map(|ahead| ahead.transactions);
            done.store(true, Ordering::Release);
            ahead
        }
    });
    std::thread::sleep(std::time::Duration::from_millis(20));
    engine
        .follow_tokens(Address::repeat_byte(0x91), address(WETH))
        .unwrap();
    assert!(!done.load(Ordering::Acquire), "waited for the transaction");
    // All of them, or as many as the time was enough for.
    let ran = runs.join().unwrap();
    assert!(matches!(
        ran,
        Ok(12) | Err(ethrex_quote_engine::AheadError::TooLong)
    ));
}

/// Keeps what is logged on one thread.
#[derive(Clone, Default)]
struct Written(Arc<std::sync::Mutex<Vec<String>>>);

impl tracing::Subscriber for Written {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        self.0.lock().unwrap().push(format!("{span:?}"));
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        self.0.lock().unwrap().push(format!("{event:?}"));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// A pool that cannot be followed is worth a warning, but not when that comes from a block that
/// nobody has proposed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_being_built_leaves_no_trace_in_the_logs() {
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis()).await;
    let head = chain.store.get_block_header(0).unwrap().unwrap();
    let pairs = [(address(WETH), address(USDC))];
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    engine.update().unwrap();
    let calls = [(V3_LOW, mint(203_000, 203_800, 3 * E18))];
    let txs = calls.iter().map(|(to, data)| chain.sign(0, to, data));
    let mut built = chain.build(&head, txs.collect());
    // The bitmap marks ticks that hold nothing.
    let account = built.account_updates.iter_mut();
    let pool = account.filter(|update| update.address == address(V3_LOW));
    for update in pool {
        for word in 70..90 {
            update
                .added_storage
                .insert(H256(slot_of(signed(word), 6).to_big_endian()), U256::MAX);
        }
    }
    let written = Written::default();
    let ahead = tracing::subscriber::with_default(written.clone(), || {
        tracing::warn!("heard");
        engine.after_block(&built).unwrap()
    });
    let lost = engine.snapshot().unwrap().pools.len() - ahead.snapshot.pools.len();
    assert_eq!(lost, 1, "the pool is left out, or this test shows nothing");
    let written = written.0.lock().unwrap();
    assert_eq!(written.len(), 1, "{written:?}");
}

fn request_subscription(name: &str) -> ethrex_rpc::utils::RpcRequest {
    serde_json::from_value(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "eth_subscribe", "params": [name],
    }))
    .unwrap()
}

/// No server names what gives quotes on the block being built. This is what stops somebody who
/// adds a method later, as the test above only knows today's.
#[test]
fn no_server_uses_the_block_being_built() {
    fn sources(at: &Path, found: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, found);
            } else if path.extension().is_some_and(|kind| kind == "rs") {
                found.push(path);
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let mut files = Vec::new();
    for servers in [
        "crates/networking",
        "crates/l2",
        "cmd",
        "tooling/rpc-replica",
    ] {
        sources(&root.join(servers), &mut files);
    }
    assert!(files.len() > 100, "{} files", files.len());
    let mut uses = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for name in [
            "BuildingQuotes",
            "follow_built_blocks",
            ".after_block(",
            ".with_all_pools(",
        ] {
            if text.contains(name) {
                uses.push((file.strip_prefix(&root).unwrap().to_owned(), name));
            }
        }
    }
    uses.sort_unstable();
    // The node itself, which starts them, and a benchmark, which serves nobody.
    let bench = Path::new("cmd/ethrex/examples/quote_costs/main.rs");
    let node = Path::new("cmd/ethrex/initializers.rs");
    let expected = [
        (bench, ".after_block("),
        (bench, ".with_all_pools("),
        (bench, "BuildingQuotes"),
        (bench, "follow_built_blocks"),
        (node, "BuildingQuotes"),
        (node, "follow_built_blocks"),
    ];
    assert_eq!(uses, expected.map(|(file, name)| (file.to_owned(), name)));
}

/// What quoting costs the builder: the same blocks from two builders on one store, of which one
/// is followed. Run it as `latency`. `FOLLOW` says which of the two, `0` or `1`, or `none` to see
/// how much they differ by themselves.
#[ignore = "a benchmark"]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn building_costs() {
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis()).await;
    let head = chain.store.get_block_header(0).unwrap().unwrap();
    let pairs = [(address(WETH), address(USDC))];
    let engine = Arc::new(QuoteEngine::new(chain.store.clone(), &pairs));
    engine.update().unwrap();
    let builders = [false, true].map(|_| {
        let builder = Arc::new(Blockchain::default_with_store(chain.store.clone()));
        for nonce in 0..50 {
            let swap = swap(false, 5 * E18);
            wait_in(&builder, chain.sign_with_gas(nonce, V3_LOW, &swap, 400_000));
        }
        builder
    });
    let building = Arc::new(BuildingQuotes::new(Arc::clone(&engine)));
    let stop = tokio_util::sync::CancellationToken::new();
    let which = std::env::var("FOLLOW").unwrap_or_else(|_| "1".to_owned());
    let which = which.parse::<usize>().ok();
    let following = which.map(|which| {
        let feed = builders[which].follow_built_blocks().unwrap();
        tokio::spawn(Arc::clone(&building).run(feed, stop.clone()))
    });

    let mut random = 0;
    let mut quoted: Vec<Duration> = Vec::new();
    println!("BUILDING,pause,builder,step,p50_us,p90_us,p99_us");
    for pause in [true, false] {
        // The time to start a build and to fetch the block, for each builder.
        let mut took: [[Vec<Duration>; 2]; 2] = Default::default();
        for round in 0..60 {
            for followed in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                // Without a pause a run of blocks keeps the follower busy while the next is built.
                let mut waiting = Vec::new();
                for i in 0..10 {
                    random += 1;
                    let template = chain.template(&head, random);
                    let builder = Arc::clone(&builders[followed]);
                    let t = Instant::now();
                    builder
                        .initiate_payload_build(template, random)
                        .await
                        .unwrap();
                    let started = t.elapsed();
                    if i > 0 {
                        took[followed][0].push(started);
                    }
                    waiting.push(random);
                    if pause {
                        let ready = Instant::now();
                        while which == Some(followed) && building.latest().is_none() {
                            assert!(ready.elapsed() < Duration::from_secs(5));
                            tokio::task::yield_now().await;
                        }
                        if which == Some(followed) {
                            quoted.push(ready.elapsed());
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
                for id in waiting {
                    let t = Instant::now();
                    let built = builders[followed].get_payload(id).await.unwrap();
                    took[followed][1].push(t.elapsed());
                    assert_eq!(built.payload.body.transactions.len(), 50);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        for (i, took) in took.iter_mut().enumerate() {
            let how = if which == Some(i) {
                "followed"
            } else {
                "alone"
            };
            let builder = format!("{i} {how}");
            for (step, took) in ["start", "fetch"].iter().zip(took) {
                print_shares(&format!("BUILDING,{pause},{builder},{step}"), took);
            }
        }
    }
    stop.cancel();
    if let Some(following) = following {
        print_shares("BUILDING,true,followed,quotes ready after", &mut quoted);
        following.await.unwrap();
    }
}

fn print_shares(name: &str, took: &mut [Duration]) {
    took.sort_unstable();
    let at =
        |share: usize| took[(took.len() * share / 100).min(took.len() - 1)].as_secs_f64() * 1e6;
    println!("{name},{:.2},{:.2},{:.2}", at(50), at(90), at(99));
}

/// Ekubo's core contracts, which hold the pools of V3 and of V2.
const EKUBO: &str = "00000000000014aa86c5d3c41765bb24e11bd701";
const EKUBO_V2: &str = "e0e0e08a6a4b9dc7bd67bcb7aade5cf48157d444";

/// The usual chain with only one pool of ETH and USDC, in a real core contract of Ekubo, and the
/// router. `settings` are fee and type. Positions are two ticks and their liquidity.
fn ekubo_genesis(at: &str, settings: &str, tick: i32, positions: &[(i32, i32, u128)]) -> Genesis {
    let mut genesis = genesis();
    for list in [
        "5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f",
        "1f98431c8ad98523631ae4a59f267346ea31f984",
        V4_MANAGER,
        V4_POSITIONS,
    ] {
        genesis
            .alloc
            .get_mut(&address(list))
            .unwrap()
            .storage
            .clear();
    }
    let config = format!("{:040}{settings}", 0);
    let key = format!("{ETH:0>64}{USDC:0>64}{config}");
    let id = U256::from_big_endian(&keccak(hex::decode(key).unwrap()).0);
    let price = ethrex_quote::ekubo::sqrt_price_at_tick(tick).unwrap();
    let float = (0..4u128)
        .map(|s| (s, price >> (2 + 32 * s as usize)))
        .find(|(_, rest): &(u128, ruint::aliases::U256)| rest.bit_len() <= 94)
        .map(|(s, rest)| s << 94 | rest.to::<u128>())
        .unwrap();
    let mut storage = BTreeMap::new();
    let spacing = i32::from_str_radix(&settings[17..], 16).unwrap();
    let old = at == EKUBO_V2;
    let past = |slot: U256, n: i32| {
        let size = U256::from(n.unsigned_abs());
        if n < 0 {
            slot.overflowing_sub(size).0
        } else {
            slot.overflowing_add(size).0
        }
    };
    let offset = |text| {
        id.overflowing_add(U256::from_str_radix(text, 16).unwrap())
            .0
    };
    let ticks = offset("435a5eb89a296820174331cf5a3902d9fca683928d56726d8e7acd6efb28c568");
    let bitmap = offset("3def450d0010a2fef515ce5eba4b363b5a0f42fdd4c53e1c737975db05a2e3a5");
    let id_hash = H256(id.to_big_endian());
    // V2 keeps both in mappings by pool and number.
    let place = |start: U256, slot: u64, n: i32| {
        if !old {
            return past(start, n);
        }
        let by_pool = slot_of(id_hash, slot).to_big_endian();
        U256::from_big_endian(&keccak([signed(n).0, by_pool].concat()).0)
    };
    let mut active = 0;
    let mut nets: BTreeMap<i32, (i128, u128)> = BTreeMap::new();
    for (lower, upper, liquidity) in positions {
        if (*lower..*upper).contains(&tick) {
            active += liquidity;
        }
        if spacing == 0 {
            continue;
        }
        for (tick, net) in [
            (*lower, *liquidity as i128),
            (*upper, -(*liquidity as i128)),
        ] {
            assert_eq!(tick % spacing, 0);
            let at = nets.entry(tick).or_default();
            (at.0, at.1) = (at.0 + net, at.1 + liquidity);
            let bit = tick / spacing + 89_421_695;
            *storage
                .entry(place(bitmap, 7, bit / 256))
                .or_insert(U256::zero()) |= U256::one() << (bit % 256);
        }
    }
    for (tick, (net, gross)) in nets {
        storage.insert(
            place(ticks, 5, tick),
            U256::from(gross) << 128 | U256::from(net as u128),
        );
    }
    let [float, number, active] = [
        U256::from(float),
        U256::from(tick as u32),
        U256::from(active),
    ];
    if old {
        storage.insert(slot_of(id_hash, 2), active << 128 | number << 96 | float);
    } else {
        storage.insert(id, float << 160 | number << 128 | active);
    }
    let core: Value =
        serde_json::from_slice(&std::fs::read(format!("{DATA}ekubo-core.json")).unwrap()).unwrap();
    let deploy = |code: &str, storage, ether: u128| GenesisAccount {
        code: hex::decode(code).unwrap().into(),
        storage,
        balance: U256::from(ether),
        nonce: 1,
    };
    let code = unhex(&core[if old { "v2" } else { "v3" }]);
    let core = deploy(code, storage, 1_000_000 * E18);
    genesis.alloc.insert(address(at), core);
    let deployed = include_str!("../contracts/Router.hex").trim();
    genesis
        .alloc
        .insert(router(), deploy(deployed, BTreeMap::new(), 0));
    // What sellers bring as WETH has to be there as ETH.
    genesis.alloc.get_mut(&address(WETH)).unwrap().balance = U256::one() << 100;
    let slots = &mut genesis.alloc.get_mut(&address(USDC)).unwrap().storage;
    slots.insert(slot_of(address(at).into(), 9), U256::one() << 100);
    for (token, allowances) in [(WETH, 4), (USDC, 10)] {
        let by_spender = H256(slot_of(address(EXECUTOR).into(), allowances).to_big_endian());
        let slot = keccak([H256::from(router()).0, by_spender.0].concat());
        let token = genesis.alloc.get_mut(&address(token)).unwrap();
        token
            .storage
            .insert(U256::from_big_endian(&slot.0), U256::one() << 100);
    }
    genesis
}

/// The one pool of such a chain.
fn ekubo_pool(snapshot: &Snapshot) -> (Pool, ethrex_quote::EkuboPool) {
    let [pool] = &snapshot.pools[..] else {
        panic!("{} pools", snapshot.pools.len());
    };
    let State::Ekubo(state) = &pool.state else {
        panic!("{pool:?}");
    };
    (pool.clone(), state.clone())
}

/// Swaps of all sizes through the router and the real contract, those that end just before, on and
/// just after each stop too. Returns how many.
fn check_ekubo(engine: &QuoteEngine) -> usize {
    check_client(engine);
    let snapshot = engine.snapshot().unwrap();
    let (pool, state) = ekubo_pool(&snapshot);
    let mut swaps = 0;
    for zero_for_one in [true, false] {
        let most = state.max_in(zero_for_one);
        let mut amounts: Vec<u128> = (1..80).map(|i| 3u128.pow(i) + u128::from(i)).collect();
        for stop in state.stop_costs(zero_for_one).into_iter().take(14) {
            amounts.extend((stop.saturating_sub(2)..stop + 4).chain([stop + stop / 77_777]));
            amounts.extend((3..45).step_by(3).map(|i| stop + (1 << i)));
        }
        let fits = |amount: &u128| *amount <= most && *amount < 1 << 90;
        for amount in amounts.into_iter().filter(fits) {
            let Some(out) = pool.quote(amount, zero_for_one).filter(|out| *out > 0) else {
                continue;
            };
            let (sold, bought) = if zero_for_one {
                (WETH, USDC)
            } else {
                (USDC, WETH)
            };
            let order = Order {
                token_in: address(sold),
                token_out: address(bought),
                amount_in: amount,
                gas_price: 0.0,
                sender: None,
                recipient: None,
                slippage: 0,
                deadline: None,
                tip: 0,
            };
            let swap = engine.swap(&order);
            let swap = swap.unwrap_or_else(|e| panic!("{zero_for_one} {amount} {out}: {e}"));
            assert_eq!(swap.route.legs.len(), 1);
            assert_eq!(
                (swap.amount_out, swap.route.amount_out),
                (out, out),
                "{zero_for_one} {amount}"
            );
            swaps += 1;
        }
    }
    swaps
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ekubo_quotes_follow_the_chain() {
    let at = -20_256_288;
    let dense = [
        (-20_300_000, -20_200_000, 4 * E18 / 10),
        (-20_260_000, -20_250_000, 9 * E18 / 10),
        (-20_257_000, -20_256_000, 3 * E18),
        (-20_290_000, -20_258_000, E18 / 5),
        // Nothing between this one and the first.
        (-20_900_000, -20_350_000, E18 / 2),
    ];
    let wide = [
        (-20_400_000, -20_100_000, 6 * E18 / 10),
        (-20_256_300, -20_256_250, 5 * E18),
    ];
    let all = [(i32::MIN, i32::MAX, 2 * E18)];
    // Prices just over one keep few digits, so much can be left at a stop and be gone.
    let deep = [
        (28_400, 28_800, 1 << 86),
        (20_000, 28_400, E18),
        (28_800, 40_000, E18),
    ];
    let steps = [
        (28_400, 28_800, 1 << 86),
        (28_800, 29_200, 1_000),
        (29_200, 40_000, 1 << 80),
        (20_000, 28_400, 1 << 70),
    ];
    let like = "000346dc5d638866800000c8";
    for (core, settings, at, positions) in [
        (EKUBO, "0020c49ba5e353f8800003e8", at, &dense[..]),
        (EKUBO, "000053e2d6238da480000032", at, &wide),
        (EKUBO, "00c49ba5e353f7ce00000000", at, &all),
        (EKUBO, like, 28_600, &deep),
        (EKUBO, like, 28_600, &steps),
        // Right on a stop.
        (EKUBO, like, 28_400, &deep),
        (EKUBO, like, 28_800, &steps),
        (EKUBO_V2, "000053e2d6238da300000032", at, &wide),
        (EKUBO_V2, "000053e2d6238da300000032", at, &dense),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let chain = Chain::new(dir.path(), ekubo_genesis(core, settings, at, positions)).await;
        let mut head = chain.store.get_block_header(0).unwrap().unwrap();
        let engine = QuoteEngine::new(chain.store.clone(), &[(address(USDC), address(WETH))]);
        engine.update().unwrap();
        let mut swaps = check_ekubo(&engine);
        let target: &'static str = hex::encode(router()).leak();
        for (sold, bought, amount) in [
            (WETH, USDC, 3 * E18),
            (USDC, WETH, 700_000_000_000),
            (WETH, USDC, 900 * E18),
            (USDC, WETH, 77_000),
        ] {
            let (_, before) = ekubo_pool(&engine.snapshot().unwrap());
            let amount = before.max_in(sold == WETH).min(amount);
            // Too little to move the price, and then the contract pays nothing.
            if before.quote(amount, sold == WETH) == Some(0) {
                continue;
            }
            let order = Order {
                token_in: address(sold),
                token_out: address(bought),
                amount_in: amount,
                gas_price: 0.0,
                sender: Some(address(EXECUTOR)),
                recipient: None,
                slippage: 0,
                deadline: None,
                tip: 0,
            };
            let swap = engine.swap(&order);
            let swap = swap.unwrap_or_else(|e| panic!("{settings} {at} {order:?}: {e}"));
            let expected = before.swap(amount, sold == WETH).unwrap().1;
            let calls = [(target, hex::encode(&swap.data))];
            let ahead = ahead_of(&chain, &engine, &head, &calls);
            head = chain.block(&head, &calls).await;
            chain.commit(&head).await;
            let update = engine.update().unwrap();
            assert_eq!((update.moved, update.loaded), (1, 0));
            let real = pools(&engine.snapshot().unwrap(), true);
            assert_eq!(real, pools(&ahead.snapshot, true));
            let (_, now) = ekubo_pool(&engine.snapshot().unwrap());
            assert_eq!(now.sqrt_price(), expected.sqrt_price());
            assert_eq!(
                (now.tick(), now.liquidity()),
                (expected.tick(), expected.liquidity())
            );
            swaps += check_ekubo(&engine);
        }
        println!("{settings}: {swaps} swaps");
        assert!(swaps > 400, "{swaps}");
    }
}

/// The same for V4, whose usual pools of a pair stay however many others there are.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_v4_pools_do_not_push_out_real_ones() {
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis()).await;
    let mut head = chain.store.get_block_header(0).unwrap().unwrap();
    let pairs = [(address(WETH), address(USDC))];
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    engine.update().unwrap();
    let v4 = |engine: &QuoteEngine| -> Vec<_> {
        let snapshot = engine.snapshot().unwrap();
        let pools = snapshot.pools.iter();
        let all = pools.filter_map(|pool| match (&pool.kind, &pool.state) {
            (Kind::V4 { id, .. }, State::V3(state)) => {
                Some((*id, pool.token0.is_zero(), state.liquidity()))
            }
            _ => None,
        });
        all.collect()
    };
    let real = v4(&engine);
    assert!(real.iter().any(|(.., liquidity)| *liquidity > Some(0)));
    let price = U256::one() << 96;
    for block in 0..4 {
        let make = |i: u32| {
            let key = v4_key(1_000 + 40 * block + i, 17);
            (V4_MANAGER, format!("6276cbbe{key}{price:064x}"))
        };
        let calls: Vec<_> = (0..40).map(make).collect();
        head = chain.block(&head, &calls).await;
        chain.commit(&head).await;
        engine.update().unwrap();
    }
    let late = QuoteEngine::new(chain.store.clone(), &pairs);
    late.update().unwrap();
    for engine in [&engine, &late] {
        let now = v4(engine);
        // All of them trade ETH, which counts apart from WETH.
        assert_eq!(now.iter().filter(|(_, ether, _)| *ether).count(), 100);
        assert!(real.iter().all(|pool| now.contains(pool)));
    }
}

/// Anybody can make pools of any two tokens. However many there are, the real ones stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_pools_do_not_push_out_real_ones() {
    let all = [(i32::MIN, i32::MAX, 2 * E18)];
    let genesis = ekubo_genesis(EKUBO, "00c49ba5e353f7ce00000000", -20_256_288, &all);
    let dir = tempfile::tempdir().unwrap();
    let chain = Chain::new(dir.path(), genesis).await;
    let mut head = chain.store.get_block_header(0).unwrap().unwrap();
    let pairs = [(address(USDC), address(WETH))];
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    engine.update().unwrap();
    let real = |engine: &QuoteEngine| {
        let snapshot = engine.snapshot().unwrap();
        let deep = snapshot.pools.iter().filter(|pool| match &pool.state {
            State::Ekubo(pool) => pool.liquidity() == Some(2 * E18),
            _ => false,
        });
        (snapshot.pools.len(), deep.count())
    };
    assert_eq!(real(&engine), (1, 1));
    // Another that has no room for settings.
    let full = QuoteEngine::new(chain.store.clone(), &pairs).with_keys(0);
    full.update().unwrap();
    // `initializePool`, with fees that nobody uses.
    for block in 0..5 {
        let make = |i: u64| {
            let fee = 1_000_000 + 40 * block + i;
            let key = format!("{ETH:0>64}{USDC:0>64}{:040}{fee:016x}{:08x}", 0, 0);
            (EKUBO, format!("c0530244{key}{:0>64x}", 7))
        };
        let calls: Vec<_> = (0..40).map(make).collect();
        head = chain.block(&head, &calls).await;
        chain.commit(&head).await;
        engine.update().unwrap();
        full.update().unwrap();
    }
    assert_eq!(real(&engine), (100, 1));
    assert_eq!(real(&full), (100, 1));
    // One that starts now, and finds them all at once.
    let engine = QuoteEngine::new(chain.store.clone(), &pairs);
    engine.update().unwrap();
    assert_eq!(real(&engine), (100, 1));
}
