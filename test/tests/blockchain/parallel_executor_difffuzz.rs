//! Randomized differential test of the BAL-driven parallel executor against the
//! sequential executor.
//!
//! The parallel executor ([`Blockchain`] with `bal_parallel_exec_enabled`) and the
//! sequential one must import the same block to the same post-state and receipts. The
//! repository pins this with a single hand-built block in
//! `bal_content_validation_tests::amsterdam_replay_matches_state_and_receipts_across_executors`.
//! This test adds randomized coverage: each round builds an Amsterdam block from a random mix of
//! storage writes (multiple slots), in-transaction reverts, `CREATE`, same-transaction
//! `SELFDESTRUCT`, value transfers, self-transfers and sends to fresh accounts across a small set
//! of senders (high contention), then imports it on two fresh stores, one parallel and one
//! sequential, and asserts their stored header (state root, receipts root, gas used, logs bloom),
//! receipts and final storage all match each other and the producer's header. Any divergence is a
//! consensus mismatch in the parallel path.
//!
//! `parallel_executor_difffuzz_quick` runs a fixed seed batch as part of the regular suite. The
//! ignored `parallel_executor_difffuzz_long` runs until a deadline, configured through
//! `DIFFFUZZ_SECS` (default 60) and `DIFFFUZZ_SEED` (default 1), mirroring `levm::difffuzz_ops`:
//!
//! ```text
//! DIFFFUZZ_SECS=3600 cargo test --release -p ethrex-test --test ethrex_tests \
//!     parallel_executor_difffuzz_long -- --ignored --nocapture
//! ```

use std::{
    fs::File,
    io::BufReader,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H160, H256, U256,
    types::{
        Block, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, ELASTICITY_MULTIPLIER,
        Genesis, Receipt, Transaction, TxKind, block_access_list::BlockAccessList,
    },
};
use ethrex_l2_rpc::signer::{LocalSigner, Signable, Signer};
use ethrex_storage::{EngineType, Store};
use secp256k1::SecretKey;

/// Three rich accounts from `fixtures/keys/private_keys_tests.txt` (lines 1-3), all funded in
/// `l1-bal-content.json`. A small set keeps contention high.
const SENDER_KEYS: [&str; 3] = [
    "850643a0224065ecce3882673c21f56bcf6eef86274cc21cadff15930b59fc8c",
    "180ba7fc7455b07afdf408722b32945e018ed2d5b6865915c185c733ab1f3459",
    "daf15504c22a352648a71ef2926334fe040ac1d5005019e09f6c979808024dc7",
];

/// SSTORE contract predeployed in `l1-bal-content.json`. We override its code (see
/// `genesis_with_contracts`) with a multi-slot writer: `slot = CALLDATALOAD(32)`,
/// `value = CALLDATALOAD(0)`, `SSTORE(slot, value)`, reload and `SLOAD` slot 0, and `REVERT`
/// when `value == 2` (rolls the write back, exercising the revert/rollback path).
const SSTORE_ADDR: Address = H160([
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x55, 0x0c,
]);
const MULTISLOT_CODE: [u8; 23] = [
    0x60, 0x00, 0x35, 0x60, 0x20, 0x35, 0x55, 0x60, 0x00, 0x35, 0x60, 0x02, 0x14, 0x60, 0x11, 0x57,
    0x00, 0x5b, 0x60, 0x00, 0x60, 0x00, 0xfd,
];
/// Init code that returns `MULTISLOT_CODE` (12-byte return prefix + the runtime).
const MULTISLOT_INIT: [u8; 35] = [
    0x60, 0x17, 0x60, 0x0c, 0x60, 0x00, 0x39, 0x60, 0x17, 0x60, 0x00, 0xf3, 0x60, 0x00, 0x35, 0x60,
    0x20, 0x35, 0x55, 0x60, 0x00, 0x35, 0x60, 0x02, 0x14, 0x60, 0x11, 0x57, 0x00, 0x5b, 0x60, 0x00,
    0x60, 0x00, 0xfd,
];

const TEST_MAX_FEE_PER_GAS: u64 = 10_000_000_000;
const TEST_GAS_LIMIT: u64 = 2_000_000;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn load_genesis() -> Genesis {
    let file = File::open(workspace_root().join("fixtures/genesis/l1-bal-content.json"))
        .expect("open l1-bal-content genesis");
    serde_json::from_reader(BufReader::new(file)).expect("parse l1-bal-content genesis")
}

/// Genesis with the predeployed SSTORE contract's code replaced by the multi-slot writer.
fn genesis_with_contracts() -> Genesis {
    let mut genesis = load_genesis();
    genesis
        .alloc
        .get_mut(&SSTORE_ADDR)
        .expect("SSTORE contract allocated in l1-bal-content")
        .code = Bytes::copy_from_slice(&MULTISLOT_CODE);
    genesis
}

async fn store_from_genesis(genesis: Genesis) -> Store {
    let mut store = Store::new("store.db", EngineType::InMemory).expect("build in-memory store");
    store
        .add_initial_state(genesis)
        .await
        .expect("add genesis state");
    store
}

fn blockchain(store: Store, parallel: bool) -> Blockchain {
    Blockchain::new(
        store,
        BlockchainOptions {
            bal_parallel_exec_enabled: parallel,
            // Fixtures submit zero-tip txs; opt out of the min-tip floor so admission defaults do
            // not reject them (same rationale as the other BAL tests).
            min_tip_wei: 0,
            ..Default::default()
        },
    )
}

fn signers() -> Vec<Signer> {
    SENDER_KEYS
        .iter()
        .map(|k| {
            let sk = SecretKey::from_slice(&hex::decode(k).unwrap()).unwrap();
            LocalSigner::new(sk).into()
        })
        .collect()
}

fn eip1559_tx(chain_id: u64, nonce: u64, to: TxKind, value: U256, data: Bytes) -> Transaction {
    Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: 0,
        max_fee_per_gas: TEST_MAX_FEE_PER_GAS,
        gas_limit: TEST_GAS_LIMIT,
        to,
        value,
        data,
        ..Default::default()
    })
}

async fn sign(mut tx: Transaction, signer: &Signer) -> Transaction {
    tx.sign_inplace(signer).await.unwrap();
    tx
}

/// Minimal deterministic xorshift PRNG, so a failing seed reproduces exactly.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

async fn build_block_with_mempool(
    store: &Store,
    producer: &Blockchain,
    parent: &BlockHeader,
) -> (Block, BlockAccessList, Vec<Receipt>) {
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + 12,
        fee_recipient: H160::zero(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: Some(1),
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let payload = create_payload(&args, store, Bytes::new()).unwrap();
    let result = producer.build_payload(payload).unwrap();
    let bal = result
        .block_access_list
        .expect("amsterdam block must produce a BAL");
    (result.payload, bal, result.receipts)
}

/// Builds one random block and asserts the parallel and sequential executors import it
/// identically. Returns the number of transactions actually included (0 means the round
/// produced an empty block and tested nothing).
async fn run_round(seed: u64) -> usize {
    let chain_id = load_genesis().config.chain_id;
    let signers = signers();
    let addrs: Vec<Address> = signers.iter().map(|s| s.address()).collect();

    // Producer builds the canonical block + BAL from a random mempool.
    let build_store = store_from_genesis(genesis_with_contracts()).await;
    let producer = blockchain(build_store.clone(), true);
    let parent = build_store.get_block_header(0).unwrap().unwrap();

    let mut rng = Rng(seed ^ 0x9E37_79B9_7F4A_7C15);
    let n = 3 + rng.below(18);
    let mut nonces = vec![0u64; signers.len()];
    for _ in 0..n {
        let si = rng.below(signers.len() as u64) as usize;
        let (to, data) = match rng.below(9) {
            0 | 1 | 2 => {
                let mut cd = [0u8; 64];
                cd[31] = rng.below(4) as u8; // value 0..3; 2 triggers the contract revert
                cd[63] = rng.below(8) as u8; // slot 0..7
                (TxKind::Call(SSTORE_ADDR), Bytes::copy_from_slice(&cd))
            }
            3 => (TxKind::Create, Bytes::copy_from_slice(&MULTISLOT_INIT)),
            4 => {
                // deploy + same-tx selfdestruct (SLOAD slot 0, then SELFDESTRUCT to sender)
                let mut code = vec![0x60u8, 0x00, 0x54, 0x50, 0x73];
                code.extend_from_slice(addrs[si].as_bytes());
                code.push(0xff);
                (TxKind::Create, Bytes::from(code))
            }
            5 => (
                TxKind::Call(addrs[rng.below(addrs.len() as u64) as usize]),
                Bytes::new(),
            ),
            6 => (
                TxKind::Call(Address::from_low_u64_be(0xF000 + rng.below(8))),
                Bytes::new(),
            ),
            7 => (TxKind::Call(addrs[si]), Bytes::new()), // self transfer
            _ => (TxKind::Call(SSTORE_ADDR), Bytes::new()),
        };
        let value = if rng.below(2) == 0 {
            U256::zero()
        } else {
            U256::from(rng.below(1000))
        };
        let tx = eip1559_tx(chain_id, nonces[si], to, value, data);
        nonces[si] += 1;
        let signed = sign(tx, &signers[si]).await;
        // Admission can legitimately reject (e.g. a nonce gap after an earlier drop); skip those.
        let _ = producer.add_transaction_to_pool(signed).await;
    }

    let (block, bal, expected_receipts) =
        build_block_with_mempool(&build_store, &producer, &parent).await;
    let ntx = block.body.transactions.len();
    if ntx == 0 {
        return 0;
    }
    let bal = Arc::new(bal);
    let hash = block.hash();

    for parallel in [false, true] {
        let store = store_from_genesis(genesis_with_contracts()).await;
        let importer = blockchain(store.clone(), parallel);
        importer
            .add_block_pipeline_bal(block.clone(), Some(bal.clone()))
            .unwrap_or_else(|err| {
                panic!("seed {seed}: import with parallel={parallel} failed: {err}")
            });

        let stored = store.get_block_header_by_hash(hash).unwrap().unwrap();
        assert_eq!(
            stored.state_root, block.header.state_root,
            "seed {seed}: state_root (parallel={parallel})"
        );
        assert_eq!(
            stored.receipts_root, block.header.receipts_root,
            "seed {seed}: receipts_root (parallel={parallel})"
        );
        assert_eq!(
            stored.gas_used, block.header.gas_used,
            "seed {seed}: gas_used (parallel={parallel})"
        );
        assert_eq!(
            stored.logs_bloom, block.header.logs_bloom,
            "seed {seed}: logs_bloom (parallel={parallel})"
        );
        assert_eq!(
            store.get_receipts_for_block(&hash).await.unwrap(),
            expected_receipts,
            "seed {seed}: receipts (parallel={parallel})"
        );
    }
    ntx
}

#[tokio::test]
async fn parallel_executor_difffuzz_quick() {
    let mut tested = 0usize;
    for seed in 0..24u64 {
        tested += run_round(seed).await;
    }
    assert!(
        tested > 0,
        "no non-empty block was produced; the fuzzer tested nothing"
    );
}

#[tokio::test]
#[ignore]
async fn parallel_executor_difffuzz_long() {
    fn env_u64(key: &str, default: u64) -> u64 {
        std::env::var(key)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }
    let secs = env_u64("DIFFFUZZ_SECS", 60);
    let mut seed = env_u64("DIFFFUZZ_SEED", 1);
    let deadline = Instant::now() + Duration::from_secs(secs);
    let (mut rounds, mut tested) = (0u64, 0usize);
    while Instant::now() < deadline {
        tested += run_round(seed).await;
        seed = seed.wrapping_add(1);
        rounds += 1;
    }
    println!("parallel_executor_difffuzz_long: {rounds} rounds, {tested} txs tested, no mismatch");
}
