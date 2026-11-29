#![allow(clippy::unwrap_used)]

use super::discovery::{
    MAX_DISCOVERED_SLOTS, MAX_DISCOVERY_CANDIDATES, PANIC_IN_DISCOVERY_PASS_BLOCK,
    PANIC_IN_READ_AHEAD_BLOCK, UpFrontDiscovery, panic_in_io_job_address, up_front_candidates,
};
use super::*;
use bytes::Bytes;
use ethrex_common::constants::DEFAULT_OMMERS_HASH;
use ethrex_common::types::{
    AccountState, AccountUpdate, BlockBody, ChainConfig, Code, CodeMetadata, EIP1559Transaction,
    Receipt, TxKind,
};
use ethrex_common::utils::keccak;
use ethrex_common::{H160, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_levm::db::CachingDatabase;
use ethrex_levm::errors::DatabaseError;
use ethrex_rlp::encode::PayloadRLPEncode;
use k256::ecdsa::SigningKey;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

const BASE_FEE: u64 = 7;
const BLOCK_GAS_LIMIT: u64 = 30_000_000;

fn chain_config() -> ChainConfig {
    ChainConfig {
        chain_id: 1,
        homestead_block: Some(0),
        eip150_block: Some(0),
        eip155_block: Some(0),
        eip158_block: Some(0),
        byzantium_block: Some(0),
        constantinople_block: Some(0),
        petersburg_block: Some(0),
        istanbul_block: Some(0),
        berlin_block: Some(0),
        london_block: Some(0),
        terminal_total_difficulty: Some(0),
        terminal_total_difficulty_passed: true,
        shanghai_time: Some(0),
        cancun_time: Some(0),
        ..Default::default()
    }
}

/// Accounts with code and storage, all in memory.
#[derive(Default)]
struct MockStore {
    accounts: HashMap<Address, AccountState>,
    codes: HashMap<H256, Bytes>,
    storage: HashMap<(Address, H256), U256>,
    /// An account whose every storage read waits as on the disk, for how long.
    slow: Option<(Address, Duration)>,
    /// A slot whose read fails.
    failing: Option<(Address, H256)>,
    /// Whether Prague is active, for EIP-7702 delegations.
    prague: bool,
}

impl MockStore {
    fn account(mut self, address: Address, balance: u64, code: &[u8]) -> Self {
        let code_hash = if code.is_empty() {
            *EMPTY_KECCAK_HASH
        } else {
            keccak(code)
        };
        self.codes.insert(code_hash, Bytes::copy_from_slice(code));
        self.accounts.insert(
            address,
            AccountState {
                balance: U256::from(balance),
                code_hash,
                ..Default::default()
            },
        );
        self
    }

    fn slot(mut self, address: Address, slot: u64, value: u64) -> Self {
        self.storage
            .insert((address, H256::from_low_u64_be(slot)), U256::from(value));
        self
    }

    fn nonce(mut self, address: Address, nonce: u64) -> Self {
        if let Some(account) = self.accounts.get_mut(&address) {
            account.nonce = nonce;
        }
        self
    }

    /// Activates Prague, with the system contracts its blocks call holding a STOP.
    fn prague(self) -> Self {
        let store = [
            crate::system_contracts::HISTORY_STORAGE_ADDRESS,
            crate::system_contracts::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
            crate::system_contracts::CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
        ]
        .iter()
        .fold(self, |store, contract| {
            store.account(contract.address, 0, &[0x00])
        });
        Self {
            prague: true,
            ..store
        }
    }

    /// The store under a block's cache, as warming and execution see it.
    fn cached(self) -> Arc<dyn Database> {
        Arc::new(CachingDatabase::new(Arc::new(self), false))
    }
}

impl Database for MockStore {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        Ok(self.accounts.get(&address).copied().unwrap_or_default())
    }
    fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
        if let Some((slow, delay)) = self.slow
            && slow == address
        {
            std::thread::sleep(delay);
        }
        if self.failing == Some((address, key)) {
            return Err(DatabaseError::Custom("failing slot".to_string()));
        }
        Ok(self
            .storage
            .get(&(address, key))
            .copied()
            .unwrap_or_default())
    }
    fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
        Ok(H256::zero())
    }
    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        Ok(if self.prague {
            ChainConfig {
                prague_time: Some(0),
                ..chain_config()
            }
        } else {
            chain_config()
        })
    }
    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
        let code = self.codes.get(&code_hash).cloned().unwrap_or_default();
        Ok(Code::from_bytecode(code, &NativeCrypto))
    }
    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        let length = self.codes.get(&code_hash).map_or(0, Bytes::len);
        Ok(CodeMetadata {
            length: u64::try_from(length).unwrap(),
        })
    }
}

fn header(number: u64) -> BlockHeader {
    BlockHeader {
        number,
        gas_limit: BLOCK_GAS_LIMIT,
        timestamp: 1,
        coinbase: Address::repeat_byte(0xc0),
        base_fee_per_gas: Some(BASE_FEE),
        ommers_hash: *DEFAULT_OMMERS_HASH,
        withdrawals_root: Some(H256::zero()),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        // No beacon root: the block makes no system call.
        parent_beacon_block_root: None,
        ..Default::default()
    }
}

fn call(nonce: u64, to: Address, value: u64, gas_limit: u64) -> EIP1559Transaction {
    EIP1559Transaction {
        chain_id: 1,
        nonce,
        max_priority_fee_per_gas: 1,
        max_fee_per_gas: BASE_FEE + 10,
        gas_limit,
        to: TxKind::Call(to),
        value: U256::from(value),
        ..Default::default()
    }
}

fn key(n: u8) -> SigningKey {
    let bytes = [n; 32];
    SigningKey::from_bytes(&bytes.into()).unwrap()
}

fn address_of(key: &SigningKey) -> Address {
    let public = key.verifying_key().to_encoded_point(false);
    Address::from_slice(&keccak(&public.as_bytes()[1..]).0[12..])
}

fn sign(key: &SigningKey, tx: EIP1559Transaction) -> Transaction {
    let mut payload = vec![0x02u8];
    tx.encode_payload(&mut payload);
    let (signature, recovery) = key.sign_prehash_recoverable(&keccak(&payload).0).unwrap();
    let signature = signature.to_bytes();
    Transaction::EIP1559Transaction(EIP1559Transaction {
        signature_r: U256::from_big_endian(&signature[..32]),
        signature_s: U256::from_big_endian(&signature[32..]),
        signature_y_parity: recovery.to_byte().into(),
        ..tx
    })
}

/// Adds one to slot 0.
const COUNTER_CODE: [u8; 10] = [0x60, 0x00, 0x54, 0x60, 0x01, 0x01, 0x60, 0x00, 0x55, 0x00];

fn counter() -> Address {
    Address::repeat_byte(0x33)
}

/// A block whose first transaction sends value to `recipient`, and whose later transactions
/// include one sender's two transactions and two calls to the same counter, the second of
/// which reads the first one's write.
fn equivalence_block(number: u64, recipient: Address) -> (Block, MockStore) {
    let keys = [key(1), key(2), key(3)];
    let store = keys
        .iter()
        .fold(MockStore::default(), |store, key| {
            store.account(address_of(key), 10u64.pow(18), &[])
        })
        .account(counter(), 0, &COUNTER_CODE)
        .slot(counter(), 0, 5);
    let transactions = vec![
        sign(&keys[0], call(0, recipient, 1, 21_000)),
        sign(&keys[1], call(0, counter(), 0, 100_000)),
        sign(&keys[2], call(0, counter(), 0, 100_000)),
        sign(&keys[0], call(1, Address::repeat_byte(0x44), 2, 21_000)),
    ];
    let body = BlockBody {
        transactions,
        ommers: Vec::new(),
        withdrawals: Some(Vec::new()),
    };
    (Block::new(header(number), body), store)
}

/// What executing a block left: its receipts, its gas and its state changes by account.
#[derive(Debug, PartialEq)]
struct Executed {
    receipts: Vec<Receipt>,
    gas_used: u64,
    updates: BTreeMap<Address, AccountUpdate>,
}

/// Executes `block` on a fresh cache over `store`, after warming it as on a cold store when
/// `warm`, and returns what execution left with the warmed results and their counters.
fn execute(block: &Block, store: MockStore, warm: bool) -> (Executed, Option<WarmedTxs>) {
    let store = store.cached();
    let warmed = warm.then(|| WarmedTxs::new(block.body.transactions.len(), BLOCK_GAS_LIMIT));
    if let Some(warmed) = &warmed {
        LEVM::warm_block_with(
            block,
            store.clone(),
            VMType::L1,
            &NativeCrypto,
            &AtomicBool::new(false),
            None,
            Some(warmed),
            true,
            true,
        )
        .unwrap();
    }
    let executed = run_block(block, store, warmed.as_ref()).unwrap();
    (executed, warmed)
}

/// Executes `block` on `store` while a read-ahead serves it, with `warmed` results.
fn run_block(
    block: &Block,
    store: Arc<dyn Database>,
    warmed: Option<&WarmedTxs>,
) -> Result<Executed, EvmError> {
    let mut db = GeneralizedDatabase::new(store.clone());
    let (merkleizer, transitions) = std::sync::mpsc::channel();
    let (result, _) =
        LEVM::with_read_ahead(block, store, VMType::L1, &NativeCrypto, warmed, || {
            LEVM::execute_block_pipeline(
                block,
                &mut db,
                VMType::L1,
                Some(merkleizer),
                &AtomicUsize::new(0),
                &NativeCrypto,
                None,
                false,
                None,
                warmed,
            )
        })?;
    let mut updates: BTreeMap<Address, AccountUpdate> = BTreeMap::new();
    for update in transitions.try_iter().flatten() {
        match updates.entry(update.address) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(update);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                entry.get_mut().merge(update)
            }
        }
    }
    Ok(Executed {
        receipts: result.receipts,
        gas_used: result.block_gas_used,
        updates,
    })
}

fn panics(warmed: Option<WarmedTxs>) -> u64 {
    warmed.map_or(0, |warmed| {
        warmed.stats().warm_panics.load(Ordering::Relaxed)
    })
}

/// A discovery pass that panics SHALL be contained: warming returns, the panic is counted, and
/// the block executes to what it executes to without the warmer.
#[test]
fn a_panicking_discovery_pass_leaves_the_block_unchanged() {
    let recipient = Address::repeat_byte(0x77);
    let (block, store) = equivalence_block(PANIC_IN_DISCOVERY_PASS_BLOCK, recipient);
    let (without_warmer, _) = execute(&block, store, false);
    let (block, store) = equivalence_block(PANIC_IN_DISCOVERY_PASS_BLOCK, recipient);
    let (with_warmer, warmed) = execute(&block, store, true);

    assert!(panics(warmed) >= 1, "the injected panic did not fire");
    assert_eq!(with_warmer, without_warmer);
}

/// An I/O job that panics SHALL be contained the same way, leaving only its keys cold.
#[test]
fn a_panicking_io_job_leaves_the_block_unchanged() {
    let (block, store) = equivalence_block(1, panic_in_io_job_address());
    let (without_warmer, _) = execute(&block, store, false);
    let (block, store) = equivalence_block(1, panic_in_io_job_address());
    let (with_warmer, warmed) = execute(&block, store, true);

    assert!(panics(warmed) >= 1, "the injected panic did not fire");
    assert_eq!(with_warmer, without_warmer);
}

/// Reads slots `count` down to 1.
fn slot_loop_code(count: u16) -> Vec<u8> {
    let [high, low] = count.to_be_bytes();
    vec![
        0x61, high, low,  // PUSH2 count
        0x5b, // JUMPDEST
        0x80, 0x54, 0x50, // DUP1 SLOAD POP
        0x60, 0x01, 0x90, 0x03, // PUSH1 1 SWAP1 SUB
        0x80, 0x60, 0x03, 0x57, // DUP1 PUSH1 3 JUMPI
        0x00, // STOP
    ]
}

/// Follows slot 0's value as the next slot to read until it reads zero, so each discovery
/// pass finds one more slot.
const SLOT_CHAIN_CODE: [u8; 9] = [0x60, 0x00, 0x5b, 0x54, 0x80, 0x60, 0x02, 0x57, 0x00];

/// What discovery did warming `txs` against `store` in one block.
struct Discovered {
    slots: u64,
    slots_exhausted: bool,
    rounds: u64,
    most_unit_rounds: usize,
    peak_pass_gas: u64,
}

fn discover(store: MockStore, txs: &[(Transaction, Address)]) -> Discovered {
    let txs_with_sender: Vec<(&Transaction, Address)> =
        txs.iter().map(|(tx, sender)| (tx, *sender)).collect();
    let budget = DiscoveryBudget::new(BLOCK_GAS_LIMIT);
    let stats = &budget.stats;
    LEVM::warm_units_discovering(
        group_by_sender(&txs_with_sender),
        &header(1),
        store.cached(),
        VMType::L1,
        &NativeCrypto,
        &|| false,
        None,
        None,
        true,
        true,
        &budget,
    )
    .unwrap();
    Discovered {
        slots: stats.discovered_slots.load(Ordering::Relaxed),
        slots_exhausted: stats.slots_budget_exhausted.load(Ordering::Relaxed),
        rounds: stats.discovery_rounds.load(Ordering::Relaxed),
        most_unit_rounds: budget.most_unit_rounds.load(Ordering::Relaxed),
        peak_pass_gas: budget.peak_pass_gas.load(Ordering::Relaxed),
    }
}

/// A block whose transactions read 16,000 cold slots SHALL have discovery fetch at most the
/// block's slot budget, no unit pass more than the round limit, and the passes running at
/// once hold at most the block's gas limit, here exceeded by the four units' 40M.
#[test]
fn discovery_stays_within_the_block_budgets() {
    let code = slot_loop_code(4_000);
    let mut store = MockStore::default();
    let mut txs = Vec::new();
    for n in 0..4 {
        let sender = H160::from_low_u64_be(0x1000 + n);
        let contract = H160::from_low_u64_be(0x2000 + n);
        store = store
            .account(sender, 10u64.pow(18), &[])
            .account(contract, 0, &code);
        let tx = Transaction::EIP1559Transaction(call(0, contract, 0, 10_000_000));
        txs.push((tx, sender));
    }

    let discovered = discover(store, &txs);

    assert_eq!(discovered.slots, MAX_DISCOVERED_SLOTS as u64);
    assert!(discovered.slots_exhausted);
    assert!(discovered.most_unit_rounds <= MAX_DISCOVERY_ROUNDS);
    assert!(discovered.peak_pass_gas > 0);
    assert!(discovered.peak_pass_gas <= BLOCK_GAS_LIMIT);
}

/// A unit that keeps finding reads one at a time SHALL stop discovering after the round
/// limit.
#[test]
fn a_unit_discovers_for_at_most_the_round_limit() {
    let sender = H160::from_low_u64_be(0x1000);
    let contract = H160::from_low_u64_be(0x2000);
    let store = (0..20).fold(
        MockStore::default()
            .account(sender, 10u64.pow(18), &[])
            .account(contract, 0, &SLOT_CHAIN_CODE),
        |store, slot| store.slot(contract, slot, slot + 1),
    );
    let tx = Transaction::EIP1559Transaction(call(0, contract, 0, 1_000_000));

    let discovered = discover(store, &[(tx, sender)]);

    assert_eq!(discovered.most_unit_rounds, MAX_DISCOVERY_ROUNDS);
    assert_eq!(discovered.rounds, MAX_DISCOVERY_ROUNDS as u64);
}

/// Reads slots 0..20 one after another and reverts on one that holds zero.
const GUARDED_WALK_CODE: [u8; 25] = [
    0x60, 0x00, // PUSH1 0: i
    0x5b, // JUMPDEST: loop
    0x80, 0x54, // DUP1 SLOAD: slot i
    0x60, 0x0d, 0x57, // PUSH1 13 JUMPI: to `ok` while slot i is not zero
    0x60, 0x00, 0x60, 0x00, 0xfd, // REVERT
    0x5b, // JUMPDEST: ok
    0x60, 0x01, 0x01, // PUSH1 1 ADD: i + 1
    0x80, 0x60, 20, 0x11, // DUP1 PUSH1 20 GT: 20 > i + 1
    0x60, 0x02, 0x57, // PUSH1 2 JUMPI
    0x00, // STOP
];

/// What warming did with one unit that runs no discovery of its own, as on a block the mempool
/// prewarmer warmed, against a store whose `contract` storage holds each slot's index plus one
/// for `slots` slots and is slow to read.
struct HandedOff {
    handoffs: u64,
    most_unit_rounds: usize,
    published: bool,
}

fn hand_off(code: &[u8], slots: u64) -> HandedOff {
    let sender = H160::from_low_u64_be(0x1000);
    let contract = H160::from_low_u64_be(0x2000);
    let mut store = (0..slots).fold(
        MockStore::default()
            .account(sender, 10u64.pow(18), &[])
            .account(contract, 0, code),
        |store, slot| store.slot(contract, slot, slot + 1),
    );
    store.slow = Some((contract, Duration::from_micros(100)));
    let tx = Transaction::EIP1559Transaction(call(0, contract, 0, 1_000_000));
    let results = WarmedTxs::new(1, BLOCK_GAS_LIMIT);
    let budget = DiscoveryBudget::new(BLOCK_GAS_LIMIT);
    let stats = &budget.stats;
    LEVM::warm_units_discovering(
        group_by_sender(&[(&tx, sender)]),
        &header(1),
        store.cached(),
        VMType::L1,
        &NativeCrypto,
        &|| false,
        None,
        Some(&results),
        false,
        false,
        &budget,
    )
    .unwrap();
    HandedOff {
        handoffs: stats.tier2_handoffs.load(Ordering::Relaxed),
        most_unit_rounds: budget.most_unit_rounds.load(Ordering::Relaxed),
        published: results.take(0).is_some(),
    }
}

/// A unit whose direct run waits on the disk for `HANDOFF_SLOW_READS` slots SHALL be handed
/// to discovery, and SHALL stop discovering after two passes in a row past the second that
/// each find at most two new slots.
#[test]
fn a_handed_off_unit_stops_after_two_trickling_passes() {
    let handed_off = hand_off(&SLOT_CHAIN_CODE, 30);

    assert_eq!(handed_off.handoffs, 1);
    // Each pass finds the chain's next slot: passes 3 and 4 trickle.
    assert_eq!(handed_off.most_unit_rounds, 4);
}

/// After a handed-off unit's pass whose transaction failed, the next pass SHALL read missing
/// slots as the next placeholder, so a walk that fails on a slot read as zero finishes.
#[test]
fn a_failed_pass_moves_missing_slots_to_the_next_placeholder() {
    let handed_off = hand_off(&GUARDED_WALK_CODE, 20);

    assert_eq!(handed_off.handoffs, 1);
    // Pass 1 reverts on the first missing slot read as zero; pass 2 reads the rest as one and
    // finds them all; pass 3 reads only cached state and is the unit's warming.
    assert_eq!(handed_off.most_unit_rounds, 3);
    assert!(handed_off.published);
}

/// A block SHALL admit at most `MAX_DISCOVERY_CANDIDATES` discovery candidates.
#[test]
fn a_block_admits_at_most_the_candidate_limit() {
    let budget = DiscoveryBudget::new(BLOCK_GAS_LIMIT);

    assert!((0..MAX_DISCOVERY_CANDIDATES).all(|_| budget.try_claim_candidate()));
    assert!(!budget.try_claim_candidate());
}

/// A unit per sender, each calling the counter with the given gas limit.
fn calls(gas_limits: &[u64]) -> Vec<(Transaction, Address)> {
    gas_limits
        .iter()
        .enumerate()
        .map(|(n, gas_limit)| {
            let tx = Transaction::EIP1559Transaction(call(0, counter(), 0, *gas_limit));
            (tx, H160::from_low_u64_be(0x1000 + n as u64))
        })
        .collect()
}

fn up_front(
    txs: &[(Transaction, Address)],
    mode: UpFrontDiscovery,
    discovery: bool,
    cold: bool,
    claimed_before: usize,
) -> (Vec<u64>, u64) {
    let txs_with_sender: Vec<(&Transaction, Address)> =
        txs.iter().map(|(tx, sender)| (tx, *sender)).collect();
    let units = group_by_sender(&txs_with_sender);
    let budget = DiscoveryBudget::new(BLOCK_GAS_LIMIT);
    let stats = &budget.stats;
    for _ in 0..claimed_before {
        assert!(budget.try_claim_candidate());
    }
    let chosen = up_front_candidates(&units, mode, discovery, cold, &budget);
    let gas = chosen.iter().map(|&i| units[i].gas_limit()).collect();
    (gas, stats.tier1_candidates.load(Ordering::Relaxed))
}

/// The up-front candidates SHALL be the units with a contract call of at least 10M gas, heaviest
/// first, as many as the block's candidate slots allow.
#[test]
fn up_front_candidates_are_the_heaviest_contract_calls() {
    let gas_limits: Vec<u64> = (0..18).map(|n| 10_000_000 + n * 1_000_000).collect();
    let mut txs = calls(&gas_limits);
    // A heavier contract creation and a call just under the threshold are not candidates.
    let create = EIP1559Transaction {
        to: TxKind::Create,
        ..call(0, counter(), 0, 30_000_000)
    };
    txs.push((
        Transaction::EIP1559Transaction(create),
        H160::from_low_u64_be(0x2000),
    ));
    txs.extend(
        calls(&[9_999_999])
            .into_iter()
            .map(|(tx, _)| (tx, H160::from_low_u64_be(0x2001))),
    );

    let (gas, counted) = up_front(&txs, UpFrontDiscovery::Always, true, false, 0);

    let heaviest: Vec<u64> = gas_limits
        .iter()
        .rev()
        .take(MAX_DISCOVERY_CANDIDATES)
        .copied()
        .collect();
    assert_eq!(gas, heaviest);
    assert_eq!(counted, MAX_DISCOVERY_CANDIDATES as u64);
    // Candidates the block already gave out are not available again.
    let (gas, _) = up_front(&txs, UpFrontDiscovery::Always, true, false, 14);
    assert_eq!(gas, heaviest[..2].to_vec());
}

/// Up-front discovery SHALL follow its mode, and SHALL never run on a block where discovery is
/// off, as on a block the mempool prewarmer warmed.
#[test]
fn up_front_discovery_follows_its_mode_and_block_discovery() {
    let txs = calls(&[12_000_000]);
    for (mode, discovery, cold, chosen) in [
        (UpFrontDiscovery::Always, false, true, 0),
        (UpFrontDiscovery::WhenStoreCold, false, true, 0),
        (UpFrontDiscovery::Off, true, true, 0),
        (UpFrontDiscovery::WhenStoreCold, true, false, 0),
        (UpFrontDiscovery::WhenStoreCold, true, true, 1),
        (UpFrontDiscovery::Always, true, false, 1),
    ] {
        let (gas, counted) = up_front(&txs, mode, discovery, cold, 0);
        assert_eq!(
            gas.len(),
            chosen,
            "{mode:?} discovery={discovery} cold={cold}"
        );
        assert_eq!(counted, chosen as u64);
    }
}

/// A block whose heavy contract call discovers up front SHALL execute to what it executes to
/// without the warmer.
#[test]
fn up_front_discovery_leaves_the_block_unchanged() {
    let block_and_store = || {
        let keys = [key(4), key(5)];
        let store = keys
            .iter()
            .fold(MockStore::default(), |store, key| {
                store.account(address_of(key), 10u64.pow(18), &[])
            })
            .account(counter(), 0, &COUNTER_CODE)
            .slot(counter(), 0, 5);
        let transactions = vec![
            sign(&keys[0], call(0, counter(), 0, 12_000_000)),
            sign(&keys[1], call(0, counter(), 0, 100_000)),
        ];
        let body = BlockBody {
            transactions,
            ommers: Vec::new(),
            withdrawals: Some(Vec::new()),
        };
        (Block::new(header(1), body), store)
    };
    let (block, store) = block_and_store();
    let (without_warmer, _) = execute(&block, store, false);
    let (block, store) = block_and_store();
    let (with_warmer, warmed) = execute(&block, store, true);

    let tier1 = warmed.map_or(0, |warmed| {
        warmed.stats().tier1_candidates.load(Ordering::Relaxed)
    });
    assert!(tier1 > 0, "no unit discovered up front");
    assert_eq!(with_warmer, without_warmer);
}

/// The block's cache, counting the batches the warmer and read-ahead insert into it.
struct CountingCache {
    cache: CachingDatabase,
    inserts: AtomicUsize,
}

impl CountingCache {
    fn new(store: MockStore) -> Arc<Self> {
        Arc::new(Self {
            cache: CachingDatabase::new(Arc::new(store), false),
            inserts: AtomicUsize::new(0),
        })
    }

    /// Asserts that nothing inserts into the cache any more.
    fn assert_settled(&self) {
        let inserts = self.inserts.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(self.inserts.load(Ordering::Relaxed), inserts);
    }
}

impl Database for CountingCache {
    fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
        self.cache.get_account_state(address)
    }
    fn get_storage_value(&self, address: Address, key: H256) -> Result<U256, DatabaseError> {
        self.cache.get_storage_value(address, key)
    }
    fn get_block_hash(&self, block_number: u64) -> Result<H256, DatabaseError> {
        self.cache.get_block_hash(block_number)
    }
    fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
        self.cache.get_chain_config()
    }
    fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
        self.cache.get_account_code(code_hash)
    }
    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
        self.cache.get_code_metadata(code_hash)
    }
    fn cached_account_state(&self, address: Address) -> Option<AccountState> {
        self.cache.cached_account_state(address)
    }
    fn cached_storage_value(&self, address: Address, key: H256) -> Option<U256> {
        self.cache.cached_storage_value(address, key)
    }
    fn cached_account_code(&self, code_hash: H256) -> Option<Code> {
        self.cache.cached_account_code(code_hash)
    }
    fn cached_code_bytes(&self) -> u64 {
        self.cache.cached_code_bytes()
    }
    fn code_cache_budget_bytes(&self) -> u64 {
        self.cache.code_cache_budget_bytes()
    }
    fn backing_store(&self) -> Option<Arc<dyn Database>> {
        self.cache.backing_store()
    }
    fn insert_fetched(&self, fetched: ethrex_levm::db::FetchedState) {
        self.inserts.fetch_add(1, Ordering::Relaxed);
        self.cache.insert_fetched(fetched);
    }
}

/// The contract whose storage execution walks, slowly, in the read-ahead blocks.
fn walker() -> Address {
    Address::repeat_byte(0x55)
}

/// A block whose first transaction reads 200 slots of `walker` that each wait as on the disk,
/// and whose second calls the counter.
fn read_ahead_block(number: u64) -> (Block, MockStore) {
    let keys = [key(6), key(7)];
    let mut store = keys
        .iter()
        .fold(MockStore::default(), |store, key| {
            store.account(address_of(key), 10u64.pow(18), &[])
        })
        .account(walker(), 0, &slot_loop_code(200))
        .account(counter(), 0, &COUNTER_CODE)
        .slot(counter(), 0, 5);
    store.slow = Some((walker(), Duration::from_micros(100)));
    let transactions = vec![
        sign(&keys[0], call(0, walker(), 0, 2_000_000)),
        sign(&keys[1], call(0, counter(), 0, 100_000)),
    ];
    let body = BlockBody {
        transactions,
        ommers: Vec::new(),
        withdrawals: Some(Vec::new()),
    };
    (Block::new(header(number), body), store)
}

fn tier3(warmed: &WarmedTxs) -> u64 {
    warmed
        .stats()
        .tier3_inflight_started
        .load(Ordering::Relaxed)
}

/// A transaction execution finds cold SHALL be read ahead while it runs, and the block SHALL
/// execute to what it executes to without that; nothing SHALL write to the cache after.
#[test]
fn a_transaction_read_ahead_while_it_runs_leaves_the_block_unchanged() {
    let (block, store) = read_ahead_block(1);
    let without = run_block(&block, store.cached(), None).unwrap();
    let (block, store) = read_ahead_block(1);
    let cache = CountingCache::new(store);
    let warmed = WarmedTxs::new(block.body.transactions.len(), BLOCK_GAS_LIMIT);
    let with = run_block(&block, cache.clone(), Some(&warmed)).unwrap();

    assert_eq!(tier3(&warmed), 1);
    assert_eq!(with, without);
    cache.assert_settled();
}

/// A read-ahead that panics SHALL be contained, leaving the block as execution alone leaves it.
#[test]
fn a_panicking_read_ahead_leaves_the_block_unchanged() {
    let (block, store) = read_ahead_block(PANIC_IN_READ_AHEAD_BLOCK);
    let without = run_block(&block, store.cached(), None).unwrap();
    let (block, store) = read_ahead_block(PANIC_IN_READ_AHEAD_BLOCK);
    let warmed = WarmedTxs::new(block.body.transactions.len(), BLOCK_GAS_LIMIT);
    let with = run_block(&block, store.cached(), Some(&warmed)).unwrap();

    assert_eq!(tier3(&warmed), 1);
    assert!(warmed.stats().warm_panics.load(Ordering::Relaxed) >= 1);
    assert_eq!(with, without);
}

/// A block whose execution fails mid-way SHALL still have its read-ahead stopped and joined
/// before execution returns: nothing writes to the cache after.
#[test]
fn a_read_ahead_ends_with_a_block_that_fails_mid_way() {
    let (block, mut store) = read_ahead_block(1);
    store.failing = Some((walker(), H256::from_low_u64_be(150)));
    let cache = CountingCache::new(store);
    let warmed = WarmedTxs::new(block.body.transactions.len(), BLOCK_GAS_LIMIT);

    assert!(run_block(&block, cache.clone(), Some(&warmed)).is_err());
    assert_eq!(tier3(&warmed), 1);
    cache.assert_settled();
}

/// A read-ahead SHALL stop once execution moves past its transaction, starting no further
/// pass.
#[test]
fn a_read_ahead_stops_once_execution_moves_past_its_transaction() {
    // Each pass finds the chain's next slot, which takes 20 ms to read: left alone, the
    // read-ahead would run four passes.
    let sender = key(8);
    let chain = Address::repeat_byte(0x66);
    let fast = Address::repeat_byte(0x67);
    let mut store = (0..60).fold(
        MockStore::default()
            .account(address_of(&sender), 10u64.pow(18), &[])
            .account(chain, 0, &SLOT_CHAIN_CODE),
        |store, slot| store.slot(chain, slot, slot + 1),
    );
    store.slow = Some((chain, Duration::from_millis(20)));
    let body = BlockBody {
        transactions: vec![sign(&sender, call(0, chain, 0, 1_000_000))],
        ommers: Vec::new(),
        withdrawals: Some(Vec::new()),
    };
    let block = Block::new(header(1), body);
    let cache = CountingCache::new(store);
    let store: Arc<dyn Database> = cache.clone();
    let warmed = WarmedTxs::new(1, BLOCK_GAS_LIMIT);

    let (rounds_when_moved_on, moved_on) = LEVM::with_read_ahead(
        &block,
        store.clone(),
        VMType::L1,
        &NativeCrypto,
        Some(&warmed),
        || {
            // Execution misses the cache for the transaction's first reads.
            let _observing = warmed.observe_misses().unwrap();
            for slot in 0..24 {
                store
                    .get_storage_value(fast, H256::from_low_u64_be(slot))
                    .unwrap();
            }
            let waiting = std::time::Instant::now();
            while tier3(&warmed) == 0 && waiting.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(1));
            }
            warmed.executed.store(1, Ordering::Relaxed);
            (
                warmed.stats().discovery_rounds.load(Ordering::Relaxed),
                std::time::Instant::now(),
            )
        },
    );

    assert_eq!(tier3(&warmed), 1);
    assert!(warmed.stats().discovery_rounds.load(Ordering::Relaxed) <= rounds_when_moved_on + 1);
    assert!(moved_on.elapsed() < Duration::from_millis(500));
    cache.assert_settled();
}

// Blocks whose warmed results execution takes although state they did not use moved under
// them, and blocks where what moved was used: either way the block SHALL execute to what it
// executes to without the warmer, and the cases check which results were taken.

/// What executing a block gave: the block, or the error that rejected it.
type Outcome = Result<Executed, String>;

/// Executes `block` like [`execute`], keeping the error of a block that fails.
fn execute_outcome(block: &Block, store: MockStore, warm: bool) -> (Outcome, Option<WarmedTxs>) {
    let store = store.cached();
    let warmed = warm.then(|| WarmedTxs::new(block.body.transactions.len(), BLOCK_GAS_LIMIT));
    if let Some(warmed) = &warmed {
        LEVM::warm_block_with(
            block,
            store.clone(),
            VMType::L1,
            &NativeCrypto,
            &AtomicBool::new(false),
            None,
            Some(warmed),
            true,
            true,
        )
        .unwrap();
    }
    let outcome = run_block(block, store, warmed.as_ref()).map_err(|error| format!("{error:?}"));
    (outcome, warmed)
}

/// Warmed results execution took and rejected, from the block's metrics line.
fn taken_and_rejected(warmed: &WarmedTxs) -> (u64, u64) {
    let line = warmed.stats().to_string();
    let count = |name: &str| -> u64 {
        line.split_whitespace()
            .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('=')?.parse().ok())
            .unwrap()
    };
    (count("reused"), count("rejected"))
}

/// Executes the block `case` builds without the warmer and with its warmed results, asserts
/// both give the same outcome, and returns it with the results taken and rejected.
fn equivalent(case: impl Fn() -> (Block, MockStore)) -> (Outcome, (u64, u64)) {
    let (block, store) = case();
    let (without, _) = execute_outcome(&block, store, false);
    let (block, store) = case();
    let (with, warmed) = execute_outcome(&block, store, true);
    assert_eq!(with, without, "the warmed results changed the block");
    (with, taken_and_rejected(&warmed.unwrap()))
}

fn block_of(number: u64, transactions: Vec<Transaction>) -> Block {
    let body = BlockBody {
        transactions,
        ommers: Vec::new(),
        withdrawals: Some(Vec::new()),
    };
    Block::new(header(number), body)
}

fn prague_block_of(number: u64, transactions: Vec<Transaction>) -> Block {
    let mut block = block_of(number, transactions);
    block.header.requests_hash = Some(*ethrex_common::constants::DEFAULT_REQUESTS_HASH);
    block
}

const FUNDS: u64 = 10u64.pow(18);

/// The upfront cost of a [`call`] with a gas limit of 100_000 and no value.
const UPFRONT: u64 = 100_000 * (BASE_FEE + 10);

/// Pays `amount` to the caller, unless called with value.
fn pay_caller_code(amount: u64) -> Vec<u8> {
    let mut code = vec![0x34, 0x60, 26, 0x57]; // CALLVALUE, PUSH1 26, JUMPI
    code.extend_from_slice(&[0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x67]); // 4 x PUSH1 0, PUSH8
    code.extend_from_slice(&amount.to_be_bytes());
    code.extend_from_slice(&[0x33, 0x5a, 0xf1, 0x50, 0x00]); // CALLER, GAS, CALL, POP, STOP
    code.extend_from_slice(&[0x5b, 0x00]); // 26: JUMPDEST, STOP
    code
}

/// Stores its own balance in slot 0, unless called with value.
const SELF_BALANCE_CODE: [u8; 11] = [
    0x34, 0x60, 9, 0x57, 0x47, 0x60, 0x00, 0x55, 0x00, 0x5b, 0x00,
];

/// Self-destructs to the caller, unless called with value.
const DESTROY_CODE: [u8; 8] = [0x34, 0x60, 6, 0x57, 0x33, 0xff, 0x5b, 0x00];

/// Writes slot 2 and reverts.
const REVERT_CODE: [u8; 10] = [0x60, 7, 0x60, 2, 0x55, 0x60, 0, 0x60, 0, 0xfd];

/// Creates an empty contract.
const CREATE_CODE: [u8; 9] = [0x60, 0, 0x60, 0, 0x60, 0, 0xf0, 0x50, 0x00];

/// Forwards the call's value to the coinbase.
const TIP_CODE: [u8; 14] = [
    0x60, 0, 0x60, 0, 0x60, 0, 0x60, 0, 0x34, 0x41, 0x5a, 0xf1, 0x50, 0x00,
];

/// Stores `watched`'s balance in slot 1.
fn balance_reader_code(watched: Address) -> Vec<u8> {
    let mut code = vec![0x73];
    code.extend_from_slice(watched.as_bytes());
    code.extend_from_slice(&[0x31, 0x60, 1, 0x55, 0x00]);
    code
}

/// An EIP-7702 delegation to `target`.
fn delegation(target: Address) -> Vec<u8> {
    let mut code = vec![0xef, 0x01, 0x00];
    code.extend_from_slice(target.as_bytes());
    code
}

/// A store with `keys` funded and the counter deployed.
fn funded(keys: &[&SigningKey]) -> MockStore {
    keys.iter()
        .fold(MockStore::default(), |store, key| {
            store.account(address_of(key), FUNDS, &[])
        })
        .account(counter(), 0, &COUNTER_CODE)
        .slot(counter(), 0, 5)
}

/// A sender paid by an earlier transaction SHALL have its warmed result taken, with what it
/// moved applied on top of the balance execution has; one that could not pay at the parent
/// state has no result to take.
#[test]
fn a_sender_paid_earlier_in_the_block_keeps_its_result() {
    let (payer, paid) = (key(20), key(21));
    let (outcome, counts) = equivalent(|| {
        let store = funded(&[&payer, &paid]);
        let transactions = vec![
            sign(&payer, call(0, address_of(&paid), 5_000, 21_000)),
            sign(&paid, call(0, counter(), 0, 100_000)),
        ];
        (block_of(1, transactions), store)
    });
    assert!(outcome.is_ok());
    assert_eq!(counts, (2, 0));

    let (outcome, counts) = equivalent(|| {
        let store = funded(&[&payer]);
        let transactions = vec![
            sign(&payer, call(0, address_of(&paid), UPFRONT, 21_000)),
            sign(&paid, call(0, counter(), 0, 100_000)),
        ];
        (block_of(1, transactions), store)
    });
    assert!(outcome.is_ok());
    assert_eq!(counts, (1, 0));
}

/// A sender whose own code an earlier transaction ran to pay out of its balance SHALL have its
/// result taken while its balance still covers its upfront cost, and rejected below that, where
/// the block is invalid with or without the warmer.
#[test]
fn a_sender_drained_by_an_earlier_transaction_keeps_its_upfront_cost_check() {
    const DRAIN: u64 = 800_000;
    let (caller, sender) = (&key(22), &key(23));
    let pay = Address::repeat_byte(0x71);
    let case = |sender_balance: u64| {
        move || {
            let store = funded(&[caller])
                .prague()
                .account(address_of(sender), sender_balance, &delegation(pay))
                .account(pay, 0, &pay_caller_code(DRAIN));
            let transactions = vec![
                sign(caller, call(0, address_of(sender), 0, 100_000)),
                sign(sender, call(0, counter(), 0, 100_000)),
            ];
            (prague_block_of(1, transactions), store)
        }
    };
    // Left with exactly its upfront cost.
    let (outcome, counts) = equivalent(case(UPFRONT + DRAIN));
    assert!(outcome.is_ok());
    assert_eq!(counts, (2, 0));
    // Left one wei short of it, well above what the transaction would take: the block is
    // invalid, and fails before its second transaction is counted.
    let (outcome, counts) = equivalent(case(UPFRONT + DRAIN - 1));
    let error = outcome.unwrap_err();
    assert!(error.contains("Insufficient account funds"), "{error}");
    assert_eq!(counts, (1, 0));
}

/// A sender's chain of transactions paid in the middle by another sender SHALL keep its results,
/// whether its group warms whole or split into one unit per transaction.
#[test]
fn a_sender_chain_paid_in_the_middle_keeps_its_results() {
    let (chain, payer, filler) = (&key(24), &key(25), &key(48));
    let case = |gas_limit: u64| {
        move || {
            // A nonce other than zero lets the payment's result take the chain's moved nonce.
            let store = funded(&[chain, payer, filler]).nonce(address_of(chain), 1);
            let mut transactions = vec![
                sign(chain, call(1, counter(), 0, gas_limit)),
                sign(payer, call(0, address_of(chain), 5_000, 21_000)),
                sign(chain, call(2, counter(), 0, gas_limit)),
                sign(chain, call(3, counter(), 0, gas_limit)),
            ];
            if gas_limit < 1_000_000 {
                // A transfer declaring most of the block's gas keeps the light chain's share
                // low enough for its group to warm whole.
                let idle = Address::repeat_byte(0x7b);
                transactions.push(sign(filler, call(0, idle, 1, 20_000_000)));
            }
            (block_of(1, transactions), store)
        }
    };
    // Whole: every result is taken.
    let (outcome, counts) = equivalent(case(100_000));
    assert!(outcome.is_ok());
    assert_eq!(counts, (5, 0));
    // Split: only the chain's first transaction has a result, besides the payment.
    let (outcome, counts) = equivalent(case(6_000_000));
    assert!(outcome.is_ok());
    assert_eq!(counts, (2, 0));
}

/// A reverting transaction from a sender whose balance moved SHALL have its result taken, its
/// returned value and fee applied on top.
#[test]
fn a_reverting_transaction_of_a_paid_sender_keeps_its_result() {
    let (payer, sender) = (key(26), key(27));
    let reverter = Address::repeat_byte(0x72);
    let (outcome, counts) = equivalent(|| {
        let store = funded(&[&payer, &sender]).account(reverter, 0, &REVERT_CODE);
        let transactions = vec![
            sign(&payer, call(0, address_of(&sender), 5_000, 21_000)),
            sign(&sender, call(0, reverter, 5, 100_000)),
        ];
        (block_of(1, transactions), store)
    });
    assert!(outcome.is_ok());
    assert_eq!(counts, (2, 0));
}

/// A self-destruct moves the exact balance it reads: a result SHALL be taken while that balance
/// holds, with its beneficiary's credit on top of what execution has, and rejected once it moved.
#[test]
fn self_destructs_use_the_exact_balance() {
    let [payer, beneficiary, funder, last] = [key(28), key(29), key(30), key(31)];
    let destroyed = Address::repeat_byte(0x73);
    let (outcome, counts) = equivalent(|| {
        let store = funded(&[&payer, &beneficiary, &funder, &last]).account(
            destroyed,
            1_000,
            &DESTROY_CODE,
        );
        let transactions = vec![
            // Moves the beneficiary's balance.
            sign(&payer, call(0, address_of(&beneficiary), 5_000, 21_000)),
            // Takes the 1_000 the destroyed contract holds.
            sign(&beneficiary, call(0, destroyed, 0, 100_000)),
            // Pays it 7, after it was emptied.
            sign(&funder, call(0, destroyed, 7, 100_000)),
            // Takes the 7.
            sign(&last, call(0, destroyed, 0, 100_000)),
        ];
        (block_of(1, transactions), store)
    });
    assert!(outcome.is_ok());
    assert_eq!(counts, (2, 2));
}

/// A transfer only compares the payer's balance against its value: a result SHALL be taken
/// while the balance stays on the side of the value the warmer saw, and rejected once it
/// crosses it, at the bound itself and one wei to either side.
#[test]
fn transfer_values_bound_the_payer_balance() {
    const AMOUNT: u64 = 1_000;
    let (first, second) = (&key(32), &key(33));
    let pay = Address::repeat_byte(0x74);
    // The first transaction takes `AMOUNT` out of the payer, or pays it `credit`; the second
    // asks it for `AMOUNT`.
    let case = |payer_balance: u64, credit: u64| {
        move || {
            let store =
                funded(&[first, second]).account(pay, payer_balance, &pay_caller_code(AMOUNT));
            let transactions = vec![
                sign(first, call(0, pay, credit, 100_000)),
                sign(second, call(0, pay, 0, 100_000)),
            ];
            (block_of(1, transactions), store)
        }
    };
    // The warmed transfer went through: its result holds while the payer keeps `AMOUNT`.
    for (payer_balance, taken) in [
        (2 * AMOUNT - 1, false),
        (2 * AMOUNT, true),
        (2 * AMOUNT + 1, true),
    ] {
        let (outcome, counts) = equivalent(case(payer_balance, 0));
        assert!(outcome.is_ok());
        assert_eq!(
            counts,
            (1 + u64::from(taken), u64::from(!taken)),
            "{payer_balance}"
        );
    }
    // The warmed transfer failed: its result holds while the payer stays below `AMOUNT`.
    for (credit, taken) in [(9, true), (10, false), (11, false)] {
        let (outcome, counts) = equivalent(case(AMOUNT - 10, credit));
        assert!(outcome.is_ok());
        assert_eq!(
            counts,
            (1 + u64::from(taken), u64::from(!taken)),
            "{credit}"
        );
    }
}

/// A delegated sender whose code reads its own balance SHALL have its result rejected once
/// that balance moved, and taken while it did not.
#[test]
fn a_delegated_sender_reading_its_own_balance() {
    let (payer, sender) = (&key(34), &key(35));
    let reader = Address::repeat_byte(0x75);
    let case = |paid: bool| {
        move || {
            let store = funded(&[payer])
                .prague()
                .account(address_of(sender), FUNDS, &delegation(reader))
                .account(reader, 0, &SELF_BALANCE_CODE);
            let first = if paid {
                call(0, address_of(sender), 5_000, 100_000)
            } else {
                call(0, counter(), 0, 100_000)
            };
            let transactions = vec![
                sign(payer, first),
                sign(sender, call(0, address_of(sender), 0, 100_000)),
            ];
            (prague_block_of(1, transactions), store)
        }
    };
    let (outcome, counts) = equivalent(case(true));
    assert!(outcome.is_ok());
    assert_eq!(counts, (1, 1));
    let (outcome, counts) = equivalent(case(false));
    assert!(outcome.is_ok());
    assert_eq!(counts, (2, 0));
}

/// A credit to an account SHALL keep a later credit's result, and SHALL reject the result of a
/// transaction that read the account's balance.
#[test]
fn the_balance_of_a_credited_account() {
    let [payer, reading, crediting] = [key(36), key(37), key(38)];
    let watched = Address::repeat_byte(0x76);
    let reader = Address::repeat_byte(0x77);
    let (outcome, counts) = equivalent(|| {
        let store = funded(&[&payer, &reading, &crediting])
            .account(watched, 1, &[])
            .account(reader, 0, &balance_reader_code(watched));
        let transactions = vec![
            sign(&payer, call(0, watched, 5_000, 21_000)),
            sign(&reading, call(0, reader, 0, 100_000)),
            sign(&crediting, call(0, watched, 7, 21_000)),
        ];
        (block_of(1, transactions), store)
    });
    assert!(outcome.is_ok());
    assert_eq!(counts, (2, 1));
}

/// Every fee moves the coinbase's balance, so a transaction that touches the coinbase SHALL
/// leave no result, whether it pays it, reads it or is sent by it; the rest keep theirs.
#[test]
fn coinbase_interactions() {
    let [builder, payer, tipper, reading, other] = [key(39), key(40), key(41), key(42), key(43)];
    let tip = Address::repeat_byte(0x78);
    let reader = Address::repeat_byte(0x79);
    let coinbase = address_of(&builder);
    let (outcome, counts) = equivalent(|| {
        let store = funded(&[&builder, &payer, &tipper, &reading, &other])
            .account(tip, 0, &TIP_CODE)
            .account(reader, 0, &balance_reader_code(coinbase));
        let transactions = vec![
            sign(&payer, call(0, coinbase, 5_000, 21_000)),
            sign(&tipper, call(0, tip, 3_000, 100_000)),
            sign(&reading, call(0, reader, 0, 100_000)),
            sign(&builder, call(0, counter(), 0, 100_000)),
            sign(&other, call(0, Address::repeat_byte(0x7c), 1, 21_000)),
        ];
        let mut block = block_of(1, transactions);
        block.header.coinbase = coinbase;
        (block, store)
    });
    assert!(outcome.is_ok());
    assert_eq!(counts, (1, 0));
}

/// A nonce a transaction did not use SHALL keep its result when it moved, with the result's
/// change applied on top; a contract creation's deployer nonce SHALL reject it.
#[test]
fn nonces_count_where_the_transaction_used_them() {
    let [moved, payer, first, second] = [key(44), key(45), key(46), key(47)];
    let (outcome, counts) = equivalent(|| {
        let store = funded(&[&moved, &payer]).nonce(address_of(&moved), 3);
        let transactions = vec![
            sign(&moved, call(3, counter(), 0, 100_000)),
            sign(&payer, call(0, address_of(&moved), 5_000, 21_000)),
        ];
        (block_of(1, transactions), store)
    });
    assert!(outcome.is_ok());
    assert_eq!(counts, (2, 0));

    // The factory's first creation collides with an account at its address, so only the
    // factory's nonce moves: the second creation goes to the next address.
    let factory = Address::repeat_byte(0x7a);
    let occupied = ethrex_common::evm::calculate_create_address(factory, 1);
    let (outcome, counts) = equivalent(|| {
        let store = funded(&[&first, &second])
            .account(factory, 0, &CREATE_CODE)
            .nonce(factory, 1)
            .account(occupied, 0, &[])
            .nonce(occupied, 1);
        let transactions = vec![
            sign(&first, call(0, factory, 0, 100_000)),
            sign(&second, call(0, factory, 0, 100_000)),
        ];
        (block_of(1, transactions), store)
    });
    assert!(outcome.is_ok());
    assert_eq!(counts, (1, 1));
}
