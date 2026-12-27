#![forbid(unsafe_code)]

//! Wave A Stage 3b — Pure-Rust `EngineType::EthrexDbPureRust` Three-Way Differential Equivalence,
//! Real OS `SIGKILL` & Failpoint Crash-Recovery, and Disk-Backed SST Archival Checkpoint Soundness.
//!
//! Checks consensus and recovery against an independent in-memory MPT:
//!   1. `pure_rust_metamorphic_equiv_vs_memory_and_compatibility_alias`:
//!      Bit-for-bit equivalence across `in-memory MPT`, `EthrexDbHybrid`, and `EthrexDbPureRust`
//!      (including `SSTORE`, `CREATE` + `CodeSlab`, `EIP-7702`, EIP-6780 `SELFDESTRUCT`,
//!      withdrawals, live multi-block reorg `A1->A2` -> `B1->B2->B3`, cold reopen,
//!      and stateless witness validation) with zero RocksDB artifacts on disk.
//!   2. `pure_rust_real_os_sigkill_and_failpoint_reorg_convergence`:
//!      Spawns real self-re-exec child OS processes (`std::env::current_exe()`) against an on-disk
//!      `EngineType::EthrexDbPureRust` datadir across real OS `SIGKILL` (`signal 9`), deterministic
//!      `BlockDataBeforeWrite` mid-commit failpoint `SIGABRT` (`signal 6`), and deterministic
//!      `ForkchoiceBeforeWrite` mid-reorg failpoint `SIGABRT` (`signal 6`), proving Two-DB
//!      reconciliation, `verify_inline_merkle_v2()`, `inspect_pure_rust_history_readonly()`, zero
//!      RocksDB files, and bit-identical convergence with an unkilled in-memory MPT reference store.
//!   3. `pure_rust_sst_archival_scale_checkpoint_and_reopen_soundness`:
//!      Crosses Stage 3a's `4,096`-entry SST flush threshold inside a live `EthrexDbPureRust`
//!      `Store`, verifying `idx-*.sst` creation, tiny `manifest.bin` (`< 16 KiB`), self-contained
//!      `create_checkpoint`, read-only `inspect_pure_rust_history_readonly` full CRC validation,
//!      and bit-identical reads on both reopened live and checkpoint stores.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::types::{
    AccountInfo, Block, BlockBody, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER,
    Genesis, GenesisAccount, Receipt, Transaction, Withdrawal,
    compute_receipts_root_and_logs_bloom, compute_transactions_root,
};
use ethrex_common::{Address, Bloom, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_guest_program::l1::validate_blocks_statelessly;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_backend_equiv::{
    CODE_FACTORY_ADDR, assert_code_and_metadata_parity, assert_ethrexdb_code_slab_attached,
    code_factory_code, deployed_child_runtime_code, encode_code_probe_call,
    sign_eip7702_authorization, sign_eip7702_tx,
};
use ethrex_soundness_parallel_equiv::{
    CREATE_DESTRUCT_ADDR, FEE_RECIPIENT, STORAGE_RW_ADDR, SWEEP_BENEFICIARY, TestAccount,
    build_test_genesis, derive_create_address, encode_storage_rw_call, encode_u256,
};
use ethrex_storage::api::tables::{BODIES, HEADERS, RECEIPTS_V2};
use ethrex_storage::failpoint::{self, CrashPoint, Trigger};
use ethrex_storage::{
    CHAIN_HISTORY_SUBDIR, EngineType, Store, StoreConfig, V2StartupReconcileOutcome,
    inspect_pure_rust_history_readonly,
};

const CHILD_SCENARIO_ENV: &str = "STAGE3B_PURE_RUST_SCENARIO";
const CHILD_DATADIR_ENV: &str = "STAGE3B_PURE_RUST_DATADIR";
const CHILD_FIXTURE_ENV: &str = "STAGE3B_PURE_RUST_FIXTURE";
const CHILD_READY_MARKER: &str = "STAGE3B_PURE_RUST_READY";

const FORK_A_FEE_RECIPIENT: Address = Address::repeat_byte(0xfa);
const WITHDRAWAL_ADDR_1: Address = Address::repeat_byte(0x91);
const WITHDRAWAL_ADDR_2: Address = Address::repeat_byte(0x92);
const ABSENT_CODE_HASH: H256 = H256::repeat_byte(0xde);

#[derive(Debug, PartialEq, Eq)]
struct PersistedSnapshot {
    block_hash: H256,
    state_root: H256,
    transactions_root: H256,
    receipts_root: H256,
    logs_bloom: Bloom,
    requests_hash: Option<H256>,
    header_gas_used: u64,
    cumulative_receipt_gas: u64,
    receipts: Vec<Receipt>,
    accounts: BTreeMap<Address, Option<AccountInfo>>,
    storage: BTreeMap<(Address, H256), Option<U256>>,
}

fn small_store_config() -> StoreConfig {
    StoreConfig {
        history_cache_size: 32 * 1024 * 1024,
        ..Default::default()
    }
}

fn assert_no_external_storage_path_overrides() {
    for var in [
        "ETHREXDB_CODE_SLAB_PATH",
        "ETHREXDB_SFLT_PATH",
        "ETHREXDB_LIDX_PATH",
    ] {
        assert!(
            std::env::var_os(var).is_none(),
            "Refusing to run Stage 3b tests with external override {var} set"
        );
    }
}

/// Asserts ZERO RocksDB artifacts exist at the root of a pure-Rust datadir, while
/// `chain_history/` exists and passes strictly read-only `inspect_pure_rust_history_readonly`.
fn assert_zero_rocksdb_and_healthy_pure_rust(label: &str, datadir: &Path) {
    for entry in std::fs::read_dir(datadir)
        .unwrap_or_else(|e| panic!("{label}: read_dir {}: {e}", datadir.display()))
    {
        let entry = entry.unwrap_or_else(|e| panic!("{label}: dir entry: {e}"));
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_rocks = name == "CURRENT"
            || name == "IDENTITY"
            || name.starts_with("MANIFEST-")
            || name.starts_with("OPTIONS-")
            || name.starts_with("LOG")
            || name.ends_with(".sst")
            || name.ends_with(".ldb")
            || name.ends_with(".log");
        assert!(
            !is_rocks,
            "{label}: unexpected RocksDB artifact '{name}' in pure-Rust datadir {}",
            datadir.display()
        );
    }
    assert!(
        datadir.join(CHAIN_HISTORY_SUBDIR).is_dir(),
        "{label}: expected {CHAIN_HISTORY_SUBDIR}/ in {}",
        datadir.display()
    );
    let health = inspect_pure_rust_history_readonly(datadir)
        .unwrap_or_else(|e| panic!("{label}: inspect_pure_rust_history_readonly failed: {e}"))
        .unwrap_or_else(|| panic!("{label}: inspect_pure_rust_history_readonly returned None"));
    assert!(
        health.full_segment_crc_verified,
        "{label}: expected full CRC verification on test datadir"
    );
}

fn build_prague_genesis() -> (Genesis, [TestAccount; 4], TestAccount) {
    let s0 = TestAccount::from_seed_byte(61);
    let s1 = TestAccount::from_seed_byte(62);
    let s2 = TestAccount::from_seed_byte(63);
    let s3 = TestAccount::from_seed_byte(64);
    let delegated = TestAccount::from_seed_byte(65);
    let mut genesis = build_test_genesis(
        "fixtures/genesis/execution-api.json",
        &[s0.clone(), s1.clone(), s2.clone()],
    );
    for acct in [&s3, &delegated] {
        genesis.alloc.insert(
            acct.address,
            GenesisAccount {
                balance: U256::from(100_000_000_000_000_000_000u128),
                nonce: 0,
                code: Bytes::new(),
                storage: BTreeMap::new(),
            },
        );
    }
    genesis.alloc.insert(
        CODE_FACTORY_ADDR,
        GenesisAccount {
            balance: U256::from(10_000_000_000_000_000u128),
            nonce: 1,
            code: code_factory_code(),
            storage: BTreeMap::new(),
        },
    );
    (genesis, [s0, s1, s2, s3], delegated)
}

fn build_block_on(
    bc: &Blockchain,
    store: &Store,
    parent: &BlockHeader,
    timestamp: u64,
    fee_recipient: Address,
    txs: Vec<Transaction>,
    withdrawals: Vec<Withdrawal>,
) -> Block {
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp,
        fee_recipient,
        random: H256::from_low_u64_be(timestamp),
        withdrawals: Some(withdrawals),
        beacon_root: Some(H256::from_low_u64_be(timestamp.wrapping_mul(31))),
        slot_number: None,
        version: 3,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let tpl = create_payload(&args, store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload: {e}"));
    bc.build_payload_with_transactions(tpl, txs)
        .unwrap_or_else(|e| panic!("build_payload_with_transactions: {e}"))
        .payload
}

async fn capture_persisted_snapshot(
    store: &Store,
    block: &Block,
    watched_accounts: &[Address],
    watched_slots: &[(Address, H256)],
) -> PersistedSnapshot {
    store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("wait_for_persistence_idle: {e}"));
    let block_num = block.header.number;
    let expected_hash = block.hash();
    assert_eq!(
        store
            .get_canonical_block_hash_sync(block_num)
            .unwrap_or_else(|e| panic!("canonical hash {block_num}: {e}")),
        Some(expected_hash),
        "canonical hash mismatch at height {block_num}"
    );
    let hash_key = expected_hash.encode_to_vec();
    let raw_header = store
        .read(HEADERS, hash_key.clone())
        .unwrap_or_else(|e| panic!("read HEADERS: {e}"))
        .unwrap_or_else(|| panic!("missing HEADERS {expected_hash:#x}"));
    let stored_header =
        BlockHeader::decode(&raw_header).unwrap_or_else(|e| panic!("decode header: {e}"));
    assert_eq!(stored_header, block.header);

    let raw_body = store
        .read(BODIES, hash_key)
        .unwrap_or_else(|e| panic!("read BODIES: {e}"))
        .unwrap_or_else(|| panic!("missing BODIES {expected_hash:#x}"));
    let stored_body = BlockBody::decode(&raw_body).unwrap_or_else(|e| panic!("decode body: {e}"));
    assert_eq!(stored_body, block.body);
    assert_eq!(
        compute_transactions_root(&stored_body.transactions, &NativeCrypto),
        stored_header.transactions_root
    );

    let receipts = store
        .get_receipts_for_block(&expected_hash)
        .await
        .unwrap_or_else(|e| panic!("get_receipts_for_block: {e}"));
    assert_eq!(receipts.len(), stored_body.transactions.len());
    let (receipts_root, logs_bloom) =
        compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto);
    assert_eq!(receipts_root, stored_header.receipts_root);
    assert_eq!(logs_bloom, stored_header.logs_bloom);
    let cumulative_receipt_gas = receipts.last().map_or(0, |r| r.cumulative_gas_used);

    let mut accounts = BTreeMap::new();
    for &addr in watched_accounts {
        let info = store
            .get_account_info(block_num, addr)
            .await
            .unwrap_or_else(|e| panic!("get_account_info {addr:#x}: {e}"));
        accounts.insert(addr, info);
    }
    let mut storage = BTreeMap::new();
    for &(addr, slot) in watched_slots {
        let val = store
            .get_storage_at(block_num, addr, slot)
            .unwrap_or_else(|e| panic!("get_storage_at {addr:#x}/{slot:#x}: {e}"));
        storage.insert((addr, slot), val);
    }
    PersistedSnapshot {
        block_hash: expected_hash,
        state_root: stored_header.state_root,
        transactions_root: stored_header.transactions_root,
        receipts_root,
        logs_bloom,
        requests_hash: stored_header.requests_hash,
        header_gas_used: stored_header.gas_used,
        cumulative_receipt_gas,
        receipts,
        accounts,
        storage,
    }
}

fn assert_ethrexdb_full_merkle_root(label: &str, store: &Store, expected_root: H256) {
    let computed_root = store
        .verify_inline_merkle_v2()
        .unwrap_or_else(|e| panic!("{label}: verify_inline_merkle_v2 error: {e}"))
        .unwrap_or_else(|| panic!("{label}: verify_inline_merkle_v2 returned None"));
    assert_eq!(
        computed_root, expected_root,
        "{label}: EthrexDB full Merkle verification root mismatch"
    );
}

fn write_blocks_fixture(path: &Path, blocks: &[Block]) {
    let mut out = Vec::new();
    let count = u32::try_from(blocks.len()).unwrap_or_else(|e| panic!("count overflow: {e}"));
    out.extend_from_slice(&count.to_le_bytes());
    for blk in blocks {
        let raw = blk.encode_to_vec();
        let len = u32::try_from(raw.len()).unwrap_or_else(|e| panic!("len overflow: {e}"));
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&raw);
    }
    std::fs::write(path, out).unwrap_or_else(|e| panic!("write fixture {}: {e}", path.display()));
}

fn read_blocks_fixture(path: &Path) -> Vec<Block> {
    let raw =
        std::fs::read(path).unwrap_or_else(|e| panic!("read fixture {}: {e}", path.display()));
    let mut pos = 0usize;
    let count = u32::from_le_bytes(
        raw[pos..pos + 4]
            .try_into()
            .unwrap_or_else(|e| panic!("count bytes: {e}")),
    ) as usize;
    pos += 4;
    let mut blocks = Vec::with_capacity(count);
    for _ in 0..count {
        let len = u32::from_le_bytes(
            raw[pos..pos + 4]
                .try_into()
                .unwrap_or_else(|e| panic!("len bytes: {e}")),
        ) as usize;
        pos += 4;
        let blk = Block::decode(&raw[pos..pos + len])
            .unwrap_or_else(|e| panic!("decode fixture block: {e}"));
        pos += len;
        blocks.push(blk);
    }
    assert_eq!(pos, raw.len());
    blocks
}

fn emit_ready_and_park_for_sigkill() -> ! {
    let mut out = std::io::stdout();
    writeln!(out, "{CHILD_READY_MARKER}").unwrap_or_else(|e| panic!("write ready marker: {e}"));
    out.flush().unwrap_or_else(|e| panic!("flush ready: {e}"));
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn spawn_child(
    scenario: &str,
    datadir: &Path,
    fixture: &Path,
    extra_env: &[(&str, &str)],
) -> Child {
    let exe = std::env::current_exe().unwrap_or_else(|e| panic!("current_exe: {e}"));
    let mut cmd = Command::new(exe);
    cmd.args([
        "--exact",
        "pure_rust_sigkill_child_dispatcher",
        "--ignored",
        "--nocapture",
    ])
    .env(CHILD_SCENARIO_ENV, scenario)
    .env(CHILD_DATADIR_ENV, datadir)
    .env(CHILD_FIXTURE_ENV, fixture)
    .env("RUST_TEST_THREADS", "1")
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.spawn()
        .unwrap_or_else(|e| panic!("spawn child {scenario}: {e}"))
}

fn spawn_and_sigkill_at_ready(scenario: &str, datadir: &Path, fixture: &Path) {
    let mut child = spawn_child(scenario, datadir, fixture, &[]);
    let mut stdout = child
        .stdout
        .take()
        .unwrap_or_else(|| panic!("child {scenario} missing stdout"));
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut buf = String::new();
        let mut chunk = [0u8; 256];
        while let Ok(n) = stdout.read(&mut chunk) {
            if n == 0 {
                break;
            }
            buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
            if buf.contains(CHILD_READY_MARKER) {
                let _ = tx.send(buf);
                return;
            }
        }
        let _ = tx.send(buf);
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    let received = rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_else(|e| panic!("child {scenario} timed out waiting for READY: {e}"));
    assert!(
        received.contains(CHILD_READY_MARKER),
        "child {scenario} exited before READY; stdout={received:?}"
    );
    child
        .kill()
        .unwrap_or_else(|e| panic!("SIGKILL child {scenario}: {e}"));
    let status: ExitStatus = child
        .wait()
        .unwrap_or_else(|e| panic!("wait child {scenario}: {e}"));
    assert_eq!(
        status.signal(),
        Some(9),
        "child {scenario} must be killed by real OS SIGKILL (signal 9), got {status:?}"
    );
}

fn spawn_and_expect_failpoint_abort(
    scenario: &str,
    datadir: &Path,
    fixture: &Path,
    expected_point: CrashPoint,
    expected_block: u64,
) {
    let report_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("report dir: {e}"));
    let report_path = report_dir.path().join("failpoint.report");
    let report_str = report_path.to_string_lossy().into_owned();
    let child = spawn_child(
        scenario,
        datadir,
        fixture,
        &[(failpoint::REPORT_ENV, &report_str)],
    );
    let out = child
        .wait_with_output()
        .unwrap_or_else(|e| panic!("wait child {scenario}: {e}"));
    assert_eq!(
        out.status.signal(),
        Some(6),
        "child {scenario} must terminate via SIGABRT (signal 6), got {:?}\nstdout={}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let report = std::fs::read_to_string(&report_path)
        .unwrap_or_else(|e| panic!("read failpoint report {scenario}: {e}"));
    let expected_point_tok = format!("point={}", expected_point.name());
    let expected_block_tok = format!("block={expected_block}");
    assert!(
        report.split_whitespace().any(|t| t == expected_point_tok)
            && report.split_whitespace().any(|t| t == expected_block_tok),
        "child {scenario} failpoint report missing {expected_point_tok} / {expected_block_tok}; got {report:?}"
    );
}

struct ForkCorpus {
    genesis: Genesis,
    genesis_header: BlockHeader,
    common: Vec<Block>, // B1..B4
    fork_a: Vec<Block>, // B5_A..B6_A
    fork_b: Vec<Block>, // B5_B..B7_B
    watched_accounts: Vec<Address>,
    watched_slots: Vec<(Address, H256)>,
    deployed_child: Address,
}

async fn build_prague_fork_corpus() -> ForkCorpus {
    let (genesis, [s0, s1, s2, s3], delegated) = build_prague_genesis();
    let chain_id = genesis.config.chain_id;
    let genesis_header = genesis.get_block().header;
    let genesis_hash = genesis_header.hash();

    let builder_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("builder dir: {e}"));
    let mut store = Store::new_with_config(
        builder_dir.path(),
        EngineType::InMemory,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open builder store: {e}"));
    store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init builder store: {e}"));
    let bc = Blockchain::default_with_store(store.clone());

    let deployed_child = derive_create_address(CODE_FACTORY_ADDR, 1);
    let mut parent = genesis_header.clone();
    let mut ts = parent.timestamp + 12;
    let mut common = Vec::new();

    // B1: deploy child via CODE_FACTORY_ADDR + SSTORE slot 1 = 100
    let b1 = build_block_on(
        &bc,
        &store,
        &parent,
        ts,
        FEE_RECIPIENT,
        vec![
            s0.sign_eip1559(
                chain_id,
                0,
                CODE_FACTORY_ADDR,
                U256::zero(),
                vec![],
                500_000,
            ),
            s1.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 1, 100),
                200_000,
            ),
        ],
        vec![Withdrawal {
            index: 1,
            validator_index: 1,
            address: WITHDRAWAL_ADDR_1,
            amount: 1_000_001,
        }],
    );
    bc.add_block_pipeline(b1.clone(), None)
        .unwrap_or_else(|e| panic!("import B1: {e}"));
    apply_fork_choice_with_deep_reorg(&bc, b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("FCU B1: {e}"));
    parent = b1.header.clone();
    common.push(b1);

    // B2: EIP-7702 authorization + probe deployed child EXTCODESIZE/EXTCODEHASH
    ts += 12;
    let auth = sign_eip7702_authorization(&delegated, chain_id, STORAGE_RW_ADDR, 0);
    let b2 = build_block_on(
        &bc,
        &store,
        &parent,
        ts,
        FEE_RECIPIENT,
        vec![
            sign_eip7702_tx(
                &s2,
                chain_id,
                0,
                delegated.address,
                U256::zero(),
                encode_storage_rw_call(0, 7, 777),
                300_000,
                vec![auth],
            ),
            s0.sign_eip1559(
                chain_id,
                1,
                CODE_FACTORY_ADDR,
                U256::zero(),
                encode_code_probe_call(deployed_child),
                200_000,
            ),
        ],
        vec![Withdrawal {
            index: 2,
            validator_index: 2,
            address: WITHDRAWAL_ADDR_2,
            amount: 1_000_002,
        }],
    );
    bc.add_block_pipeline(b2.clone(), None)
        .unwrap_or_else(|e| panic!("import B2: {e}"));
    apply_fork_choice_with_deep_reorg(&bc, b2.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("FCU B2: {e}"));
    parent = b2.header.clone();
    common.push(b2);

    // B3: CREATE + EIP-6780 SELFDESTRUCT sweep + SSTORE slot 2 = 300
    ts += 12;
    let b3 = build_block_on(
        &bc,
        &store,
        &parent,
        ts,
        FEE_RECIPIENT,
        vec![
            s3.sign_eip1559(
                chain_id,
                0,
                CREATE_DESTRUCT_ADDR,
                U256::from(10_000u64),
                encode_u256(1),
                400_000,
            ),
            s1.sign_eip1559(
                chain_id,
                1,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 2, 300),
                200_000,
            ),
        ],
        vec![Withdrawal {
            index: 3,
            validator_index: 1,
            address: WITHDRAWAL_ADDR_1,
            amount: 1_000_003,
        }],
    );
    bc.add_block_pipeline(b3.clone(), None)
        .unwrap_or_else(|e| panic!("import B3: {e}"));
    apply_fork_choice_with_deep_reorg(&bc, b3.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("FCU B3: {e}"));
    parent = b3.header.clone();
    common.push(b3);

    // B4: common anchor before fork split
    ts += 12;
    let b4 = build_block_on(
        &bc,
        &store,
        &parent,
        ts,
        FEE_RECIPIENT,
        vec![s0.sign_eip1559(
            chain_id,
            2,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 3, 400),
            200_000,
        )],
        vec![Withdrawal {
            index: 4,
            validator_index: 2,
            address: WITHDRAWAL_ADDR_2,
            amount: 1_000_004,
        }],
    );
    bc.add_block_pipeline(b4.clone(), None)
        .unwrap_or_else(|e| panic!("import B4: {e}"));
    apply_fork_choice_with_deep_reorg(&bc, b4.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("FCU B4: {e}"));
    let b4_header = b4.header.clone();
    common.push(b4);

    // Fork A: B5_A, B6_A (writes Fork A poison slot 99 = 0xaaaa and credits FORK_A_FEE_RECIPIENT)
    let mut fork_a = Vec::new();
    let mut pa = b4_header.clone();
    let mut tsa = ts;
    for step in 0u64..2 {
        tsa += 12;
        let blk = build_block_on(
            &bc,
            &store,
            &pa,
            tsa,
            FORK_A_FEE_RECIPIENT,
            vec![s1.sign_eip1559(
                chain_id,
                2 + step,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 99, 0xaaaa + step),
                200_000,
            )],
            vec![],
        );
        bc.add_block_pipeline(blk.clone(), None)
            .unwrap_or_else(|e| panic!("import Fork A step {step}: {e}"));
        apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("FCU Fork A step {step}: {e}"));
        pa = blk.header.clone();
        fork_a.push(blk);
    }

    // Rewind builder back to B4 and build winning Fork B: B5_B, B6_B, B7_B
    apply_fork_choice_with_deep_reorg(&bc, b4_header.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("rewind builder to B4: {e}"));
    let mut fork_b = Vec::new();
    let mut pb = b4_header;
    let mut tsb = ts + 1;
    for step in 0u64..3 {
        tsb += 12;
        let blk = build_block_on(
            &bc,
            &store,
            &pb,
            tsb,
            FEE_RECIPIENT,
            vec![s2.sign_eip1559(
                chain_id,
                1 + step,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 10 + step, 5000 + step),
                200_000,
            )],
            vec![Withdrawal {
                index: 10 + step,
                validator_index: 1,
                address: WITHDRAWAL_ADDR_1,
                amount: 1_000_010 + step,
            }],
        );
        bc.add_block_pipeline(blk.clone(), None)
            .unwrap_or_else(|e| panic!("import Fork B step {step}: {e}"));
        apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("FCU Fork B step {step}: {e}"));
        pb = blk.header.clone();
        fork_b.push(blk);
    }

    let watched_accounts = vec![
        s0.address,
        s1.address,
        s2.address,
        s3.address,
        delegated.address,
        STORAGE_RW_ADDR,
        CODE_FACTORY_ADDR,
        deployed_child,
        SWEEP_BENEFICIARY,
        FEE_RECIPIENT,
        FORK_A_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_1,
        WITHDRAWAL_ADDR_2,
    ];
    let watched_slots = vec![
        (STORAGE_RW_ADDR, H256::from_low_u64_be(1)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(2)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(3)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(10)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(11)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(12)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(99)),
        (delegated.address, H256::from_low_u64_be(7)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(0)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(1)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(2)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(3)),
        (CODE_FACTORY_ADDR, H256::from_low_u64_be(4)),
    ];
    ForkCorpus {
        genesis,
        genesis_header,
        common,
        fork_a,
        fork_b,
        watched_accounts,
        watched_slots,
        deployed_child,
    }
}

/// Ignored self-re-exec child dispatcher invoked by `pure_rust_real_os_sigkill_and_failpoint_reorg_convergence`.
#[ignore = "child process helper invoked by pure_rust_real_os_sigkill_and_failpoint_reorg_convergence"]
#[tokio::test]
async fn pure_rust_sigkill_child_dispatcher() {
    let scenario = std::env::var(CHILD_SCENARIO_ENV)
        .unwrap_or_else(|e| panic!("missing {CHILD_SCENARIO_ENV}: {e}"));
    let datadir = PathBuf::from(
        std::env::var(CHILD_DATADIR_ENV)
            .unwrap_or_else(|e| panic!("missing {CHILD_DATADIR_ENV}: {e}")),
    );
    let fixture = PathBuf::from(
        std::env::var(CHILD_FIXTURE_ENV)
            .unwrap_or_else(|e| panic!("missing {CHILD_FIXTURE_ENV}: {e}")),
    );
    let (genesis, _, _) = build_prague_genesis();
    let genesis_hash = genesis.get_block().hash();
    let blocks = read_blocks_fixture(&fixture);

    let mut store =
        Store::new_with_config(&datadir, EngineType::EthrexDbPureRust, small_store_config())
            .unwrap_or_else(|e| panic!("child {scenario} open EthrexDbPureRust: {e}"));
    store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("child {scenario} init: {e}"));
    let bc = Blockchain::default_with_store(store.clone());

    match scenario.as_str() {
        "journal-replay" => {
            let path = datadir.join("ethrexdb.journal");
            let pending = store
                .attach_l2_journal(&path, false)
                .expect("open for replay");
            assert_eq!(pending, blocks[..1]);
            bc.add_block_pipeline(pending[0].clone(), None)
                .expect("execute replay");
            assert_eq!(
                store.inline_merkle_v2_head_block().expect("native head").1,
                pending[0].hash()
            );
            emit_ready_and_park_for_sigkill()
        }
        "journal" => {
            let path = datadir.join("ethrexdb.journal");
            assert!(
                store
                    .attach_l2_journal(&path, true)
                    .expect("create block journal")
                    .is_empty()
            );
            let block = &blocks[0];
            bc.add_block_pipeline(block.clone(), None)
                .expect("execute before publication");
            store
                .append_l2_journal(&block.header, &block.encode_to_vec())
                .expect("sync journal");
            emit_ready_and_park_for_sigkill()
        }

        "cycle1_sigkill_b4_ckpt_b2" => {
            // blocks[0..4] = B1..B4; checkpoint durable EthrexDB head at B2 while
            // pure-Rust history advances to B4, then park for real OS SIGKILL!
            for blk in &blocks[0..4] {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("child cycle1 B{}: {e}", blk.header.number));
                apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                    .await
                    .unwrap_or_else(|e| panic!("child cycle1 FCU B{}: {e}", blk.header.number));
                if blk.header.number == 2 {
                    store
                        .checkpoint_inline_merkle_v2_through(blk.hash())
                        .unwrap_or_else(|e| panic!("child cycle1 checkpoint B2: {e}"));
                }
            }
            store
                .wait_for_persistence_idle()
                .await
                .unwrap_or_else(|e| panic!("child cycle1 idle: {e}"));
            store
                .sync_wal()
                .unwrap_or_else(|e| panic!("child cycle1 sync_wal: {e}"));
            emit_ready_and_park_for_sigkill();
        }
        "cycle2_failpoint_mid_commit_b5_a" => {
            // Reconcile from B2, replay B3..B4 (checkpoint B4), then arm failpoint on B5_A write!
            let _ = store
                .reconcile_v2_head_on_startup(true)
                .unwrap_or_else(|e| panic!("child cycle2 reconcile: {e}"));
            for blk in &blocks[2..4] {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("child cycle2 B{}: {e}", blk.header.number));
                apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                    .await
                    .unwrap_or_else(|e| panic!("child cycle2 FCU B{}: {e}", blk.header.number));
            }
            store
                .checkpoint_inline_merkle_v2_through(blocks[3].hash())
                .unwrap_or_else(|e| panic!("child cycle2 checkpoint B4: {e}"));
            store
                .wait_for_persistence_idle()
                .await
                .unwrap_or_else(|e| panic!("child cycle2 idle: {e}"));
            failpoint::arm(CrashPoint::BlockDataBeforeWrite, Trigger::AtBlock(5), None);
            let _ = bc.add_block_pipeline(blocks[4].clone(), None);
            panic!("child cycle2 expected SIGABRT from BlockDataBeforeWrite failpoint");
        }
        "cycle3_failpoint_mid_reorg_a_to_b" => {
            // Import & set Fork A (blocks[4..6]) canonical, import Fork B (blocks[6..9]),
            // then trigger ForkchoiceBeforeWrite abort while reorging A -> B!
            let _ = store
                .reconcile_v2_head_on_startup(true)
                .unwrap_or_else(|e| panic!("child cycle3 reconcile: {e}"));
            for blk in &blocks[4..6] {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("child cycle3 Fork A B{}: {e}", blk.header.number));
                apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                    .await
                    .unwrap_or_else(|e| panic!("child cycle3 FCU A: {e}"));
            }
            for blk in &blocks[6..9] {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("child cycle3 Fork B B{}: {e}", blk.header.number));
            }
            store
                .wait_for_persistence_idle()
                .await
                .unwrap_or_else(|e| panic!("child cycle3 idle: {e}"));
            failpoint::arm(CrashPoint::ForkchoiceBeforeWrite, Trigger::AtBlock(7), None);
            let _ = apply_fork_choice_with_deep_reorg(
                &bc,
                blocks[8].hash(),
                blocks[3].hash(),
                blocks[3].hash(),
            )
            .await;
            panic!("child cycle3 expected SIGABRT from ForkchoiceBeforeWrite failpoint");
        }
        other => panic!("unknown stage3b child scenario: {other}"),
    }
}

/// Test 1 (Stage 3b): Bit-for-bit three-way differential equivalence across `in-memory MPT`,
/// `EthrexDbHybrid`, and `EthrexDbPureRust` (Prague + reorg + CodeSlab + cold reopen +
/// stateless witness validation) with zero RocksDB files in the pure-Rust datadir.
#[tokio::test]
async fn pure_rust_metamorphic_equiv_vs_memory_and_compatibility_alias() {
    assert_no_external_storage_path_overrides();
    let corpus = build_prague_fork_corpus().await;
    let genesis_hash = corpus.genesis_header.hash();

    let run_backend = |engine: EngineType, dir: &Path| {
        let genesis = corpus.genesis.clone();
        let common = corpus.common.clone();
        let fork_a = corpus.fork_a.clone();
        let fork_b = corpus.fork_b.clone();
        let watched_accounts = corpus.watched_accounts.clone();
        let watched_slots = corpus.watched_slots.clone();
        let dir_buf = dir.to_path_buf();
        async move {
            let mut store = Store::new_with_config(&dir_buf, engine, small_store_config())
                .unwrap_or_else(|e| panic!("open {engine:?}: {e}"));
            store
                .add_initial_state(genesis)
                .await
                .unwrap_or_else(|e| panic!("init {engine:?}: {e}"));
            let bc = Blockchain::default_with_store(store.clone());

            for blk in &common {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("{engine:?} import B{}: {e}", blk.header.number));
                apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                    .await
                    .unwrap_or_else(|e| panic!("{engine:?} FCU B{}: {e}", blk.header.number));
            }
            for blk in &fork_a {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("{engine:?} import A{}: {e}", blk.header.number));
                apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                    .await
                    .unwrap_or_else(|e| panic!("{engine:?} FCU A{}: {e}", blk.header.number));
            }
            for blk in &fork_b {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("{engine:?} import B{}: {e}", blk.header.number));
            }
            let tip = fork_b.last().expect("fork_b non-empty");
            apply_fork_choice_with_deep_reorg(&bc, tip.hash(), common[3].hash(), common[3].hash())
                .await
                .unwrap_or_else(|e| panic!("{engine:?} reorg FCU A->B: {e}"));
            let snap =
                capture_persisted_snapshot(&store, tip, &watched_accounts, &watched_slots).await;
            (store, snap)
        }
    };

    let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt dir: {e}"));
    let hybrid_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("hybrid dir: {e}"));
    let pure_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("pure dir: {e}"));

    let (serial_mpt_store, serial_mpt_snap) =
        run_backend(EngineType::InMemory, serial_mpt_dir.path()).await;
    let (_hybrid_store, hybrid_snap) =
        run_backend(EngineType::EthrexDbHybrid, hybrid_dir.path()).await;
    let (pure_store, pure_snap) = run_backend(EngineType::EthrexDbPureRust, pure_dir.path()).await;

    assert_eq!(
        serial_mpt_snap, hybrid_snap,
        "in-memory MPT != EthrexDbHybrid at B7_B"
    );
    assert_eq!(
        serial_mpt_snap, pure_snap,
        "in-memory MPT != EthrexDbPureRust at B7_B after multi-block reorg"
    );
    assert_eq!(
        pure_snap.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(99))],
        None,
        "Fork A poison slot 99 must be absent after reorg to Fork B"
    );
    assert_eq!(
        pure_snap.accounts[&FORK_A_FEE_RECIPIENT], None,
        "FORK_A_FEE_RECIPIENT must be absent after reorg to Fork B"
    );
    assert_ethrexdb_code_slab_attached("pure-rust default CodeSlab", pure_dir.path(), &pure_store);
    let child_code = deployed_child_runtime_code();
    let child_code_hash = ethrex_common::utils::keccak(&child_code);
    let factory_code = code_factory_code();
    let factory_hash = ethrex_common::utils::keccak(&factory_code);
    assert_code_and_metadata_parity(
        "in-memory MPT vs EthrexDbPureRust CodeSlab",
        &serial_mpt_store,
        &pure_store,
        &[
            ("deployed_child", child_code_hash, &child_code),
            ("code_factory", factory_hash, &factory_code),
        ],
        &[ABSENT_CODE_HASH],
    );
    assert_eq!(
        pure_snap.accounts[&corpus.deployed_child]
            .as_ref()
            .map(|a| a.code_hash),
        Some(child_code_hash)
    );
    assert_ne!(child_code_hash, *EMPTY_KECCAK_HASH);

    // Stateless witness validation directly from EthrexDbPureRust!
    let bc_pure = Blockchain::default_with_store(pure_store.clone());
    let witness_blocks = vec![corpus.fork_b[0].clone()];
    let witness = bc_pure
        .generate_witness_for_blocks(&witness_blocks)
        .await
        .unwrap_or_else(|e| panic!("generate_witness_for_blocks on EthrexDbPureRust: {e}"));
    validate_blocks_statelessly(&witness_blocks, witness, Arc::new(NativeCrypto))
        .unwrap_or_else(|e| panic!("validate_blocks_statelessly on EthrexDbPureRust: {e}"));

    // Checkpoint durable EthrexDB state through B7_B, clean shutdown, cold reopen, full Merkle
    // verification, and zero RocksDB artifact audit!
    let tip = corpus.fork_b.last().expect("fork_b");
    pure_store
        .checkpoint_inline_merkle_v2_through(tip.hash())
        .unwrap_or_else(|e| panic!("checkpoint B7_B before shutdown: {e}"));
    pure_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown: {e}"));
    drop(bc_pure);
    drop(pure_store);
    assert_zero_rocksdb_and_healthy_pure_rust("pure-rust after shutdown", pure_dir.path());

    let mut reopened = Store::new_with_config(
        pure_dir.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("cold reopen EthrexDbPureRust: {e}"));
    reopened
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("cold reopen init: {e}"));
    assert_ethrexdb_full_merkle_root("cold reopen B7_B", &reopened, tip.header.state_root);
    let reopened_snap = capture_persisted_snapshot(
        &reopened,
        tip,
        &corpus.watched_accounts,
        &corpus.watched_slots,
    )
    .await;
    assert_eq!(
        reopened_snap, serial_mpt_snap,
        "cold reopen diverged from in-memory MPT"
    );
}

/// Test 2 (Stage 3b): Real OS `SIGKILL` (`signal 9`) + deterministic `BlockDataBeforeWrite`
/// & `ForkchoiceBeforeWrite` failpoint `SIGABRT` (`signal 6`) crash-recovery storm on a real
/// on-disk `EngineType::EthrexDbPureRust` datadir, proving zero RocksDB files, clean Two-DB
/// reconciliation, and bit-identical convergence with an unkilled `in-memory MPT` reference store.
#[tokio::test]
async fn pure_rust_real_os_sigkill_and_failpoint_reorg_convergence() {
    assert_no_external_storage_path_overrides();
    let corpus = build_prague_fork_corpus().await;
    let genesis_hash = corpus.genesis_header.hash();

    // Unkilled in-memory MPT reference running common B1..B4 + winning Fork B (B5_B..B7_B).
    let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt dir: {e}"));
    let mut serial_mpt_store = Store::new_with_config(
        serial_mpt_dir.path(),
        EngineType::InMemory,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open in-memory MPT: {e}"));
    serial_mpt_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init in-memory MPT: {e}"));
    let serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone());
    for blk in corpus.common.iter().chain(corpus.fork_b.iter()) {
        serial_mpt_bc
            .add_block_pipeline(blk.clone(), None)
            .unwrap_or_else(|e| panic!("serial_mpt B{}: {e}", blk.header.number));
        apply_fork_choice_with_deep_reorg(&serial_mpt_bc, blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("serial_mpt FCU B{}: {e}", blk.header.number));
    }
    let tip_b = corpus.fork_b.last().expect("fork_b");
    let serial_mpt_tip = capture_persisted_snapshot(
        &serial_mpt_store,
        tip_b,
        &corpus.watched_accounts,
        &corpus.watched_slots,
    )
    .await;

    // Bundle: [0..4]=common B1..B4, [4..6]=Fork A, [6..9]=Fork B.
    let mut all_blocks = Vec::new();
    all_blocks.extend(corpus.common.iter().cloned());
    all_blocks.extend(corpus.fork_a.iter().cloned());
    all_blocks.extend(corpus.fork_b.iter().cloned());
    let fixture_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("fixture dir: {e}"));
    let fixture_path = fixture_dir.path().join("stage3b_fork_corpus.rlp");
    write_blocks_fixture(&fixture_path, &all_blocks);

    let pure_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("pure dir: {e}"));

    // Cycle 1: Real OS SIGKILL at B4 with durable checkpoint at B2.
    spawn_and_sigkill_at_ready("cycle1_sigkill_b4_ckpt_b2", pure_dir.path(), &fixture_path);
    assert_zero_rocksdb_and_healthy_pure_rust("after cycle1 SIGKILL", pure_dir.path());
    {
        let mut store = Store::new_with_config(
            pure_dir.path(),
            EngineType::EthrexDbPureRust,
            small_store_config(),
        )
        .unwrap_or_else(|e| panic!("cycle1 reopen: {e}"));
        store
            .add_initial_state(corpus.genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("cycle1 init: {e}"));
        assert_eq!(
            store.inline_merkle_v2_durable_head_block(),
            Some((
                2,
                corpus.common[1].hash(),
                corpus.common[1].header.state_root
            )),
            "cycle1 EthrexDB durable head must be B2"
        );
        assert_ethrexdb_full_merkle_root("cycle1 B2", &store, corpus.common[1].header.state_root);
        assert_eq!(
            store
                .reconcile_v2_head_on_startup(false)
                .unwrap_or_else(|e| panic!("cycle1 reconcile(false): {e}")),
            V2StartupReconcileOutcome::ReplayableLag {
                durable_number: 2,
                rocks_latest: 4,
            }
        );
    }

    // Cycle 2: Deterministic BlockDataBeforeWrite mid-commit failpoint abort on B5_A.
    spawn_and_expect_failpoint_abort(
        "cycle2_failpoint_mid_commit_b5_a",
        pure_dir.path(),
        &fixture_path,
        CrashPoint::BlockDataBeforeWrite,
        5,
    );
    assert_zero_rocksdb_and_healthy_pure_rust("after cycle2 failpoint", pure_dir.path());

    // Cycle 3: Deterministic ForkchoiceBeforeWrite mid-reorg failpoint abort (Fork A -> Fork B).
    spawn_and_expect_failpoint_abort(
        "cycle3_failpoint_mid_reorg_a_to_b",
        pure_dir.path(),
        &fixture_path,
        CrashPoint::ForkchoiceBeforeWrite,
        7,
    );
    assert_zero_rocksdb_and_healthy_pure_rust("after cycle3 reorg failpoint", pure_dir.path());

    // Final recovery: reopen EthrexDbPureRust, reconcile back to durable anchor B4, replay
    // winning Fork B (B5_B..B7_B), and verify 100% bit-identical convergence with in-memory MPT!
    let mut final_store = Store::new_with_config(
        pure_dir.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("final reopen: {e}"));
    final_store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("final init: {e}"));
    let _ = final_store
        .reconcile_v2_head_on_startup(true)
        .unwrap_or_else(|e| panic!("final reconcile: {e}"));
    assert_ethrexdb_full_merkle_root(
        "post-cycle3 anchor B4",
        &final_store,
        corpus.common[3].header.state_root,
    );
    let final_bc = Blockchain::default_with_store(final_store.clone());
    for blk in &corpus.fork_b {
        final_bc
            .add_block_pipeline(blk.clone(), None)
            .unwrap_or_else(|e| panic!("final Fork B B{}: {e}", blk.header.number));
    }
    apply_fork_choice_with_deep_reorg(
        &final_bc,
        tip_b.hash(),
        corpus.common[3].hash(),
        corpus.common[3].hash(),
    )
    .await
    .unwrap_or_else(|e| panic!("final FCU Fork B: {e}"));
    final_store
        .checkpoint_inline_merkle_v2_through(tip_b.hash())
        .unwrap_or_else(|e| panic!("final checkpoint B7_B: {e}"));
    assert_ethrexdb_full_merkle_root("final B7_B", &final_store, tip_b.header.state_root);
    let final_snap = capture_persisted_snapshot(
        &final_store,
        tip_b,
        &corpus.watched_accounts,
        &corpus.watched_slots,
    )
    .await;
    assert_eq!(
        final_snap, serial_mpt_tip,
        "post-SIGKILL/failpoint EthrexDbPureRust must converge bit-identically with in-memory MPT"
    );
    assert_eq!(
        final_snap.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(99))],
        None,
        "Fork A poison must not survive crash-reorg recovery"
    );
    final_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("final shutdown: {e}"));
    drop(final_bc);
    drop(final_store);
    assert_zero_rocksdb_and_healthy_pure_rust("final post-shutdown", pure_dir.path());
}

/// Test 3 (Stage 3b): Exercises Stage 3a disk-backed immutable SST flushing & compaction
/// (`> 4,096` entries -> `idx-*.sst`) inside a live `EngineType::EthrexDbPureRust` `Store`,
/// verifying tiny `manifest.bin` (`< 16 KiB`), self-contained `create_checkpoint`, read-only
/// `inspect_pure_rust_history_readonly` full CRC validation, and bit-identical reads on BOTH
/// reopened live and checkpoint stores with zero RocksDB artifacts.
#[tokio::test]
async fn pure_rust_sst_archival_scale_checkpoint_and_reopen_soundness() {
    assert_no_external_storage_path_overrides();
    let corpus = build_prague_fork_corpus().await;
    let genesis_hash = corpus.genesis_header.hash();

    let live_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("live dir: {e}"));
    let ckpt_parent = tempfile::tempdir().unwrap_or_else(|e| panic!("ckpt parent: {e}"));
    let ckpt_dir = ckpt_parent.path().join("pure_rust_sst_ckpt");

    let mut store = Store::new_with_config(
        live_dir.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open EthrexDbPureRust: {e}"));
    store
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init: {e}"));
    let bc = Blockchain::default_with_store(store.clone());

    for blk in &corpus.common[0..2] {
        bc.add_block_pipeline(blk.clone(), None)
            .unwrap_or_else(|e| panic!("import B{}: {e}", blk.header.number));
        apply_fork_choice_with_deep_reorg(&bc, blk.hash(), blk.hash(), blk.hash())
            .await
            .unwrap_or_else(|e| panic!("FCU B{}: {e}", blk.header.number));
    }

    // Write 5,000 archival receipt entries (> DEFAULT_SST_FLUSH_THRESHOLD_ENTRIES = 4,096) in
    // one batch to force Stage 3a SST flushing (`idx-*.sst`) on a real `Store`!
    let total_entries = 5_000u32;
    let mut batch_ops: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(total_entries as usize);
    for i in 0..total_entries {
        let mut key = vec![0xAAu8; 40];
        key[36..40].copy_from_slice(&i.to_be_bytes());
        let val = if i % 2 == 0 {
            format!("inline-receipt-{i:05}").into_bytes()
        } else {
            // Cold segment value (> 64 B)
            vec![(i % 251) as u8; 192]
        };
        batch_ops.push((key, val));
    }
    store
        .write_batch(RECEIPTS_V2, batch_ops)
        .unwrap_or_else(|e| panic!("write_batch 5k receipts: {e}"));
    store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("wait_for_persistence_idle: {e}"));
    store
        .create_checkpoint(&ckpt_dir)
        .unwrap_or_else(|e| panic!("create_checkpoint: {e}"));
    store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("shutdown: {e}"));
    drop(bc);
    drop(store);

    // Inspect BOTH live and checkpoint datadirs strictly read-only!
    for (label, path) in [
        ("live SST datadir", live_dir.path()),
        ("SST checkpoint", ckpt_dir.as_path()),
    ] {
        assert_zero_rocksdb_and_healthy_pure_rust(label, path);
        let health = inspect_pure_rust_history_readonly(path)
            .unwrap_or_else(|e| panic!("{label}: doctor failed: {e}"))
            .unwrap_or_else(|| panic!("{label}: doctor None"));
        assert!(
            health.sst_count > 0 && health.sst_bytes > 0,
            "{label}: expected flushed Stage 3a idx-*.sst files, got sst_count={}, sst_bytes={}",
            health.sst_count,
            health.sst_bytes
        );
        assert!(
            health.manifest_bytes < 16 * 1024,
            "{label}: expected compact SST-backed manifest.bin < 16 KiB, got {} B",
            health.manifest_bytes
        );
    }

    // Reopen BOTH live and checkpoint Stores and verify full Merkle root + spot-checked SST keys!
    let b2 = &corpus.common[1];
    let mut live_reopened = Store::new_with_config(
        live_dir.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("reopen live: {e}"));
    live_reopened
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init live: {e}"));
    let mut ckpt_reopened = Store::new_with_config(
        &ckpt_dir,
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("reopen ckpt: {e}"));
    ckpt_reopened
        .add_initial_state(corpus.genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init ckpt: {e}"));

    assert_ethrexdb_full_merkle_root("live SST reopen B2", &live_reopened, b2.header.state_root);
    assert_ethrexdb_full_merkle_root("ckpt SST reopen B2", &ckpt_reopened, b2.header.state_root);
    assert_eq!(
        live_reopened
            .get_canonical_block_hash_sync(0)
            .unwrap_or_else(|e| panic!("live genesis hash: {e}")),
        Some(genesis_hash)
    );
    assert_eq!(
        ckpt_reopened
            .get_canonical_block_hash_sync(0)
            .unwrap_or_else(|e| panic!("ckpt genesis hash: {e}")),
        Some(genesis_hash)
    );
    for i in (0..total_entries).step_by(41) {
        let mut key = vec![0xAAu8; 40];
        key[36..40].copy_from_slice(&i.to_be_bytes());
        let expected = if i % 2 == 0 {
            format!("inline-receipt-{i:05}").into_bytes()
        } else {
            vec![(i % 251) as u8; 192]
        };
        let live_val = live_reopened
            .read(RECEIPTS_V2, key.clone())
            .unwrap_or_else(|e| panic!("live read {i}: {e}"));
        let ckpt_val = ckpt_reopened
            .read(RECEIPTS_V2, key)
            .unwrap_or_else(|e| panic!("ckpt read {i}: {e}"));
        assert_eq!(live_val.as_deref(), Some(expected.as_slice()));
        assert_eq!(ckpt_val.as_deref(), Some(expected.as_slice()));
    }
}

/// Kill between journal sync and fork choice, then recover the exact block from the WAL.
#[tokio::test]
async fn journal_sigkill_before_publication_replays_once() {
    let corpus = build_prague_fork_corpus().await;
    let dir = tempfile::tempdir().expect("create crash directory");
    let fixture = dir.path().join("fixture");
    write_blocks_fixture(&fixture, &corpus.common);
    for boundary in ["journal", "journal-replay", "journal-replay"] {
        spawn_and_sigkill_at_ready(boundary, dir.path(), &fixture);
        eprintln!("observed SIGKILL boundary {boundary}");
    }
    let mut store = Store::new_with_config(
        dir.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .expect("open crashed store");
    store
        .add_initial_state(corpus.genesis)
        .await
        .expect("restore genesis");
    let path = dir.path().join("ethrexdb.journal");
    let pending = store
        .attach_l2_journal(&path, false)
        .expect("reopen journal");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].encode_to_vec(), corpus.common[0].encode_to_vec());
    let bc = Blockchain::default_with_store(store.clone());
    let hash = pending[0].hash();
    bc.add_block_pipeline(pending[0].clone(), None)
        .expect("replay journal block");
    let genesis = corpus.genesis_header.hash();
    apply_fork_choice_with_deep_reorg(&bc, hash, genesis, genesis)
        .await
        .expect("publish replay");
    store
        .checkpoint_inline_merkle_v2_through(hash)
        .expect("seal replay");
    drop(bc);
    store.shutdown().await.expect("close recovered store");
    drop(store);
    let db = Store::new_with_config(
        dir.path(),
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .expect("reopen checkpoint");
    assert!(
        db.attach_l2_journal(&path, false)
            .expect("check replay suffix")
            .is_empty()
    );
}
