#![forbid(unsafe_code)]

//! `P0.G4` — Real Hybrid OS-Process `SIGKILL` & Failpoint Crash-Recovery, Sidecar-Corruption &
//! Invalid-Block Rejection Parity Suite (`EthrexDbHybrid` + `in-memory MPT`).
//!
//! Spawns real self-re-exec child OS processes (`std::env::current_exe()`) against real on-disk
//! `EngineType::EthrexDbPureRust` (`ethrexdb.dat` + in-memory MPT + `ethrexdb.code` + `.lidx` + `.sflt`)
//! datadirs for 3 OS-process crash tests terminated with real OS `SIGKILL` (`Child::kill()`,
//! verified via `status.signal() == Some(9)`, zero `unsafe`) AND deterministic
//! `ethrex_storage::failpoint` mid-write / mid-FCU crashes (`SIGABRT`, `status.signal() == Some(6)`,
//! verified via exact-token `ETHREX_FAILPOINT_REPORT`), plus 1 in-process full-block invalid-block
//! parity test:
//!   1. Repeated `SIGKILL` pre-checkpoint & deterministic `BlockDataBeforeWrite` mid-commit
//!      kill-restart storm (3 kill/restart cycles across `B1..B12` on the same datadir): inspects
//!      pre-anchoring chain history durability (`read_flushed_upto_opt() == Some(9)`, `B9` present,
//!      interrupted `B10` absent), verifies Two-DB head reconciliation (`ReplayableLag` + `Rewound`),
//!      `verify_inline_merkle_v2()`, full `0..=12` header/body/hash-index verification (including
//!      genesis body), post-shutdown cold-reopen `ReplayableLag` replay, and bit-identical
//!      convergence at `B12`.
//!   2. Real `SIGKILL` staged-branch AND deterministic in-progress canonical `A -> B` FCU reorg
//!      crashes (`ForkchoiceBeforeWrite` on Prague & Amsterdam + `ForkchoiceAfterWrite` on Prague)
//!      across BOTH Prague (`C1 -> A2..A4` -> `C1 -> B2..B5`, with `SSTORE`, `CREATE2` + EIP-6780
//!      `SELFDESTRUCT`, `EIP-7702`, withdrawals) AND Amsterdam (`C1 -> A2..A3` -> `C1 -> B2..B4`,
//!      with persisted BALs on both stores), asserting complete pre-rewind canonical fork identity,
//!      both Fork A poison positive controls (`slot 99` & `FORK_A_FEE_RECIPIENT`) pre-crash &
//!      absence post-reorg, recovered `C1` Merkle root, and bit-identical convergence.
//!   3. Real `AutoSfltCoordinator` positive control (via `Store::from_backend_for_test` over
//!      `EthrexDbHybridBackend` for direct accelerator-stats inspection): attaches Ribbon filter
//!      after 32 live commits, persists bound `ethrexdb.dat.sflt` on `shutdown()`/`flush_for_shutdown()`,
//!      reloads with `storage_filter_stats().is_some()` & `leaf_directory_stats().is_some()`, tests
//!      same-generation B34 in-place 1-bit payload flip -> fail-closed detachment + clean restore
//!      re-attachment, real OS `SIGKILL` advancing durable head to B36, stale-generation B34 `.sflt`
//!      rejection against B36, truncated `.lidx` -> rebuild & same-generation B36 cold-reopen reuse
//!      (unchanged bytes & `(ino, mtime)`), `ethrexdb.dat.sflt.tmp` orphan cleanup, and B40 parity.
//!   4. In-process full-block invalid-block rejection parity across `EthrexDbHybrid` & `in-memory MPT`
//!      (start of `P0.G5`): 7 consensus-invalid mutations (`state_root`, `receipts_root`, `gas_used`,
//!      `logs_bloom`, invalid tx nonce, invalid tx signature, corrupted Amsterdam
//!      `block_access_list_hash`) with per-mutation isolation checks (canonical tip, hybrid live
//!      speculative head, rejected-block artifacts, B1 state) + valid sibling acceptance.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::{ChainError, InvalidBlockError};
use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_common::types::block_access_list::BlockAccessList;
use ethrex_common::types::{
    AccountInfo, Block, BlockBody, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER,
    Genesis, GenesisAccount, Receipt, Transaction, Withdrawal,
    compute_receipts_root_and_logs_bloom, compute_transactions_root,
};
use ethrex_common::{Address, Bloom, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_backend_equiv::{
    CODE_FACTORY_ADDR, assert_code_and_metadata_parity, assert_ethrexdb_code_slab_attached,
    code_factory_code, deployed_child_runtime_code, encode_code_probe_call,
    sign_eip7702_authorization, sign_eip7702_tx,
};
use ethrex_soundness_parallel_equiv::{
    CREATE_DESTRUCT_ADDR, FEE_RECIPIENT, NESTED_CALLER_ADDR, PREEXISTING_DESTRUCT_ADDR,
    STORAGE_RW_ADDR, SWEEP_BENEFICIARY, TRANSIENT_BOX_ADDR, TestAccount, build_test_genesis,
    derive_create_address, encode_storage_rw_call, encode_u256, sweep_selfdestruct_bytecode,
};
use ethrex_storage::api::tables::{BODIES, CANONICAL_BLOCK_HASHES, HEADERS};
use ethrex_storage::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
use ethrex_storage::failpoint::{self, CrashPoint, Trigger};
use ethrex_storage::{
    ETHREXDB_STATE_FILENAME, EngineType, Store, StoreConfig, V2StartupReconcileOutcome,
};
use ethrex_vm::EvmError;

const CHILD_SCENARIO_ENV: &str = "P0G4_CHILD_SCENARIO";
const CHILD_DATADIR_ENV: &str = "P0G4_CHILD_DATADIR";
const CHILD_FIXTURE_ENV: &str = "P0G4_CHILD_FIXTURE";
const CHILD_READY_MARKER: &str = "P0G4_CHILD_READY";

const CREATE2_DESTRUCT_ADDR: Address = Address::repeat_byte(0x7a);
const FORK_A_FEE_RECIPIENT: Address = Address::repeat_byte(0xfa);
const WITHDRAWAL_ADDR_1: Address = Address::repeat_byte(0x96);
const WITHDRAWAL_ADDR_2: Address = Address::repeat_byte(0x97);
const ABSENT_CODE_HASH: H256 = H256::repeat_byte(0xee);
const GWEI: u128 = 1_000_000_000;

fn absent_storage_slot_1() -> H256 {
    H256::from_low_u64_be(0x9999)
}

fn absent_storage_slot_2() -> H256 {
    H256::from_low_u64_be(0xaaaa)
}

/// Fail closed before opening any store if the caller's environment sets external writable
/// sidecar/slab/directory path overrides or disables `.lidx`.
fn assert_no_external_storage_path_overrides() {
    for var in [
        "ETHREXDB_CODE_SLAB_PATH",
        "ETHREXDB_SFLT_PATH",
        "ETHREXDB_LIDX_PATH",
    ] {
        assert!(
            std::env::var_os(var).is_none(),
            "Refusing to run P0.G4 tests with external override {var} set; unset it or run via `make -C soundness backend-equiv`"
        );
    }
    if let Ok(val) = std::env::var("ETHREXDB_LIDX") {
        let lower = val.trim().to_ascii_lowercase();
        assert!(
            !matches!(lower.as_str(), "0" | "false" | "no" | "off"),
            "Refusing to run P0.G4 tests with ETHREXDB_LIDX={val:?} disabling .lidx attachment"
        );
    }
}

/// Contract deploying `sweep_selfdestruct_bytecode()` via `CREATE2` with salt from calldata[0..32]
/// (exercising real `CREATE2` + EIP-6780 same-tx `SELFDESTRUCT` during reorgs & crashes).
fn create2_and_selfdestruct_code() -> Bytes {
    let init = sweep_selfdestruct_bytecode();
    let mut padded = [0u8; 32];
    padded[..init.len()].copy_from_slice(&init);
    let mut code = Vec::with_capacity(64);
    // PUSH32 <padded initcode>; PUSH1 0; MSTORE
    code.push(0x7f);
    code.extend_from_slice(&padded);
    code.extend_from_slice(&[0x60, 0x00, 0x52]);
    // PUSH1 0; CALLDATALOAD (salt); PUSH1 <len>; PUSH1 0; CALLVALUE; CREATE2; POP; STOP
    code.extend_from_slice(&[
        0x60,
        0x00,
        0x35,
        0x60,
        u8::try_from(init.len()).unwrap_or_else(|e| panic!("init len overflow: {e}")),
        0x60,
        0x00,
        0x34,
        0xf5,
        0x50,
        0x00,
    ]);
    Bytes::from(code)
}

fn derive_create2_address(deployer: Address, salt: H256, init_code: &[u8]) -> Address {
    let init_hash = ethrex_common::utils::keccak(init_code);
    let mut preimage = [0u8; 1 + 20 + 32 + 32];
    preimage[0] = 0xff;
    preimage[1..21].copy_from_slice(deployer.as_bytes());
    preimage[21..53].copy_from_slice(salt.as_bytes());
    preimage[53..85].copy_from_slice(init_hash.as_bytes());
    let digest = ethrex_common::utils::keccak(preimage);
    Address::from_slice(&digest.as_bytes()[12..32])
}

fn eip7702_designator(target: Address) -> Vec<u8> {
    let mut out = Vec::with_capacity(23);
    out.extend_from_slice(&[0xef, 0x01, 0x00]);
    out.extend_from_slice(target.as_bytes());
    out
}

#[derive(Debug, PartialEq, Eq)]
struct PersistedSnapshot {
    block_hash: H256,
    state_root: H256,
    transactions_root: H256,
    receipts_root: H256,
    logs_bloom: Bloom,
    requests_hash: Option<H256>,
    block_access_list_hash: Option<H256>,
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

/// Opens a real on-disk `EthrexDbHybridBackend` wrapped in `Store` so tests can inspect
/// `storage_filter_stats()` and `leaf_directory_stats()` directly without touching production code.
fn open_hybrid_with_backend(datadir: &Path) -> (Arc<EthrexDbHybridBackend>, Store) {
    let backend = Arc::new(
        EthrexDbHybridBackend::open(datadir, 32 * 1024 * 1024)
            .unwrap_or_else(|e| panic!("open EthrexDbHybridBackend {}: {e}", datadir.display())),
    );
    let store = Store::from_backend_for_test(backend.clone(), datadir)
        .unwrap_or_else(|e| panic!("Store::from_backend_for_test {}: {e}", datadir.display()));
    (backend, store)
}

fn build_prague_genesis() -> (Genesis, [TestAccount; 4], TestAccount) {
    let s0 = TestAccount::from_seed_byte(31);
    let s1 = TestAccount::from_seed_byte(32);
    let s2 = TestAccount::from_seed_byte(33);
    let s3 = TestAccount::from_seed_byte(34);
    let delegated = TestAccount::from_seed_byte(35);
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
    genesis.alloc.insert(
        CREATE2_DESTRUCT_ADDR,
        GenesisAccount {
            balance: U256::from(10_000_000_000_000_000u128),
            nonce: 1,
            code: create2_and_selfdestruct_code(),
            storage: BTreeMap::new(),
        },
    );
    (genesis, [s0, s1, s2, s3], delegated)
}

fn build_amsterdam_genesis() -> (Genesis, [TestAccount; 3]) {
    let a0 = TestAccount::from_seed_byte(41);
    let a1 = TestAccount::from_seed_byte(42);
    let a2 = TestAccount::from_seed_byte(43);
    let genesis = build_test_genesis(
        "fixtures/genesis/l1-bal.json",
        &[a0.clone(), a1.clone(), a2.clone()],
    );
    (genesis, [a0, a1, a2])
}

/// Write length-prefixed RLP `(blocks, optional_bals)` to a file outside the datadir so parent
/// and self-re-exec child processes execute bit-identical blocks with zero extra Cargo deps.
fn write_fixture_bundle(path: &Path, blocks: &[Block], bals: &[Option<BlockAccessList>]) {
    assert_eq!(blocks.len(), bals.len());
    let mut out = Vec::new();
    let count = u32::try_from(blocks.len()).unwrap_or_else(|e| panic!("block count overflow: {e}"));
    out.extend_from_slice(&count.to_le_bytes());
    for (blk, bal) in blocks.iter().zip(bals.iter()) {
        let blk_bytes = blk.encode_to_vec();
        let blk_len =
            u32::try_from(blk_bytes.len()).unwrap_or_else(|e| panic!("block len overflow: {e}"));
        out.extend_from_slice(&blk_len.to_le_bytes());
        out.extend_from_slice(&blk_bytes);
        match bal {
            Some(b) => {
                out.push(1);
                let bal_bytes = b.encode_to_vec();
                let bal_len = u32::try_from(bal_bytes.len())
                    .unwrap_or_else(|e| panic!("bal len overflow: {e}"));
                out.extend_from_slice(&bal_len.to_le_bytes());
                out.extend_from_slice(&bal_bytes);
            }
            None => out.push(0),
        }
    }
    std::fs::write(path, out).unwrap_or_else(|e| panic!("write fixture {}: {e}", path.display()));
}

fn take_slice<'a>(buf: &'a [u8], pos: &mut usize, n: usize) -> &'a [u8] {
    let end = *pos + n;
    let slice = buf
        .get(*pos..end)
        .unwrap_or_else(|| panic!("truncated fixture at offset {}", *pos));
    *pos = end;
    slice
}

fn read_fixture_bundle(path: &Path) -> (Vec<Block>, Vec<Option<BlockAccessList>>) {
    let mut file = std::fs::File::open(path)
        .unwrap_or_else(|e| panic!("open fixture {}: {e}", path.display()));
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .unwrap_or_else(|e| panic!("read fixture {}: {e}", path.display()));
    let mut pos = 0usize;
    let count = u32::from_le_bytes(
        take_slice(&buf, &mut pos, 4)
            .try_into()
            .unwrap_or_else(|e| panic!("u32 count: {e}")),
    ) as usize;
    let mut blocks = Vec::with_capacity(count);
    let mut bals = Vec::with_capacity(count);
    for _ in 0..count {
        let blk_len = u32::from_le_bytes(
            take_slice(&buf, &mut pos, 4)
                .try_into()
                .unwrap_or_else(|e| panic!("u32 blk_len: {e}")),
        ) as usize;
        let blk = Block::decode(take_slice(&buf, &mut pos, blk_len))
            .unwrap_or_else(|e| panic!("decode fixture block: {e}"));
        blocks.push(blk);
        let has_bal = take_slice(&buf, &mut pos, 1)[0];
        if has_bal == 1 {
            let bal_len = u32::from_le_bytes(
                take_slice(&buf, &mut pos, 4)
                    .try_into()
                    .unwrap_or_else(|e| panic!("u32 bal_len: {e}")),
            ) as usize;
            let bal = BlockAccessList::decode(take_slice(&buf, &mut pos, bal_len))
                .unwrap_or_else(|e| panic!("decode fixture BAL: {e}"));
            bals.push(Some(bal));
        } else {
            bals.push(None);
        }
    }
    assert_eq!(pos, buf.len(), "trailing bytes in fixture bundle");
    (blocks, bals)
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
            .unwrap_or_else(|e| panic!("canonical hash height {block_num}: {e}")),
        Some(expected_hash),
        "canonical hash mismatch at height {block_num}"
    );
    let hash_key = expected_hash.encode_to_vec();
    let raw_header = store
        .read(HEADERS, hash_key.clone())
        .unwrap_or_else(|e| panic!("read HEADERS: {e}"))
        .unwrap_or_else(|| panic!("missing HEADERS row for {expected_hash:#x}"));
    let persisted_hash = ethrex_common::utils::keccak(&raw_header);
    assert_eq!(persisted_hash, expected_hash);
    let stored_header =
        BlockHeader::decode(&raw_header).unwrap_or_else(|e| panic!("decode header: {e}"));
    assert_eq!(stored_header, block.header);

    let raw_body = store
        .read(BODIES, hash_key)
        .unwrap_or_else(|e| panic!("read BODIES: {e}"))
        .unwrap_or_else(|| panic!("missing BODIES row for {expected_hash:#x}"));
    let stored_body = BlockBody::decode(&raw_body).unwrap_or_else(|e| panic!("decode body: {e}"));
    assert_eq!(stored_body, block.body);
    let transactions_root = compute_transactions_root(&stored_body.transactions, &NativeCrypto);
    assert_eq!(transactions_root, stored_header.transactions_root);

    let receipts = store
        .get_receipts_for_block(&persisted_hash)
        .await
        .unwrap_or_else(|e| panic!("read receipts: {e}"));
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
            .unwrap_or_else(|e| panic!("get_account_info({block_num}, {addr:?}): {e}"));
        accounts.insert(addr, info);
    }
    let mut storage = BTreeMap::new();
    for &(addr, slot) in watched_slots {
        let val = store
            .get_storage_at(block_num, addr, slot)
            .unwrap_or_else(|e| panic!("get_storage_at({block_num}, {addr:?}, {slot:#x}): {e}"));
        storage.insert((addr, slot), val);
    }

    PersistedSnapshot {
        block_hash: persisted_hash,
        state_root: stored_header.state_root,
        transactions_root,
        receipts_root,
        logs_bloom,
        requests_hash: stored_header.requests_hash,
        block_access_list_hash: stored_header.block_access_list_hash,
        header_gas_used: stored_header.gas_used,
        cumulative_receipt_gas,
        receipts,
        accounts,
        storage,
    }
}

/// Independently verifies canonical hash, header, body, and hash->number index across genesis (0)
/// and every block in `blocks`.
async fn assert_full_canonical_chain_persisted(
    store: &Store,
    genesis_header: &BlockHeader,
    blocks: &[Block],
) {
    let genesis_hash = genesis_header.hash();
    assert_eq!(
        store
            .get_canonical_block_hash_sync(0)
            .unwrap_or_else(|e| panic!("canon 0: {e}")),
        Some(genesis_hash)
    );
    let raw_gen_canon = store
        .read(CANONICAL_BLOCK_HASHES, 0u64.to_le_bytes().to_vec())
        .unwrap_or_else(|e| panic!("raw canon 0: {e}"))
        .unwrap_or_else(|| panic!("missing raw CANONICAL_BLOCK_HASHES at height 0"));
    assert_eq!(
        H256::decode(&raw_gen_canon).unwrap_or_else(|e| panic!("decode raw canon 0: {e}")),
        genesis_hash
    );
    assert_eq!(
        store
            .get_block_header(0)
            .unwrap_or_else(|e| panic!("header 0: {e}")),
        Some(genesis_header.clone())
    );
    let expected_genesis_body = BlockBody {
        transactions: Vec::new(),
        ommers: Vec::new(),
        withdrawals: genesis_header.withdrawals_root.map(|_| Vec::new()),
    };
    assert_eq!(
        store
            .get_block_body(0)
            .await
            .unwrap_or_else(|e| panic!("body 0: {e}")),
        Some(expected_genesis_body),
        "genesis body at height 0 must be persisted cleanly"
    );
    assert_eq!(
        store
            .get_block_number(genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("block_number 0: {e}")),
        Some(0)
    );

    for blk in blocks {
        let h = blk.header.number;
        let expected = blk.hash();
        assert_eq!(
            store
                .get_canonical_block_hash_sync(h)
                .unwrap_or_else(|e| panic!("canon {h}: {e}")),
            Some(expected),
            "canonical hash mismatch at height {h}"
        );
        let raw = store
            .read(CANONICAL_BLOCK_HASHES, h.to_le_bytes().to_vec())
            .unwrap_or_else(|e| panic!("raw canon {h}: {e}"))
            .unwrap_or_else(|| panic!("missing raw CANONICAL_BLOCK_HASHES at height {h}"));
        assert_eq!(
            H256::decode(&raw).unwrap_or_else(|e| panic!("decode raw canon {h}: {e}")),
            expected,
            "raw CANONICAL_BLOCK_HASHES row mismatch at height {h}"
        );
        assert_eq!(
            store
                .get_block_header(h)
                .unwrap_or_else(|e| panic!("header {h}: {e}")),
            Some(blk.header.clone())
        );
        assert_eq!(
            store
                .get_block_body(h)
                .await
                .unwrap_or_else(|e| panic!("body {h}: {e}")),
            Some(blk.body.clone())
        );
        assert_eq!(
            store
                .get_block_number(expected)
                .await
                .unwrap_or_else(|e| panic!("block_number {h}: {e}")),
            Some(h)
        );
    }
}

/// Verifies `Store::verify_inline_merkle_v2()` independently recomputes the exact expected
/// `state_root` across the ENTIRE EthrexDB Format v6 tree (catching any unwatched leaf corruption!).
fn assert_ethrexdb_full_merkle_root(label: &str, store: &Store, expected_root: H256) {
    let verified = store
        .verify_inline_merkle_v2()
        .unwrap_or_else(|e| panic!("{label}: verify_inline_merkle_v2 failed: {e}"));
    assert_eq!(
        verified,
        Some(expected_root),
        "{label}: full EthrexDB v6 Merkle tree verification disagreed with expected state_root"
    );
}

const MAX_CAPTURED_LOG_BYTES: usize = 64 * 1024;
const TRUNCATED_LOG_SUFFIX: &[u8] = b"\n<truncated>\n";

/// Drains a child pipe using a fixed 4 KiB buffer, retaining strictly `<= MAX_CAPTURED_LOG_BYTES`
/// (including the truncation suffix) while still scanning the entire stream for an optional
/// readiness marker even across chunk boundaries and after the retention cap is reached.
fn drain_pipe_bounded<R: Read>(mut reader: R, ready_tx: Option<mpsc::Sender<()>>) -> String {
    let max_body = MAX_CAPTURED_LOG_BYTES - TRUNCATED_LOG_SUFFIX.len();
    let marker = CHILD_READY_MARKER.as_bytes();
    let mut retained = Vec::<u8>::new();
    let mut truncated = false;
    let mut ready_sent = false;
    let mut tail = Vec::<u8>::new();
    let mut chunk = [0u8; 4096];

    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let slice = &chunk[..n];
                if let Some(ref tx) = ready_tx
                    && !ready_sent
                {
                    tail.extend_from_slice(slice);
                    if tail.windows(marker.len()).any(|w| w == marker) {
                        let _ = tx.send(());
                        ready_sent = true;
                        tail.clear();
                    } else if tail.len() >= marker.len() {
                        let keep = marker.len() - 1;
                        let drop_len = tail.len() - keep;
                        tail.drain(..drop_len);
                    }
                }
                if !truncated {
                    let avail = max_body.saturating_sub(retained.len());
                    if slice.len() <= avail {
                        retained.extend_from_slice(slice);
                    } else {
                        retained.extend_from_slice(&slice[..avail]);
                        retained.extend_from_slice(TRUNCATED_LOG_SUFFIX);
                        truncated = true;
                    }
                }
            }
            Err(_) => break,
        }
    }
    let mut out = String::from_utf8_lossy(&retained).into_owned();
    if out.len() > MAX_CAPTURED_LOG_BYTES {
        let keep = out.floor_char_boundary(max_body);
        out.truncate(keep);
        out.push_str("\n<truncated>\n");
    }
    debug_assert!(out.len() <= MAX_CAPTURED_LOG_BYTES);
    out
}

/// Unwind-safe, bounded child guard that retains ownership of `Child` until bounded reaping
/// completes on normal exit, timeout, error, or panic unwind (never blocking indefinitely in Drop).
struct BoundedChildGuard(Option<Child>);

impl BoundedChildGuard {
    fn wait_bounded(&mut self, timeout: Duration) -> Result<ExitStatus, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let Some(child) = self.0.as_mut() else {
                return Err("child already reaped".to_string());
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.0 = None;
                    return Ok(status);
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        return Err(format!("child did not exit within {timeout:?}"));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(format!("try_wait failed: {e}")),
            }
        }
    }

    fn kill_and_reap_bounded(&mut self, timeout: Duration) -> Result<ExitStatus, String> {
        let kill_err = if let Some(child) = self.0.as_mut() {
            child.kill().err()
        } else {
            None
        };
        match self.wait_bounded(timeout) {
            Ok(status) => Ok(status),
            Err(wait_err) => {
                if let Some(ke) = kill_err {
                    Err(format!("kill failed ({ke}); {wait_err}"))
                } else {
                    Err(wait_err)
                }
            }
        }
    }
}

impl Drop for BoundedChildGuard {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    self.0 = None;
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn spawn_child_command(
    scenario: &str,
    datadir: &Path,
    fixture_path: &Path,
    failpoint_report: Option<&Path>,
    keep_stdin_open: bool,
) -> Child {
    let exe = std::env::current_exe().unwrap_or_else(|e| panic!("current_exe: {e}"));
    let mut cmd = Command::new(exe);
    cmd.args([
        "p0g4_sigkill_child_worker",
        "--exact",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ])
    .env_remove("ETHREXDB_CODE_SLAB_PATH")
    .env_remove("ETHREXDB_SFLT_PATH")
    .env_remove("ETHREXDB_LIDX_PATH")
    .env(CHILD_SCENARIO_ENV, scenario)
    .env(CHILD_DATADIR_ENV, datadir)
    .env(CHILD_FIXTURE_ENV, fixture_path)
    .env("ETHREXDB_CODE_SLAB", "1")
    .env("ETHREXDB_LIDX", "1")
    .env("ETHREXDB_AUTO_SFLT", "1")
    .stdin(if keep_stdin_open {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    if let Some(report_path) = failpoint_report {
        cmd.env(failpoint::REPORT_ENV, report_path);
    } else {
        cmd.env_remove(failpoint::REPORT_ENV);
    }
    cmd.spawn()
        .unwrap_or_else(|e| panic!("spawn child {scenario}: {e}"))
}

fn collect_bounded_logs(
    out_rx: mpsc::Receiver<String>,
    err_rx: mpsc::Receiver<String>,
) -> (String, String) {
    let out_log = out_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| "<stdout reader timed out>".to_string());
    let err_log = err_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| "<stderr reader timed out>".to_string());
    (out_log, err_log)
}

/// Spawns our self-re-exec child worker on `datadir` for `scenario`, waits (bounded 30s) until it
/// prints `P0G4_CHILD_READY` to stdout, then terminates it immediately with a REAL OS `SIGKILL`
/// (`child.kill()` -> verified `status.signal() == Some(9)`!).
fn spawn_and_sigkill_at_ready(scenario: &str, datadir: &Path, fixture_path: &Path) {
    let mut child = spawn_child_command(scenario, datadir, fixture_path, None, true);
    let stdout = child
        .stdout
        .take()
        .unwrap_or_else(|| panic!("child stdout missing"));
    let stderr = child
        .stderr
        .take()
        .unwrap_or_else(|| panic!("child stderr missing"));
    let mut guard = BoundedChildGuard(Some(child));

    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let (out_tx, out_rx) = mpsc::channel::<String>();
    let (err_tx, err_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let _ = out_tx.send(drain_pipe_bounded(stdout, Some(ready_tx)));
    });
    std::thread::spawn(move || {
        let _ = err_tx.send(drain_pipe_bounded(stderr, None));
    });

    match ready_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(()) => {
            let status = guard
                .kill_and_reap_bounded(Duration::from_secs(5))
                .unwrap_or_else(|e| panic!("scenario {scenario}: SIGKILL reap failed: {e}"));
            let (out_log, err_log) = collect_bounded_logs(out_rx, err_rx);
            assert_eq!(
                status.signal(),
                Some(9),
                "scenario {scenario}: expected real OS SIGKILL (signal 9), got {status:?}\nstdout:\n{out_log}\nstderr:\n{err_log}"
            );
        }
        Err(err) => {
            let status = guard.kill_and_reap_bounded(Duration::from_secs(5));
            let (out_log, err_log) = collect_bounded_logs(out_rx, err_rx);
            panic!(
                "scenario {scenario}: child failed to emit {CHILD_READY_MARKER} ({err:?}, status={status:?})\nstdout:\n{out_log}\nstderr:\n{err_log}"
            );
        }
    }
}

/// Spawns our self-re-exec child worker with a deterministic `ethrex_storage::failpoint` armed,
/// waits (bounded 30s) for `SIGABRT` (`signal == Some(6)`), and verifies `ETHREX_FAILPOINT_REPORT`
/// proves the exact expected write/FCU point & block number were entered and left unfinished!
fn spawn_and_expect_failpoint_abort(
    scenario: &str,
    datadir: &Path,
    fixture_path: &Path,
    expected_point: CrashPoint,
    expected_block: u64,
) {
    let report_path = fixture_path.with_file_name(format!("fp-report-{scenario}.txt"));
    let _ = std::fs::remove_file(&report_path);
    let mut child = spawn_child_command(scenario, datadir, fixture_path, Some(&report_path), false);
    let stdout = child
        .stdout
        .take()
        .unwrap_or_else(|| panic!("child stdout missing"));
    let stderr = child
        .stderr
        .take()
        .unwrap_or_else(|| panic!("child stderr missing"));
    let mut guard = BoundedChildGuard(Some(child));

    let (out_tx, out_rx) = mpsc::channel::<String>();
    let (err_tx, err_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let _ = out_tx.send(drain_pipe_bounded(stdout, None));
    });
    std::thread::spawn(move || {
        let _ = err_tx.send(drain_pipe_bounded(stderr, None));
    });

    let status = match guard.wait_bounded(Duration::from_secs(30)) {
        Ok(s) => s,
        Err(timeout_err) => {
            let _ = guard.kill_and_reap_bounded(Duration::from_secs(5));
            let (out_log, err_log) = collect_bounded_logs(out_rx, err_rx);
            panic!(
                "scenario {scenario}: failpoint child timed out ({timeout_err})\nstdout:\n{out_log}\nstderr:\n{err_log}"
            );
        }
    };
    let (out_log, err_log) = collect_bounded_logs(out_rx, err_rx);
    assert_eq!(
        status.signal(),
        Some(6),
        "scenario {scenario}: expected deterministic failpoint SIGABRT (signal 6), got {status:?}\nstdout:\n{out_log}\nstderr:\n{err_log}"
    );
    let report = std::fs::read_to_string(&report_path).unwrap_or_else(|e| {
        panic!(
            "scenario {scenario}: missing failpoint report {}: {e}\nstderr:\n{err_log}",
            report_path.display()
        )
    });
    let expected_point_tok = format!("point={}", expected_point.name());
    let expected_block_tok = format!("block={expected_block}");
    assert!(
        report.split_whitespace().any(|t| t == expected_point_tok)
            && report.split_whitespace().any(|t| t == expected_block_tok),
        "scenario {scenario}: failpoint report did not contain exact tokens {expected_point_tok} and {expected_block_tok}: {report}"
    );
}

/// Spawns our self-re-exec child worker and asserts a bounded clean exit (`status.success()`, e.g.
/// after `store.shutdown().await` / `flush_for_shutdown()`).
fn spawn_and_expect_clean_exit(scenario: &str, datadir: &Path, fixture_path: &Path) {
    let mut child = spawn_child_command(scenario, datadir, fixture_path, None, false);
    let stdout = child
        .stdout
        .take()
        .unwrap_or_else(|| panic!("child stdout missing"));
    let stderr = child
        .stderr
        .take()
        .unwrap_or_else(|| panic!("child stderr missing"));
    let mut guard = BoundedChildGuard(Some(child));

    let (out_tx, out_rx) = mpsc::channel::<String>();
    let (err_tx, err_rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let _ = out_tx.send(drain_pipe_bounded(stdout, None));
    });
    std::thread::spawn(move || {
        let _ = err_tx.send(drain_pipe_bounded(stderr, None));
    });

    // `sflt_clean_shutdown_at_b34` takes 17 s for its blocks and up to 15 s for its filter.
    let status = match guard.wait_bounded(Duration::from_secs(60)) {
        Ok(s) => s,
        Err(timeout_err) => {
            let _ = guard.kill_and_reap_bounded(Duration::from_secs(5));
            let (out_log, err_log) = collect_bounded_logs(out_rx, err_rx);
            panic!(
                "scenario {scenario}: clean child timed out ({timeout_err})\nstdout:\n{out_log}\nstderr:\n{err_log}"
            );
        }
    };
    let (out_log, err_log) = collect_bounded_logs(out_rx, err_rx);
    assert!(
        status.success(),
        "scenario {scenario}: expected clean exit, got {status:?}\nstdout:\n{out_log}\nstderr:\n{err_log}"
    );
}

fn emit_ready_and_park_for_sigkill() {
    println!("\n{CHILD_READY_MARKER}");
    let _ = std::io::stdout().flush();
    // Block waiting on stdin EOF (which only happens if parent drops or kills us via SIGKILL).
    let mut buf = [0u8; 16];
    let _ = std::io::stdin().read(&mut buf);
    std::process::exit(99);
}

/// Build a deterministic 12-block Prague chain exercising storage mutations, clears, recreations,
/// `CODE_FACTORY_ADDR` `CREATE` + `EXTCODESIZE`/`EXTCODEHASH` (`CodeSlab`), `CREATE2` + EIP-6780
/// `SELFDESTRUCT`, `EIP-7702` delegation set/clear, and withdrawals.
async fn build_prague_12_block_chain() -> (
    Genesis,
    BlockHeader,
    Vec<Block>,
    Vec<Address>,
    Vec<(Address, H256)>,
    Address,
    Address,
) {
    let (genesis, [s0, s1, s2, s3], delegated) = build_prague_genesis();
    let mut store =
        Store::new("", EngineType::InMemory).unwrap_or_else(|e| panic!("builder store: {e}"));
    store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("builder init: {e}"));
    let chain_id = store.get_chain_config().chain_id;
    let bc = Blockchain::default_with_store(store.clone());
    let genesis_header = store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("builder genesis: {e}"))
        .unwrap_or_else(|| panic!("missing builder genesis"));
    let mut parent = genesis_header.clone();

    let deployed_child = derive_create_address(CODE_FACTORY_ADDR, 1);
    let create2_b4_child = derive_create2_address(
        CREATE2_DESTRUCT_ADDR,
        H256::from_low_u64_be(4),
        &sweep_selfdestruct_bytecode(),
    );
    let mut nonces = [0u64; 4];
    let mut blocks = Vec::with_capacity(12);

    for step in 1u64..=12 {
        let mut txs = Vec::new();
        txs.push(s0.sign_eip1559(
            chain_id,
            nonces[0],
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 100 + step, 0x1000 + step),
            300_000,
        ));
        nonces[0] += 1;

        txs.push(s1.sign_eip1559(
            chain_id,
            nonces[1],
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 7, step),
            300_000,
        ));
        nonces[1] += 1;

        match step {
            1 => {
                txs.push(s2.sign_eip1559(
                    chain_id,
                    nonces[2],
                    CODE_FACTORY_ADDR,
                    U256::zero(),
                    vec![],
                    800_000,
                ));
                nonces[2] += 1;
            }
            2 => {
                let auth = sign_eip7702_authorization(&delegated, chain_id, deployed_child, 0);
                txs.push(sign_eip7702_tx(
                    &s2,
                    chain_id,
                    nonces[2],
                    CODE_FACTORY_ADDR,
                    U256::zero(),
                    encode_code_probe_call(deployed_child),
                    500_000,
                    vec![auth],
                ));
                nonces[2] += 1;
            }
            4 => {
                txs.push(s3.sign_eip1559(
                    chain_id,
                    nonces[3],
                    CREATE2_DESTRUCT_ADDR,
                    U256::from(50_000u64),
                    encode_u256(step),
                    800_000,
                ));
                nonces[3] += 1;
            }
            6 => {
                txs.push(s2.sign_eip1559(
                    chain_id,
                    nonces[2],
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(0, 101, 0),
                    300_000,
                ));
                nonces[2] += 1;
            }
            7 => {
                txs.push(s2.sign_eip1559(
                    chain_id,
                    nonces[2],
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(0, 101, 0x7777),
                    300_000,
                ));
                nonces[2] += 1;
            }
            9 => {
                let auth_clear =
                    sign_eip7702_authorization(&delegated, chain_id, Address::zero(), 1);
                txs.push(sign_eip7702_tx(
                    &s3,
                    chain_id,
                    nonces[3],
                    CODE_FACTORY_ADDR,
                    U256::zero(),
                    encode_code_probe_call(delegated.address),
                    500_000,
                    vec![auth_clear],
                ));
                nonces[3] += 1;
            }
            11 => {
                txs.push(s2.sign_eip1559(
                    chain_id,
                    nonces[2],
                    deployed_child,
                    U256::from(777u64),
                    vec![],
                    200_000,
                ));
                nonces[2] += 1;
            }
            _ => {
                txs.push(s3.sign_eip1559(
                    chain_id,
                    nonces[3],
                    CREATE_DESTRUCT_ADDR,
                    U256::from(10_000u64),
                    vec![],
                    800_000,
                ));
                nonces[3] += 1;
            }
        }

        let withdrawals = vec![Withdrawal {
            index: step,
            validator_index: step,
            address: if step % 2 == 0 {
                WITHDRAWAL_ADDR_2
            } else {
                WITHDRAWAL_ADDR_1
            },
            amount: 1_000_000 + step,
        }];
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 12,
            fee_recipient: FEE_RECIPIENT,
            random: H256::repeat_byte(u8::try_from(step).unwrap_or(0xff)),
            withdrawals: Some(withdrawals),
            beacon_root: Some(H256::repeat_byte(u8::try_from(0x80 + step).unwrap_or(0xff))),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let tpl = create_payload(&args, &store, Bytes::new())
            .unwrap_or_else(|e| panic!("create_payload B{step}: {e}"));
        let blk = bc
            .build_payload_with_transactions(tpl, txs)
            .unwrap_or_else(|e| panic!("build B{step}: {e}"))
            .payload;
        bc.add_block(blk.clone())
            .unwrap_or_else(|e| panic!("builder add B{step}: {e}"));
        parent = blk.header.clone();
        blocks.push(blk);
    }

    let watched_accounts = vec![
        s0.address,
        s1.address,
        s2.address,
        s3.address,
        delegated.address,
        STORAGE_RW_ADDR,
        CODE_FACTORY_ADDR,
        CREATE2_DESTRUCT_ADDR,
        CREATE_DESTRUCT_ADDR,
        create2_b4_child,
        SWEEP_BENEFICIARY,
        deployed_child,
        FEE_RECIPIENT,
        WITHDRAWAL_ADDR_1,
        WITHDRAWAL_ADDR_2,
    ];
    let mut watched_slots = vec![
        (STORAGE_RW_ADDR, H256::from_low_u64_be(7)),
        (STORAGE_RW_ADDR, absent_storage_slot_1()),
        (STORAGE_RW_ADDR, absent_storage_slot_2()),
    ];
    for step in 1u64..=12 {
        watched_slots.push((STORAGE_RW_ADDR, H256::from_low_u64_be(100 + step)));
    }
    (
        genesis,
        genesis_header,
        blocks,
        watched_accounts,
        watched_slots,
        deployed_child,
        create2_b4_child,
    )
}

struct PragueReorgCorpus {
    genesis: Genesis,
    genesis_header: BlockHeader,
    c1: Block,
    fork_a: Vec<Block>,
    fork_b: Vec<Block>,
    watched_accounts: Vec<Address>,
    watched_slots: Vec<(Address, H256)>,
    deployed_child: Address,
    delegated_addr: Address,
    create2_b2_child: Address,
}

/// Build competing Prague forks branching from common durable-checkpoint ancestor `C1`:
/// - Common ancestor: `C1` (height 1, durable checkpoint floor)
/// - Fork A: `A2 -> A3 -> A4` (heights 2..=4, poisoning slot 99 = `0xbad1..0xbad3` & crediting
///   `FORK_A_FEE_RECIPIENT`)
/// - Heavier Fork B: `B2 -> B3 -> B4 -> B5` (heights 2..=5, with `SSTORE`, `CREATE2` + EIP-6780
///   `SELFDESTRUCT`, `CODE_FACTORY_ADDR`, `EIP-7702`, and withdrawals).
async fn build_prague_reorg_forks() -> PragueReorgCorpus {
    let (genesis, [s0, s1, s2, s3], delegated) = build_prague_genesis();
    let deployed_child = derive_create_address(CODE_FACTORY_ADDR, 1);
    let create2_b2_child = derive_create2_address(
        CREATE2_DESTRUCT_ADDR,
        H256::from_low_u64_be(0x51),
        &sweep_selfdestruct_bytecode(),
    );

    let (genesis_header, c1) = {
        let mut store =
            Store::new("", EngineType::InMemory).unwrap_or_else(|e| panic!("C1 builder: {e}"));
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("C1 init: {e}"));
        let chain_id = store.get_chain_config().chain_id;
        let bc = Blockchain::default_with_store(store.clone());
        let gen_hdr = store
            .get_block_header(0)
            .unwrap_or_else(|e| panic!("C1 genesis: {e}"))
            .unwrap_or_else(|| panic!("missing C1 genesis"));
        let c1_txs = vec![s0.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 7, 0x1001),
            300_000,
        )];
        let args = BuildPayloadArgs {
            parent: gen_hdr.hash(),
            timestamp: gen_hdr.timestamp + 12,
            fee_recipient: FEE_RECIPIENT,
            random: H256::repeat_byte(0x01),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::repeat_byte(0x11)),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let tpl = create_payload(&args, &store, Bytes::new())
            .unwrap_or_else(|e| panic!("create C1: {e}"));
        let c1 = bc
            .build_payload_with_transactions(tpl, c1_txs)
            .unwrap_or_else(|e| panic!("build C1: {e}"))
            .payload;
        (gen_hdr, c1)
    };

    let fork_a = {
        let mut store = Store::new("", EngineType::InMemory)
            .unwrap_or_else(|e| panic!("fork A builder store: {e}"));
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("fork A init: {e}"));
        let chain_id = store.get_chain_config().chain_id;
        let bc = Blockchain::default_with_store(store.clone());
        bc.add_block(c1.clone())
            .unwrap_or_else(|e| panic!("fork A add C1: {e}"));
        let mut parent = c1.header.clone();
        let mut blocks = Vec::with_capacity(3);
        for step in 1u64..=3 {
            let txs = vec![
                s0.sign_eip1559(
                    chain_id,
                    step,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(0, 99, 0xbad0 + step),
                    300_000,
                ),
                s1.sign_eip1559(
                    chain_id,
                    step - 1,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(0, 7, 0xaaaa + step),
                    300_000,
                ),
            ];
            let args = BuildPayloadArgs {
                parent: parent.hash(),
                timestamp: parent.timestamp + 12,
                fee_recipient: FORK_A_FEE_RECIPIENT,
                random: H256::repeat_byte(u8::try_from(0xa0 + step).unwrap_or(0xff)),
                withdrawals: Some(Vec::new()),
                beacon_root: Some(H256::repeat_byte(u8::try_from(0xe0 + step).unwrap_or(0xff))),
                slot_number: None,
                version: 1,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
            };
            let tpl = create_payload(&args, &store, Bytes::new())
                .unwrap_or_else(|e| panic!("create A{}: {e}", step + 1));
            let blk = bc
                .build_payload_with_transactions(tpl, txs)
                .unwrap_or_else(|e| panic!("build A{}: {e}", step + 1))
                .payload;
            bc.add_block(blk.clone())
                .unwrap_or_else(|e| panic!("add A{}: {e}", step + 1));
            parent = blk.header.clone();
            blocks.push(blk);
        }
        blocks
    };

    let fork_b = {
        let mut store = Store::new("", EngineType::InMemory)
            .unwrap_or_else(|e| panic!("fork B builder store: {e}"));
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("fork B init: {e}"));
        let chain_id = store.get_chain_config().chain_id;
        let bc = Blockchain::default_with_store(store.clone());
        bc.add_block(c1.clone())
            .unwrap_or_else(|e| panic!("fork B add C1: {e}"));
        let mut parent = c1.header.clone();
        let mut nonces = [1u64, 0, 0, 0];
        let mut blocks = Vec::with_capacity(4);
        for step in 1u64..=4 {
            let mut txs = vec![
                s0.sign_eip1559(
                    chain_id,
                    nonces[0],
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(0, 7, 0x2000 + step),
                    300_000,
                ),
                s1.sign_eip1559(
                    chain_id,
                    nonces[1],
                    CREATE2_DESTRUCT_ADDR,
                    U256::from(25_000u64),
                    encode_u256(0x50 + step),
                    800_000,
                ),
            ];
            nonces[0] += 1;
            nonces[1] += 1;
            match step {
                1 => {
                    txs.push(s2.sign_eip1559(
                        chain_id,
                        nonces[2],
                        CODE_FACTORY_ADDR,
                        U256::zero(),
                        vec![],
                        800_000,
                    ));
                    nonces[2] += 1;
                }
                2 => {
                    let auth = sign_eip7702_authorization(&delegated, chain_id, deployed_child, 0);
                    txs.push(sign_eip7702_tx(
                        &s2,
                        chain_id,
                        nonces[2],
                        CODE_FACTORY_ADDR,
                        U256::zero(),
                        encode_code_probe_call(deployed_child),
                        500_000,
                        vec![auth],
                    ));
                    nonces[2] += 1;
                }
                3 => {
                    txs.push(s3.sign_eip1559(
                        chain_id,
                        nonces[3],
                        PREEXISTING_DESTRUCT_ADDR,
                        U256::zero(),
                        vec![],
                        300_000,
                    ));
                    nonces[3] += 1;
                }
                _ => {
                    txs.push(s3.sign_eip1559(
                        chain_id,
                        nonces[3],
                        TRANSIENT_BOX_ADDR,
                        U256::zero(),
                        encode_u256(0x4242),
                        300_000,
                    ));
                    nonces[3] += 1;
                }
            }
            let args = BuildPayloadArgs {
                parent: parent.hash(),
                timestamp: parent.timestamp + 12,
                fee_recipient: FEE_RECIPIENT,
                random: H256::repeat_byte(u8::try_from(0xb0 + step).unwrap_or(0xff)),
                withdrawals: Some(vec![Withdrawal {
                    index: step,
                    validator_index: step,
                    address: WITHDRAWAL_ADDR_1,
                    amount: 500_000 + step,
                }]),
                beacon_root: Some(H256::repeat_byte(u8::try_from(0xc0 + step).unwrap_or(0xff))),
                slot_number: None,
                version: 1,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
            };
            let tpl = create_payload(&args, &store, Bytes::new())
                .unwrap_or_else(|e| panic!("create B{}: {e}", step + 1));
            let blk = bc
                .build_payload_with_transactions(tpl, txs)
                .unwrap_or_else(|e| panic!("build B{}: {e}", step + 1))
                .payload;
            bc.add_block(blk.clone())
                .unwrap_or_else(|e| panic!("add B{}: {e}", step + 1));
            parent = blk.header.clone();
            blocks.push(blk);
        }
        blocks
    };

    let watched_accounts = vec![
        s0.address,
        s1.address,
        s2.address,
        s3.address,
        delegated.address,
        STORAGE_RW_ADDR,
        CODE_FACTORY_ADDR,
        CREATE2_DESTRUCT_ADDR,
        create2_b2_child,
        PREEXISTING_DESTRUCT_ADDR,
        TRANSIENT_BOX_ADDR,
        SWEEP_BENEFICIARY,
        deployed_child,
        FEE_RECIPIENT,
        FORK_A_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_1,
    ];
    let watched_slots = vec![
        (STORAGE_RW_ADDR, H256::from_low_u64_be(7)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(99)),
        (STORAGE_RW_ADDR, absent_storage_slot_1()),
    ];
    PragueReorgCorpus {
        genesis,
        genesis_header,
        c1,
        fork_a,
        fork_b,
        watched_accounts,
        watched_slots,
        deployed_child,
        delegated_addr: delegated.address,
        create2_b2_child,
    }
}

struct AmsterdamReorgCorpus {
    genesis: Genesis,
    genesis_header: BlockHeader,
    c1: (Block, BlockAccessList),
    fork_a: Vec<(Block, BlockAccessList)>,
    fork_b: Vec<(Block, BlockAccessList)>,
    watched_accounts: Vec<Address>,
    watched_slots: Vec<(Address, H256)>,
}

/// Build competing Amsterdam BAL forks branching from common durable-checkpoint ancestor `C1`:
/// `C1 -> A2..A3` vs heavier `C1 -> B2..B4`, returning blocks alongside their exact BALs.
async fn build_amsterdam_reorg_forks() -> AmsterdamReorgCorpus {
    let (genesis, [a0, a1, a2]) = build_amsterdam_genesis();

    let (genesis_header, c1) = {
        let mut store =
            Store::new("", EngineType::InMemory).unwrap_or_else(|e| panic!("ams C1 builder: {e}"));
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("ams C1 init: {e}"));
        let chain_id = store.get_chain_config().chain_id;
        let bc = Blockchain::default_with_store(store.clone());
        let gen_hdr = store
            .get_block_header(0)
            .unwrap_or_else(|e| panic!("ams C1 genesis: {e}"))
            .unwrap_or_else(|| panic!("missing ams C1 genesis"));
        let txs = vec![a0.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 7, 0x101),
            400_000,
        )];
        let args = BuildPayloadArgs {
            parent: gen_hdr.hash(),
            timestamp: gen_hdr.timestamp + 12,
            fee_recipient: FEE_RECIPIENT,
            random: H256::repeat_byte(0x01),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::repeat_byte(0x41)),
            slot_number: Some(1),
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let tpl = create_payload(&args, &store, Bytes::new())
            .unwrap_or_else(|e| panic!("ams create C1: {e}"));
        let built = bc
            .build_payload_with_transactions(tpl, txs)
            .unwrap_or_else(|e| panic!("ams build C1: {e}"));
        let bal = built
            .block_access_list
            .unwrap_or_else(|| panic!("Amsterdam C1 must produce a BAL"));
        (gen_hdr, (built.payload, bal))
    };

    let build_branch = |tag: u8, len: u64, slot99_val: Option<u64>| {
        let genesis_c = genesis.clone();
        let c1_blk = c1.0.clone();
        let a0 = a0.clone();
        let a1 = a1.clone();
        let a2 = a2.clone();
        async move {
            let mut store = Store::new("", EngineType::InMemory)
                .unwrap_or_else(|e| panic!("ams builder store: {e}"));
            store
                .add_initial_state(genesis_c)
                .await
                .unwrap_or_else(|e| panic!("ams builder init: {e}"));
            let chain_id = store.get_chain_config().chain_id;
            let bc = Blockchain::default_with_store(store.clone());
            bc.add_block(c1_blk.clone())
                .unwrap_or_else(|e| panic!("ams add C1: {e}"));
            let mut parent = c1_blk.header.clone();
            let mut out = Vec::with_capacity(len as usize);
            for step in 1u64..=len {
                let mut txs = vec![
                    a0.sign_eip1559(
                        chain_id,
                        step,
                        STORAGE_RW_ADDR,
                        U256::zero(),
                        encode_storage_rw_call(0, 7, u64::from(tag) * 0x100 + step),
                        400_000,
                    ),
                    a1.sign_eip1559(
                        chain_id,
                        step - 1,
                        NESTED_CALLER_ADDR,
                        U256::zero(),
                        ethrex_soundness_parallel_equiv::encode_nested_call(
                            STORAGE_RW_ADDR,
                            &encode_storage_rw_call(1, 8, step),
                        ),
                        600_000,
                    ),
                ];
                if let Some(poison) = slot99_val {
                    txs.push(a2.sign_eip1559(
                        chain_id,
                        step - 1,
                        STORAGE_RW_ADDR,
                        U256::zero(),
                        encode_storage_rw_call(0, 99, poison + step),
                        400_000,
                    ));
                } else {
                    txs.push(a2.sign_eip1559(
                        chain_id,
                        step - 1,
                        CREATE_DESTRUCT_ADDR,
                        U256::from(10_000u64),
                        vec![],
                        800_000,
                    ));
                }
                let args = BuildPayloadArgs {
                    parent: parent.hash(),
                    timestamp: parent.timestamp + 12,
                    fee_recipient: if slot99_val.is_some() {
                        FORK_A_FEE_RECIPIENT
                    } else {
                        FEE_RECIPIENT
                    },
                    random: H256::repeat_byte(tag.wrapping_mul(16).wrapping_add(step as u8)),
                    withdrawals: Some(Vec::new()),
                    beacon_root: Some(H256::repeat_byte(
                        tag.wrapping_mul(16).wrapping_add(0x40 + step as u8),
                    )),
                    slot_number: Some(step + 1),
                    version: 1,
                    elasticity_multiplier: ELASTICITY_MULTIPLIER,
                    gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
                };
                let tpl = create_payload(&args, &store, Bytes::new())
                    .unwrap_or_else(|e| panic!("ams create {tag}/{step}: {e}"));
                let built = bc
                    .build_payload_with_transactions(tpl, txs)
                    .unwrap_or_else(|e| panic!("ams build {tag}/{step}: {e}"));
                let bal = built
                    .block_access_list
                    .unwrap_or_else(|| panic!("Amsterdam block {tag}/{step} must produce a BAL"));
                bc.add_block(built.payload.clone())
                    .unwrap_or_else(|e| panic!("ams add {tag}/{step}: {e}"));
                parent = built.payload.header.clone();
                out.push((built.payload, bal));
            }
            out
        }
    };

    let fork_a = build_branch(1, 2, Some(0xbad0)).await;
    let fork_b = build_branch(2, 3, None).await;
    let watched_accounts = vec![
        a0.address,
        a1.address,
        a2.address,
        STORAGE_RW_ADDR,
        NESTED_CALLER_ADDR,
        CREATE_DESTRUCT_ADDR,
        SWEEP_BENEFICIARY,
        FEE_RECIPIENT,
        FORK_A_FEE_RECIPIENT,
    ];
    let watched_slots = vec![
        (STORAGE_RW_ADDR, H256::from_low_u64_be(7)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(8)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(99)),
        (STORAGE_RW_ADDR, absent_storage_slot_1()),
    ];
    AmsterdamReorgCorpus {
        genesis,
        genesis_header,
        c1,
        fork_a,
        fork_b,
        watched_accounts,
        watched_slots,
    }
}

/// Build a fast 40-block Prague chain crossing `DEFAULT_AUTO_SFLT_TRIGGER_BLOCKS (32)` so live
/// `AutoSfltCoordinator` genuinely triggers, attaches its in-memory Ribbon filter, and persists a
/// real generation-bound `ethrexdb.dat.sflt` on `shutdown()` (`flush_for_shutdown()`).
async fn build_40_block_sflt_chain() -> (
    Genesis,
    BlockHeader,
    Vec<Block>,
    Vec<Address>,
    Vec<(Address, H256)>,
    Address,
) {
    let (genesis, [s0, s1, _s2, _s3], _delegated) = build_prague_genesis();
    let mut store =
        Store::new("", EngineType::InMemory).unwrap_or_else(|e| panic!("40-block builder: {e}"));
    store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("40-block init: {e}"));
    let chain_id = store.get_chain_config().chain_id;
    let bc = Blockchain::default_with_store(store.clone());
    let genesis_header = store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("40-block genesis: {e}"))
        .unwrap_or_else(|| panic!("missing 40-block genesis"));
    let mut parent = genesis_header.clone();
    let deployed_child = derive_create_address(CODE_FACTORY_ADDR, 1);

    let mut s1_nonce = 0u64;
    let mut blocks = Vec::with_capacity(40);
    for step in 1u64..=40 {
        let mut txs = Vec::with_capacity(2);
        if step == 1 {
            txs.push(s1.sign_eip1559(
                chain_id,
                s1_nonce,
                CODE_FACTORY_ADDR,
                U256::zero(),
                vec![],
                800_000,
            ));
            s1_nonce += 1;
        }
        // Read + write an initially absent slot (`500 + step`) to train `EmptySloadTracker`.
        txs.push(s0.sign_eip1559(
            chain_id,
            step - 1,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 500 + step, step),
            200_000,
        ));

        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 12,
            fee_recipient: FEE_RECIPIENT,
            random: H256::repeat_byte(u8::try_from(step).unwrap_or(0xff)),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::repeat_byte(u8::try_from(0x40 + step).unwrap_or(0xff))),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let tpl = create_payload(&args, &store, Bytes::new())
            .unwrap_or_else(|e| panic!("40-block create B{step}: {e}"));
        let blk = bc
            .build_payload_with_transactions(tpl, txs)
            .unwrap_or_else(|e| panic!("40-block build B{step}: {e}"))
            .payload;
        bc.add_block(blk.clone())
            .unwrap_or_else(|e| panic!("40-block add B{step}: {e}"));
        parent = blk.header.clone();
        blocks.push(blk);
    }

    let watched_accounts = vec![
        s0.address,
        s1.address,
        STORAGE_RW_ADDR,
        CODE_FACTORY_ADDR,
        deployed_child,
        FEE_RECIPIENT,
    ];
    let watched_slots = vec![
        (STORAGE_RW_ADDR, H256::from_low_u64_be(501)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(532)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(536)),
        (STORAGE_RW_ADDR, H256::from_low_u64_be(540)),
        (STORAGE_RW_ADDR, absent_storage_slot_1()),
        (STORAGE_RW_ADDR, absent_storage_slot_2()),
    ];
    (
        genesis,
        genesis_header,
        blocks,
        watched_accounts,
        watched_slots,
        deployed_child,
    )
}

/// Self-re-exec child process entrypoint invoked ONLY by the parent `SIGKILL`/failpoint tests via
/// `--exact p0g4_sigkill_child_worker --ignored --nocapture --test-threads=1`.
#[ignore = "internal child-process dispatcher invoked by parent SIGKILL crash tests"]
#[tokio::test]
async fn p0g4_sigkill_child_worker() {
    assert_no_external_storage_path_overrides();
    let Ok(scenario) = std::env::var(CHILD_SCENARIO_ENV) else {
        panic!("p0g4_sigkill_child_worker invoked without {CHILD_SCENARIO_ENV}");
    };
    let datadir = PathBuf::from(
        std::env::var(CHILD_DATADIR_ENV)
            .unwrap_or_else(|e| panic!("missing {CHILD_DATADIR_ENV}: {e}")),
    );
    let fixture_path = PathBuf::from(
        std::env::var(CHILD_FIXTURE_ENV)
            .unwrap_or_else(|e| panic!("missing {CHILD_FIXTURE_ENV}: {e}")),
    );
    let (blocks, bals) = read_fixture_bundle(&fixture_path);
    let genesis = if scenario.starts_with("amsterdam_") {
        build_amsterdam_genesis().0
    } else {
        build_prague_genesis().0
    };

    let (backend_opt, mut store) = if scenario.starts_with("sflt_") {
        let (backend, store) = open_hybrid_with_backend(&datadir);
        (Some(backend), store)
    } else {
        let store =
            Store::new_with_config(&datadir, EngineType::EthrexDbPureRust, small_store_config())
                .unwrap_or_else(|e| panic!("child {scenario} open EthrexDbHybrid: {e}"));
        (None, store)
    };
    store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("child {scenario} add_initial_state: {e}"));
    let genesis_hash = store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("child genesis header: {e}"))
        .unwrap_or_else(|| panic!("child missing genesis header"))
        .hash();
    let bc = Blockchain::default_with_store(store.clone());

    match scenario.as_str() {
        "storm_cycle1_kill_at_b4" => {
            for blk in &blocks[0..4] {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("cycle1 import {}: {e}", blk.header.number));
                apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                    .await
                    .unwrap_or_else(|e| panic!("cycle1 FCU {}: {e}", blk.header.number));
                if blk.header.number == 2 {
                    store
                        .checkpoint_inline_merkle_v2_through(blk.hash())
                        .unwrap_or_else(|e| panic!("cycle1 checkpoint B2: {e}"));
                }
            }
            store
                .wait_for_persistence_idle()
                .await
                .unwrap_or_else(|e| panic!("cycle1 persistence idle: {e}"));
            emit_ready_and_park_for_sigkill();
        }
        "storm_cycle2_kill_at_b8" => {
            for blk in &blocks[2..8] {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("cycle2 import {}: {e}", blk.header.number));
                apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                    .await
                    .unwrap_or_else(|e| panic!("cycle2 FCU {}: {e}", blk.header.number));
                if blk.header.number == 6 {
                    store
                        .checkpoint_inline_merkle_v2_through(blk.hash())
                        .unwrap_or_else(|e| panic!("cycle2 checkpoint B6: {e}"));
                }
            }
            store
                .wait_for_persistence_idle()
                .await
                .unwrap_or_else(|e| panic!("cycle2 persistence idle: {e}"));
            emit_ready_and_park_for_sigkill();
        }
        "storm_cycle3_mid_commit_failpoint" => {
            // Deterministic mid-commit crash RIGHT INSIDE B10's `flush_block_data` write path:
            // import B7..B9 cleanly, arm `CrashPoint::BlockDataBeforeWrite` at `Trigger::AtBlock(10)`,
            // then execute B10 + wait_for_persistence_idle -> guaranteed SIGABRT mid-commit!
            for blk in &blocks[6..9] {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("cycle3 import {}: {e}", blk.header.number));
                apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                    .await
                    .unwrap_or_else(|e| panic!("cycle3 FCU {}: {e}", blk.header.number));
            }
            store
                .wait_for_persistence_idle()
                .await
                .unwrap_or_else(|e| panic!("cycle3 pre-B10 idle: {e}"));
            failpoint::arm(CrashPoint::BlockDataBeforeWrite, Trigger::AtBlock(10), None);
            bc.add_block_pipeline(blocks[9].clone(), None)
                .unwrap_or_else(|e| panic!("cycle3 import B10: {e}"));
            apply_fork_choice_with_deep_reorg(&bc, blocks[9].hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("cycle3 FCU B10: {e}"));
            let _ = store.wait_for_persistence_idle().await;
            panic!("cycle3 failpoint BlockDataBeforeWrite at B10 did not fire!");
        }
        "prague_reorg_staged_sigkill" => {
            // Fixture layout: [C1, A2, A3, A4, B2, B3, B4, B5].
            // Checkpoint C1, advance Fork A (A2..A4) canonical, verify Fork A poison state is
            // visible in live state, stage competing Fork B (B2, B3), then SIGKILL!
            bc.add_block_pipeline(blocks[0].clone(), None)
                .unwrap_or_else(|e| panic!("reorg import C1: {e}"));
            apply_fork_choice_with_deep_reorg(&bc, blocks[0].hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("reorg FCU C1: {e}"));
            store
                .checkpoint_inline_merkle_v2_through(blocks[0].hash())
                .unwrap_or_else(|e| panic!("reorg checkpoint C1: {e}"));
            for blk in &blocks[1..4] {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("reorg A import {}: {e}", blk.header.number));
                apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                    .await
                    .unwrap_or_else(|e| panic!("reorg A FCU {}: {e}", blk.header.number));
            }
            // Positive control: prove Fork A poison slot 99 & fee recipient ARE present before kill!
            assert_eq!(
                store
                    .get_storage_at(4, STORAGE_RW_ADDR, H256::from_low_u64_be(99))
                    .unwrap_or_else(|e| panic!("read A4 poison slot: {e}")),
                Some(U256::from(0xbad3u64)),
                "Fork A poison slot 99 must be populated before staging Fork B"
            );
            assert!(
                store
                    .get_account_info(4, FORK_A_FEE_RECIPIENT)
                    .await
                    .unwrap_or_else(|e| panic!("read A4 fee recipient: {e}"))
                    .is_some_and(|info| info.balance > U256::zero()),
                "Fork A fee recipient must have non-zero balance before staging Fork B"
            );
            for blk in &blocks[4..6] {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| {
                        panic!("reorg B partial import {}: {e}", blk.header.number)
                    });
            }
            store
                .wait_for_persistence_idle()
                .await
                .unwrap_or_else(|e| panic!("reorg persistence idle: {e}"));
            emit_ready_and_park_for_sigkill();
        }
        "prague_reorg_fcu_before_write_crash" | "prague_reorg_fcu_after_write_crash" => {
            // Deterministic crash RIGHT INSIDE canonical `A -> B` FCU reconciliation selecting B5!
            bc.add_block_pipeline(blocks[0].clone(), None)
                .unwrap_or_else(|e| panic!("fcu-reorg import C1: {e}"));
            apply_fork_choice_with_deep_reorg(&bc, blocks[0].hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("fcu-reorg FCU C1: {e}"));
            store
                .checkpoint_inline_merkle_v2_through(blocks[0].hash())
                .unwrap_or_else(|e| panic!("fcu-reorg checkpoint C1: {e}"));
            for blk in &blocks[1..4] {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("fcu-reorg A import {}: {e}", blk.header.number));
                apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                    .await
                    .unwrap_or_else(|e| panic!("fcu-reorg A FCU {}: {e}", blk.header.number));
            }
            assert_eq!(
                store
                    .get_storage_at(4, STORAGE_RW_ADDR, H256::from_low_u64_be(99))
                    .unwrap_or_else(|e| panic!("read A4 poison slot: {e}")),
                Some(U256::from(0xbad3u64))
            );
            assert!(
                store
                    .get_account_info(4, FORK_A_FEE_RECIPIENT)
                    .await
                    .unwrap_or_else(|e| panic!("fcu-reorg read A4 fee recipient: {e}"))
                    .is_some_and(|info| info.balance > U256::zero()),
                "Fork A fee recipient must have non-zero balance before FCU crash"
            );
            for blk in &blocks[4..8] {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("fcu-reorg B import {}: {e}", blk.header.number));
            }
            store
                .wait_for_persistence_idle()
                .await
                .unwrap_or_else(|e| panic!("fcu-reorg pre-FCU idle: {e}"));
            let point = if scenario == "prague_reorg_fcu_before_write_crash" {
                CrashPoint::ForkchoiceBeforeWrite
            } else {
                CrashPoint::ForkchoiceAfterWrite
            };
            failpoint::arm(point, Trigger::AtBlock(5), None);
            let _ = apply_fork_choice_with_deep_reorg(
                &bc,
                blocks[7].hash(),
                genesis_hash,
                genesis_hash,
            )
            .await;
            panic!("prague reorg failpoint {point:?} at B5 did not fire!");
        }
        "amsterdam_reorg_staged_sigkill" => {
            // Fixture layout: [C1, A2, A3, B2, B3, B4] with matching BALs.
            bc.add_block_pipeline_bal(blocks[0].clone(), bals[0].clone().map(Arc::new))
                .unwrap_or_else(|e| panic!("ams import C1: {e}"));
            apply_fork_choice_with_deep_reorg(&bc, blocks[0].hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("ams FCU C1: {e}"));
            store
                .checkpoint_inline_merkle_v2_through(blocks[0].hash())
                .unwrap_or_else(|e| panic!("ams checkpoint C1: {e}"));
            for idx in 1..3 {
                let bal = bals[idx].clone().map(Arc::new);
                bc.add_block_pipeline_bal(blocks[idx].clone(), bal)
                    .unwrap_or_else(|e| panic!("ams A import {idx}: {e}"));
                apply_fork_choice_with_deep_reorg(
                    &bc,
                    blocks[idx].hash(),
                    genesis_hash,
                    genesis_hash,
                )
                .await
                .unwrap_or_else(|e| panic!("ams A FCU {idx}: {e}"));
            }
            assert_eq!(
                store
                    .get_storage_at(3, STORAGE_RW_ADDR, H256::from_low_u64_be(99))
                    .unwrap_or_else(|e| panic!("ams A3 poison slot: {e}")),
                Some(U256::from(0xbad2u64)),
                "Amsterdam Fork A poison slot 99 must be populated before staging Fork B"
            );
            assert!(
                store
                    .get_account_info(3, FORK_A_FEE_RECIPIENT)
                    .await
                    .unwrap_or_else(|e| panic!("ams read A3 fee recipient: {e}"))
                    .is_some_and(|info| info.balance > U256::zero()),
                "Amsterdam Fork A fee recipient must have non-zero balance before staging Fork B"
            );
            for idx in 3..5 {
                let bal = bals[idx].clone().map(Arc::new);
                bc.add_block_pipeline_bal(blocks[idx].clone(), bal)
                    .unwrap_or_else(|e| panic!("ams B partial import {idx}: {e}"));
            }
            store
                .wait_for_persistence_idle()
                .await
                .unwrap_or_else(|e| panic!("ams persistence idle: {e}"));
            emit_ready_and_park_for_sigkill();
        }
        "amsterdam_reorg_fcu_before_write_crash" => {
            // Deterministic crash RIGHT INSIDE Amsterdam canonical `A -> B` FCU selecting B4!
            bc.add_block_pipeline_bal(blocks[0].clone(), bals[0].clone().map(Arc::new))
                .unwrap_or_else(|e| panic!("ams-fcu import C1: {e}"));
            apply_fork_choice_with_deep_reorg(&bc, blocks[0].hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("ams-fcu FCU C1: {e}"));
            store
                .checkpoint_inline_merkle_v2_through(blocks[0].hash())
                .unwrap_or_else(|e| panic!("ams-fcu checkpoint C1: {e}"));
            for idx in 1..3 {
                bc.add_block_pipeline_bal(blocks[idx].clone(), bals[idx].clone().map(Arc::new))
                    .unwrap_or_else(|e| panic!("ams-fcu A import {idx}: {e}"));
                apply_fork_choice_with_deep_reorg(
                    &bc,
                    blocks[idx].hash(),
                    genesis_hash,
                    genesis_hash,
                )
                .await
                .unwrap_or_else(|e| panic!("ams-fcu A FCU {idx}: {e}"));
            }
            assert_eq!(
                store
                    .get_storage_at(3, STORAGE_RW_ADDR, H256::from_low_u64_be(99))
                    .unwrap_or_else(|e| panic!("ams-fcu A3 poison slot: {e}")),
                Some(U256::from(0xbad2u64))
            );
            assert!(
                store
                    .get_account_info(3, FORK_A_FEE_RECIPIENT)
                    .await
                    .unwrap_or_else(|e| panic!("ams-fcu read A3 fee recipient: {e}"))
                    .is_some_and(|info| info.balance > U256::zero()),
                "Amsterdam Fork A fee recipient must have non-zero balance before FCU crash"
            );
            for idx in 3..6 {
                bc.add_block_pipeline_bal(blocks[idx].clone(), bals[idx].clone().map(Arc::new))
                    .unwrap_or_else(|e| panic!("ams-fcu B import {idx}: {e}"));
            }
            store
                .wait_for_persistence_idle()
                .await
                .unwrap_or_else(|e| panic!("ams-fcu pre-FCU idle: {e}"));
            failpoint::arm(CrashPoint::ForkchoiceBeforeWrite, Trigger::AtBlock(4), None);
            let _ = apply_fork_choice_with_deep_reorg(
                &bc,
                blocks[5].hash(),
                genesis_hash,
                genesis_hash,
            )
            .await;
            panic!("amsterdam reorg failpoint ForkchoiceBeforeWrite at B4 did not fire!");
        }
        "sflt_clean_shutdown_at_b34" => {
            // Checkpoint B1 so `durable_head.state_root != EMPTY_TRIE_HASH`, trigger empty SLOAD
            // tracking, then execute 33 more live commits (total 34 >= DEFAULT_AUTO_SFLT_TRIGGER_BLOCKS
            // = 32), wait for `AutoSfltCoordinator` to ACTUALLY attach its in-memory Ribbon filter,
            // and cleanly shut down via `store.shutdown().await` (`flush_for_shutdown()` persists the
            // REAL generation-bound `ethrexdb.dat.sflt` sidecar to disk!).
            bc.add_block_pipeline(blocks[0].clone(), None)
                .unwrap_or_else(|e| panic!("sflt import B1: {e}"));
            apply_fork_choice_with_deep_reorg(&bc, blocks[0].hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("sflt FCU B1: {e}"));
            store
                .checkpoint_inline_merkle_v2_through(blocks[0].hash())
                .unwrap_or_else(|e| panic!("sflt checkpoint B1: {e}"));
            // Explicitly exercise an absent-slot lookup against durable B1 to guarantee
            // `EmptySloadTracker` records >= 1 empty SLOAD miss before block 32 triggers!
            assert_eq!(
                store
                    .get_storage_at(1, STORAGE_RW_ADDR, absent_storage_slot_1())
                    .unwrap_or_else(|e| panic!("sflt empty SLOAD probe: {e}")),
                None
            );
            for blk in &blocks[1..34] {
                // The builder waits for 32 blocks in a row with at least half a second between
                // them, which tells a node that follows the chain from one that catches up.
                tokio::time::sleep(Duration::from_millis(510)).await;
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("sflt clean import {}: {e}", blk.header.number));
                apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                    .await
                    .unwrap_or_else(|e| panic!("sflt clean FCU {}: {e}", blk.header.number));
            }
            // Positive control: wait (bounded 15s) until `AutoSfltCoordinator` actually attaches
            // the in-memory Ribbon filter before `flush_for_shutdown()` persists it to disk!
            let backend = backend_opt
                .as_ref()
                .unwrap_or_else(|| panic!("sflt_clean_shutdown_at_b34 missing backend handle"));
            let deadline = Instant::now() + Duration::from_secs(15);
            let attached_stats = loop {
                if let Some(st) = backend.storage_filter_stats() {
                    break st;
                }
                assert!(
                    Instant::now() < deadline,
                    "AutoSfltCoordinator did not attach an in-memory .sflt filter after 34 live commits"
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            assert!(
                attached_stats.is_ribbon,
                "AutoSfltCoordinator must attach a Ribbon filter (got {attached_stats:?})"
            );
            drop(bc);
            // Shutdown itself seals no further than running checkpoints do, 128 blocks below the
            // tip, and binds the sidecar to whatever is durable: here B34.
            store
                .checkpoint_inline_merkle_v2_through(blocks[33].hash())
                .unwrap_or_else(|e| panic!("sflt checkpoint B34: {e}"));
            store
                .shutdown()
                .await
                .unwrap_or_else(|e| panic!("sflt clean shutdown: {e}"));
        }
        "sflt_sigkill_at_b38" => {
            // Reopen after B34 clean shutdown (must reload `.sflt` & `.lidx` cleanly!), advance
            // B35..B38, checkpoint B36 (advancing durable generation past B34!), FCU B38 -> SIGKILL!
            let backend = backend_opt
                .as_ref()
                .unwrap_or_else(|| panic!("sflt_sigkill_at_b38 missing backend handle"));
            assert!(
                backend.storage_filter_stats().is_some(),
                "sflt_sigkill_at_b38 child must reload bound B34 .sflt sidecar on startup"
            );
            assert!(
                backend.leaf_directory_stats().is_some(),
                "sflt_sigkill_at_b38 child must reload bound B34 .lidx sidecar on startup"
            );
            for blk in &blocks[34..38] {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("sflt kill import {}: {e}", blk.header.number));
                apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                    .await
                    .unwrap_or_else(|e| panic!("sflt kill FCU {}: {e}", blk.header.number));
                if blk.header.number == 36 {
                    store
                        .checkpoint_inline_merkle_v2_through(blk.hash())
                        .unwrap_or_else(|e| panic!("sflt checkpoint B36: {e}"));
                }
            }
            store
                .wait_for_persistence_idle()
                .await
                .unwrap_or_else(|e| panic!("sflt persistence idle: {e}"));
            emit_ready_and_park_for_sigkill();
        }
        other => panic!("unknown child scenario: {other}"),
    }
}

/// Test 1 (`P0.G4`): Repeated real OS `SIGKILL` pre-checkpoint & deterministic
/// `BlockDataBeforeWrite` mid-commit kill-restart storm (3 kill/restart cycles on the SAME
/// on-disk `EthrexDbHybrid` datadir), verifying Two-DB head reconciliation (`ReplayableLag` +
/// `Rewound`), `verify_inline_merkle_v2()`, full `0..=12` canonical header/body/hash-index rows,
/// independent Prague semantic assertions, post-shutdown cold-reopen replay, and 100%
/// bit-identical convergence at `B12` vs an unkilled `in-memory MPT` reference store.
#[tokio::test]
async fn hybrid_sigkill_mid_commit_and_repeated_kill_restart_storm() {
    assert_no_external_storage_path_overrides();
    let (
        genesis,
        genesis_header,
        blocks,
        watched_accounts,
        watched_slots,
        deployed_child,
        create2_b4_child,
    ) = build_prague_12_block_chain().await;
    let genesis_hash = genesis_header.hash();

    // 1. Unkilled in-memory MPT reference executing B1..B12 cleanly.
    let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
    let mut serial_mpt_store = Store::new_with_config(
        serial_mpt_dir.path(),
        EngineType::InMemory,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open in-memory MPT: {e}"));
    serial_mpt_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init in-memory MPT: {e}"));
    let serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone());
    for blk in &blocks {
        serial_mpt_bc
            .add_block_pipeline(blk.clone(), None)
            .unwrap_or_else(|e| panic!("serial_mpt import B{}: {e}", blk.header.number));
        apply_fork_choice_with_deep_reorg(&serial_mpt_bc, blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("serial_mpt FCU B{}: {e}", blk.header.number));
    }
    let serial_mpt_b12 = capture_persisted_snapshot(
        &serial_mpt_store,
        &blocks[11],
        &watched_accounts,
        &watched_slots,
    )
    .await;

    // Independent Prague semantic controls on the corpus (proving CREATE2 + EIP-6780 SELFDESTRUCT,
    // swept funds, withdrawals, and deployed child code actually executed, not silent shared failure!).
    let expected_w1_gwei: u128 = (1u128..=12)
        .filter(|s| s % 2 == 1)
        .map(|s| 1_000_000 + s)
        .sum();
    let expected_w2_gwei: u128 = (1u128..=12)
        .filter(|s| s % 2 == 0)
        .map(|s| 1_000_000 + s)
        .sum();
    assert_eq!(
        serial_mpt_b12.accounts[&WITHDRAWAL_ADDR_1]
            .as_ref()
            .map(|a| a.balance),
        Some(U256::from(expected_w1_gwei * GWEI)),
        "WITHDRAWAL_ADDR_1 must hold exact cumulative odd-block withdrawals"
    );
    assert_eq!(
        serial_mpt_b12.accounts[&WITHDRAWAL_ADDR_2]
            .as_ref()
            .map(|a| a.balance),
        Some(U256::from(expected_w2_gwei * GWEI)),
        "WITHDRAWAL_ADDR_2 must hold exact cumulative even-block withdrawals"
    );
    // B4 swept 50_000 via CREATE2+SELFDESTRUCT; blocks 3,5,8,10,12 swept 10_000 each via CREATE+SELFDESTRUCT.
    let expected_swept = U256::from(50_000u64 + 5 * 10_000u64);
    assert_eq!(
        serial_mpt_b12.accounts[&SWEEP_BENEFICIARY]
            .as_ref()
            .map(|a| a.balance),
        Some(expected_swept),
        "SWEEP_BENEFICIARY must receive exact swept CREATE2 + CREATE EIP-6780 SELFDESTRUCT funds"
    );
    assert!(
        serial_mpt_b12.accounts[&create2_b4_child].is_none(),
        "same-tx CREATE2 + EIP-6780 SELFDESTRUCT child must be deleted from post-state"
    );

    let fixture_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("fixture tempdir: {e}"));
    let fixture_path = fixture_dir.path().join("prague_12.rlp");
    write_fixture_bundle(&fixture_path, &blocks, &vec![None; blocks.len()]);

    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("edb tempdir: {e}"));

    // Cycle 1: real OS SIGKILL at B4 with durable checkpoint at B2 -> ReplayableLag(2, 4) -> Rewound(4->2).
    spawn_and_sigkill_at_ready("storm_cycle1_kill_at_b4", edb_dir.path(), &fixture_path);
    {
        let mut store = Store::new_with_config(
            edb_dir.path(),
            EngineType::EthrexDbPureRust,
            small_store_config(),
        )
        .unwrap_or_else(|e| panic!("cycle1 reopen: {e}"));
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("cycle1 reopen init: {e}"));
        assert_eq!(
            store.inline_merkle_v2_durable_head_block(),
            Some((2, blocks[1].hash(), blocks[1].header.state_root)),
            "cycle1 EthrexDB durable head must be B2"
        );
        assert_ethrexdb_full_merkle_root("cycle1 durable B2", &store, blocks[1].header.state_root);
        assert_eq!(
            store
                .get_latest_block_number()
                .unwrap_or_else(|e| panic!("cycle1 latest: {e}")),
            4
        );
        assert_eq!(
            store
                .reconcile_v2_head_on_startup(false)
                .unwrap_or_else(|e| panic!("cycle1 reconcile(false): {e}")),
            V2StartupReconcileOutcome::ReplayableLag {
                durable_number: 2,
                rocks_latest: 4,
            }
        );
        assert_eq!(
            store
                .reconcile_v2_head_on_startup(true)
                .unwrap_or_else(|e| panic!("cycle1 reconcile(true): {e}")),
            V2StartupReconcileOutcome::Rewound {
                from_latest: 4,
                to_number: 2,
                to_hash: blocks[1].hash(),
            }
        );
        assert_eq!(
            store
                .get_latest_block_number()
                .unwrap_or_else(|e| panic!("cycle1 latest after rewind: {e}")),
            2
        );
        assert_eq!(
            store
                .get_canonical_block_hash_sync(3)
                .unwrap_or_else(|e| panic!("cycle1 canon 3 after rewind: {e}")),
            None
        );
        store
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("cycle1 shutdown: {e}"));
    }

    // Cycle 2: real OS SIGKILL at B8 with durable checkpoint at B6 -> ReplayableLag(6, 8) -> Rewound(8->6).
    spawn_and_sigkill_at_ready("storm_cycle2_kill_at_b8", edb_dir.path(), &fixture_path);
    {
        let mut store = Store::new_with_config(
            edb_dir.path(),
            EngineType::EthrexDbPureRust,
            small_store_config(),
        )
        .unwrap_or_else(|e| panic!("cycle2 reopen: {e}"));
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("cycle2 reopen init: {e}"));
        assert_eq!(
            store.inline_merkle_v2_durable_head_block(),
            Some((6, blocks[5].hash(), blocks[5].header.state_root)),
            "cycle2 EthrexDB durable head must be B6"
        );
        assert_ethrexdb_full_merkle_root("cycle2 durable B6", &store, blocks[5].header.state_root);
        assert_eq!(
            store
                .reconcile_v2_head_on_startup(false)
                .unwrap_or_else(|e| panic!("cycle2 reconcile(false): {e}")),
            V2StartupReconcileOutcome::ReplayableLag {
                durable_number: 6,
                rocks_latest: 8,
            }
        );
        assert_eq!(
            store
                .reconcile_v2_head_on_startup(true)
                .unwrap_or_else(|e| panic!("cycle2 reconcile(true): {e}")),
            V2StartupReconcileOutcome::Rewound {
                from_latest: 8,
                to_number: 6,
                to_hash: blocks[5].hash(),
            }
        );
        store
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("cycle2 shutdown: {e}"));
    }

    // Cycle 3: deterministic mid-commit crash RIGHT INSIDE B10's `BlockDataBeforeWrite` write path!
    spawn_and_expect_failpoint_abort(
        "storm_cycle3_mid_commit_failpoint",
        edb_dir.path(),
        &fixture_path,
        CrashPoint::BlockDataBeforeWrite,
        10,
    );
    {
        let mut store = Store::new_with_config(
            edb_dir.path(),
            EngineType::EthrexDbPureRust,
            small_store_config(),
        )
        .unwrap_or_else(|e| panic!("cycle3 reopen: {e}"));
        // Inspect the raw chain history state BEFORE `add_initial_state()` / `anchor_to_durable_head()`
        // repairs anything: B7..B9 MUST be durably flushed while the interrupted B10 batch MUST
        // NOT have committed!
        assert_eq!(
            store
                .read_flushed_upto_opt()
                .unwrap_or_else(|e| panic!("cycle3 pre-anchor flushed_upto: {e}")),
            Some(9),
            "cycle3 pre-anchor flushed_upto must be exactly 9 (B10 aborted before write)"
        );
        assert_eq!(
            store
                .get_block_header(9)
                .unwrap_or_else(|e| panic!("cycle3 pre-anchor B9 header: {e}")),
            Some(blocks[8].header.clone()),
            "cycle3 pre-anchor B9 header must be durably persisted"
        );
        assert!(
            store
                .get_block_body_by_hash_sync(blocks[9].hash())
                .unwrap_or_else(|e| panic!("cycle3 pre-anchor B10 body by hash: {e}"))
                .is_none(),
            "cycle3 interrupted B10 body must NOT be committed in BODIES after BlockDataBeforeWrite abort"
        );
        assert!(
            store
                .get_block_header_by_hash(blocks[9].hash())
                .unwrap_or_else(|e| panic!("cycle3 pre-anchor B10 header by hash: {e}"))
                .is_none(),
            "cycle3 interrupted B10 header must NOT be committed in HEADERS after BlockDataBeforeWrite abort"
        );
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("cycle3 reopen init: {e}"));
        assert_eq!(
            store.inline_merkle_v2_durable_head_block(),
            Some((6, blocks[5].hash(), blocks[5].header.state_root)),
            "mid-commit crash during B10 write must preserve B6 durable head intact"
        );
        assert_ethrexdb_full_merkle_root(
            "cycle3 recovered B6",
            &store,
            blocks[5].header.state_root,
        );
        assert_eq!(
            store
                .reconcile_v2_head_on_startup(true)
                .unwrap_or_else(|e| panic!("cycle3 reconcile: {e}")),
            V2StartupReconcileOutcome::Rewound {
                from_latest: 9,
                to_number: 6,
                to_hash: blocks[5].hash(),
            },
            "cycle3 must rewind chain history from exact pre-crash durable B9 back to EthrexDB durable B6"
        );
        assert_eq!(
            store
                .get_latest_block_number()
                .unwrap_or_else(|e| panic!("cycle3 recovered latest: {e}")),
            6
        );
        assert_full_canonical_chain_persisted(&store, &genesis_header, &blocks[..6]).await;

        // Replay B7..B12 and assert 100% bit-identical convergence vs unkilled in-memory MPT!
        let bc = Blockchain::default_with_store(store.clone());
        for blk in &blocks[6..12] {
            bc.add_block_pipeline(blk.clone(), None)
                .unwrap_or_else(|e| panic!("cycle3 replay B{}: {e}", blk.header.number));
            apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("cycle3 replay FCU B{}: {e}", blk.header.number));
        }
        assert_full_canonical_chain_persisted(&store, &genesis_header, &blocks).await;
        let edb_b12 =
            capture_persisted_snapshot(&store, &blocks[11], &watched_accounts, &watched_slots)
                .await;
        assert_eq!(
            edb_b12, serial_mpt_b12,
            "EthrexDbHybrid after 2 SIGKILLs + B10 mid-commit crash diverged from unkilled in-memory MPT!"
        );
        assert_ethrexdb_code_slab_attached("storm B12", edb_dir.path(), &store);
        let cf_code = code_factory_code();
        let child_code = deployed_child_runtime_code();
        let c2_code = create2_and_selfdestruct_code();
        assert_code_and_metadata_parity(
            "storm B12 vs in-memory MPT",
            &store,
            &serial_mpt_store,
            &[
                (
                    "code_factory",
                    ethrex_common::utils::keccak(&cf_code),
                    cf_code.as_ref(),
                ),
                (
                    "deployed_child",
                    ethrex_common::utils::keccak(&child_code),
                    child_code.as_slice(),
                ),
                (
                    "create2_destruct",
                    ethrex_common::utils::keccak(&c2_code),
                    c2_code.as_ref(),
                ),
            ],
            &[ABSENT_CODE_HASH],
        );
        assert_eq!(
            edb_b12.accounts[&deployed_child]
                .as_ref()
                .map(|a| a.code_hash),
            Some(ethrex_common::utils::keccak(deployed_child_runtime_code()))
        );
        assert_eq!(store.ira_pin_counts(), (0, 0));

        drop(bc);
        store
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("cycle3 shutdown: {e}"));
    }

    // Final cold-reopen verification after the 3-cycle crash storm + clean shutdown, which leaves
    // B7..B12 canonical but unsealed so that they can still be reorged: verify `ReplayableLag`, the
    // replay of those blocks from disk, full `verify_inline_merkle_v2()`, ALL 0..=12 canonical
    // rows, and B12 snapshot!
    {
        let mut reopened = Store::new_with_config(
            edb_dir.path(),
            EngineType::EthrexDbPureRust,
            small_store_config(),
        )
        .unwrap_or_else(|e| panic!("post-storm cold reopen: {e}"));
        reopened
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("post-storm reopen init: {e}"));
        assert_eq!(
            reopened
                .reconcile_v2_head_on_startup(false)
                .unwrap_or_else(|e| panic!("post-storm reopen reconcile: {e}")),
            V2StartupReconcileOutcome::ReplayableLag {
                durable_number: 6,
                rocks_latest: 12,
            }
        );
        let bc = Blockchain::default_with_store(reopened.clone());
        for number in 7..=12 {
            let block = reopened
                .get_block_by_number(number)
                .await
                .unwrap_or_else(|e| panic!("post-storm read B{number}: {e}"))
                .unwrap_or_else(|| panic!("post-storm missing B{number}"));
            bc.add_block_pipeline(block, None)
                .unwrap_or_else(|e| panic!("post-storm replay B{number}: {e}"));
        }
        assert_eq!(reopened.inline_merkle_v2_rollback_floor(), Some(6));
        drop(bc);
        reopened
            .checkpoint_inline_merkle_v2_through(blocks[11].hash())
            .unwrap_or_else(|e| panic!("post-storm checkpoint B12: {e}"));
        assert_ethrexdb_full_merkle_root(
            "post-storm cold reopen B12",
            &reopened,
            blocks[11].header.state_root,
        );
        assert_full_canonical_chain_persisted(&reopened, &genesis_header, &blocks).await;
        let reopened_b12 =
            capture_persisted_snapshot(&reopened, &blocks[11], &watched_accounts, &watched_slots)
                .await;
        assert_eq!(
            reopened_b12, serial_mpt_b12,
            "post-storm cold-reopened EthrexDbHybrid diverged from unkilled in-memory MPT!"
        );
        reopened
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("post-storm reopen shutdown: {e}"));
    }

    drop(serial_mpt_bc);
    serial_mpt_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("serial_mpt shutdown: {e}"));
}

/// Test 2 (`P0.G4`): Real OS `SIGKILL` staged-competing-branch crash AND deterministic in-progress
/// canonical `A -> B` FCU reorg crashes (`ForkchoiceBeforeWrite` on Prague & Amsterdam +
/// `ForkchoiceAfterWrite` on Prague) across BOTH Prague (`C1 -> A2..A4` -> `C1 -> B2..B5`) AND
/// Amsterdam BAL (`C1 -> A2..A3` -> `C1 -> B2..B4`), verifying poison-state cleanup, independent
/// Prague semantic invariants (`CREATE2`, `SELFDESTRUCT`, `EIP-7702`, withdrawals),
/// `verify_inline_merkle_v2()`, and persisted BAL parity on BOTH `EthrexDbHybrid` and `in-memory MPT`!
#[tokio::test]
async fn hybrid_sigkill_mid_reorg_prague_and_amsterdam_convergence() {
    assert_no_external_storage_path_overrides();

    // --- Part 2a: Prague reorg crashes (staged SIGKILL + FCU BeforeWrite + FCU AfterWrite) ---
    {
        let corpus = build_prague_reorg_forks().await;
        let genesis_hash = corpus.genesis_header.hash();
        let mut canon_b_chain = Vec::with_capacity(5);
        canon_b_chain.push(corpus.c1.clone());
        canon_b_chain.extend(corpus.fork_b.iter().cloned());

        let serial_mpt_dir =
            tempfile::tempdir().unwrap_or_else(|e| panic!("prague serial_mpt tempdir: {e}"));
        let mut serial_mpt_store = Store::new_with_config(
            serial_mpt_dir.path(),
            EngineType::InMemory,
            small_store_config(),
        )
        .unwrap_or_else(|e| panic!("open prague in-memory MPT: {e}"));
        serial_mpt_store
            .add_initial_state(corpus.genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("init prague in-memory MPT: {e}"));
        let serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone());
        for blk in &canon_b_chain {
            serial_mpt_bc
                .add_block_pipeline(blk.clone(), None)
                .unwrap_or_else(|e| panic!("serial_mpt B{}: {e}", blk.header.number));
            apply_fork_choice_with_deep_reorg(
                &serial_mpt_bc,
                blk.hash(),
                genesis_hash,
                genesis_hash,
            )
            .await
            .unwrap_or_else(|e| panic!("serial_mpt FCU B{}: {e}", blk.header.number));
        }
        let serial_mpt_b5 = capture_persisted_snapshot(
            &serial_mpt_store,
            &corpus.fork_b[3],
            &corpus.watched_accounts,
            &corpus.watched_slots,
        )
        .await;

        // Independent Prague semantic controls on Fork B5:
        // - 4x 25_000 wei swept via CREATE2 + EIP-6780 SELFDESTRUCT PLUS 1_000 wei swept by
        //   PREEXISTING_DESTRUCT_ADDR (EIP-6780 preserves preexisting contract code while sweeping
        //   balance) -> SWEEP_BENEFICIARY == 101_000
        // - CREATE2 B2 child deleted from state; PREEXISTING_DESTRUCT_ADDR preserved with balance == 0
        // - EIP-7702 delegated account holds `0xef0100 || deployed_child` code and nonce == 1
        // - WITHDRAWAL_ADDR_1 holds exact sum of B2..B5 withdrawals
        assert_eq!(
            serial_mpt_b5.accounts[&SWEEP_BENEFICIARY]
                .as_ref()
                .map(|a| a.balance),
            Some(U256::from(4 * 25_000u64 + 1_000u64)),
            "Fork B5 SWEEP_BENEFICIARY must receive exact 4x25_000 CREATE2+SELFDESTRUCT + 1_000 preexisting EIP-6780 sweep"
        );
        let preexisting_info = serial_mpt_b5.accounts[&PREEXISTING_DESTRUCT_ADDR]
            .as_ref()
            .unwrap_or_else(|| {
                panic!("EIP-6780 preexisting SELFDESTRUCT contract must remain in state")
            });
        assert_eq!(
            preexisting_info.balance,
            U256::zero(),
            "EIP-6780 preexisting SELFDESTRUCT contract balance must be swept to 0"
        );
        assert_ne!(
            preexisting_info.code_hash,
            *ethrex_common::constants::EMPTY_KECCAK_HASH,
            "EIP-6780 preexisting SELFDESTRUCT contract code must be preserved"
        );
        assert!(
            serial_mpt_b5.accounts[&corpus.create2_b2_child].is_none(),
            "Fork B2 CREATE2+SELFDESTRUCT child must not exist in post-state"
        );
        let expected_designator = eip7702_designator(corpus.deployed_child);
        let delegated_info = serial_mpt_b5.accounts[&corpus.delegated_addr]
            .as_ref()
            .unwrap_or_else(|| panic!("delegated account missing"));
        assert_eq!(
            delegated_info.nonce, 1,
            "EIP-7702 authority nonce must increment to 1"
        );
        assert_eq!(
            delegated_info.code_hash,
            ethrex_common::utils::keccak(&expected_designator),
            "EIP-7702 delegated account must have exact delegation designator code_hash"
        );
        let expected_b_wd_gwei: u128 = (1u128..=4).map(|s| 500_000 + s).sum();
        assert_eq!(
            serial_mpt_b5.accounts[&WITHDRAWAL_ADDR_1]
                .as_ref()
                .map(|a| a.balance),
            Some(U256::from(expected_b_wd_gwei * GWEI)),
            "Fork B5 WITHDRAWAL_ADDR_1 must hold exact cumulative withdrawals"
        );

        let fixture_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("fixture dir: {e}"));
        let fixture_path = fixture_dir.path().join("prague_reorg.rlp");
        let mut all_blocks = Vec::with_capacity(8);
        all_blocks.push(corpus.c1.clone());
        all_blocks.extend(corpus.fork_a.iter().cloned());
        all_blocks.extend(corpus.fork_b.iter().cloned());
        write_fixture_bundle(&fixture_path, &all_blocks, &vec![None; all_blocks.len()]);

        // Exercise ALL THREE crash windows on Prague reorg:
        // (1) Real OS SIGKILL after staging partial Fork B (B2, B3) while Fork A (A4) is canonical
        // (2) Deterministic failpoint `ForkchoiceBeforeWrite` mid-A->B FCU selecting B5
        // (3) Deterministic failpoint `ForkchoiceAfterWrite` right after chain history switched to B5
        for mode in [
            "prague_reorg_staged_sigkill",
            "prague_reorg_fcu_before_write_crash",
            "prague_reorg_fcu_after_write_crash",
        ] {
            let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{mode} tempdir: {e}"));
            match mode {
                "prague_reorg_staged_sigkill" => {
                    spawn_and_sigkill_at_ready(mode, edb_dir.path(), &fixture_path);
                }
                "prague_reorg_fcu_before_write_crash" => {
                    spawn_and_expect_failpoint_abort(
                        mode,
                        edb_dir.path(),
                        &fixture_path,
                        CrashPoint::ForkchoiceBeforeWrite,
                        5,
                    );
                }
                "prague_reorg_fcu_after_write_crash" => {
                    spawn_and_expect_failpoint_abort(
                        mode,
                        edb_dir.path(),
                        &fixture_path,
                        CrashPoint::ForkchoiceAfterWrite,
                        5,
                    );
                }
                _ => unreachable!(),
            }

            let mut store = Store::new_with_config(
                edb_dir.path(),
                EngineType::EthrexDbPureRust,
                small_store_config(),
            )
            .unwrap_or_else(|e| panic!("{mode} reopen: {e}"));
            store
                .add_initial_state(corpus.genesis.clone())
                .await
                .unwrap_or_else(|e| panic!("{mode} reopen init: {e}"));
            assert_eq!(
                store.inline_merkle_v2_durable_head_block(),
                Some((1, corpus.c1.hash(), corpus.c1.header.state_root)),
                "{mode}: EthrexDB durable head must point at common ancestor C1"
            );
            assert_ethrexdb_full_merkle_root(
                &format!("{mode} durable C1"),
                &store,
                corpus.c1.header.state_root,
            );
            let expected_from_latest = if mode == "prague_reorg_fcu_after_write_crash" {
                5
            } else {
                4
            };
            assert_eq!(
                store
                    .get_latest_block_number()
                    .unwrap_or_else(|e| panic!("{mode} latest before reconcile: {e}")),
                expected_from_latest
            );
            // Assert the COMPLETE pre-rewind canonical fork identity (catching any partial canonical switch!).
            let expected_pre_rewind: Vec<(u64, H256)> =
                if mode == "prague_reorg_fcu_after_write_crash" {
                    vec![
                        (1, corpus.c1.hash()),
                        (2, corpus.fork_b[0].hash()),
                        (3, corpus.fork_b[1].hash()),
                        (4, corpus.fork_b[2].hash()),
                        (5, corpus.fork_b[3].hash()),
                    ]
                } else {
                    vec![
                        (1, corpus.c1.hash()),
                        (2, corpus.fork_a[0].hash()),
                        (3, corpus.fork_a[1].hash()),
                        (4, corpus.fork_a[2].hash()),
                    ]
                };
            for (h, expected_hash) in expected_pre_rewind {
                assert_eq!(
                    store
                        .get_canonical_block_hash_sync(h)
                        .unwrap_or_else(|e| panic!("{mode} pre-rewind canon {h}: {e}")),
                    Some(expected_hash),
                    "{mode}: unexpected pre-rewind canonical hash at height {h}"
                );
            }
            assert_eq!(
                store
                    .reconcile_v2_head_on_startup(true)
                    .unwrap_or_else(|e| panic!("{mode} reconcile: {e}")),
                V2StartupReconcileOutcome::Rewound {
                    from_latest: expected_from_latest,
                    to_number: 1,
                    to_hash: corpus.c1.hash(),
                }
            );
            assert_eq!(
                store
                    .get_canonical_block_hash_sync(2)
                    .unwrap_or_else(|e| panic!("{mode} canon 2 after rewind: {e}")),
                None
            );

            let bc = Blockchain::default_with_store(store.clone());
            for blk in &corpus.fork_b {
                bc.add_block_pipeline(blk.clone(), None)
                    .unwrap_or_else(|e| panic!("{mode} converge B{}: {e}", blk.header.number));
            }
            apply_fork_choice_with_deep_reorg(
                &bc,
                corpus.fork_b[3].hash(),
                genesis_hash,
                genesis_hash,
            )
            .await
            .unwrap_or_else(|e| panic!("{mode} converge FCU B5: {e}"));

            assert_full_canonical_chain_persisted(&store, &corpus.genesis_header, &canon_b_chain)
                .await;
            let edb_b5 = capture_persisted_snapshot(
                &store,
                &corpus.fork_b[3],
                &corpus.watched_accounts,
                &corpus.watched_slots,
            )
            .await;
            assert_eq!(
                edb_b5, serial_mpt_b5,
                "{mode}: post-crash Prague reorg diverged from clean in-memory MPT Fork B!"
            );
            assert_eq!(
                edb_b5.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(99))],
                None,
                "{mode}: Fork A poison slot 99 leaked across reorg crash!"
            );
            assert!(
                edb_b5.accounts[&FORK_A_FEE_RECIPIENT].is_none(),
                "{mode}: Fork A fee recipient leaked across reorg crash!"
            );
            assert_ethrexdb_code_slab_attached(mode, edb_dir.path(), &store);
            let cf_code = code_factory_code();
            let child_code = deployed_child_runtime_code();
            assert_code_and_metadata_parity(
                &format!("{mode} vs in-memory MPT"),
                &store,
                &serial_mpt_store,
                &[
                    (
                        "code_factory",
                        ethrex_common::utils::keccak(&cf_code),
                        cf_code.as_ref(),
                    ),
                    (
                        "deployed_child",
                        ethrex_common::utils::keccak(&child_code),
                        child_code.as_slice(),
                    ),
                    (
                        "eip7702_designator",
                        ethrex_common::utils::keccak(&expected_designator),
                        expected_designator.as_slice(),
                    ),
                ],
                &[ABSENT_CODE_HASH],
            );
            store
                .checkpoint_inline_merkle_v2_through(corpus.fork_b[3].hash())
                .unwrap_or_else(|e| panic!("{mode} checkpoint B5: {e}"));
            assert_ethrexdb_full_merkle_root(
                &format!("{mode} final B5"),
                &store,
                corpus.fork_b[3].header.state_root,
            );
            assert_eq!(store.ira_pin_counts(), (0, 0));

            drop(bc);
            store
                .shutdown()
                .await
                .unwrap_or_else(|e| panic!("{mode} shutdown: {e}"));
        }

        drop(serial_mpt_bc);
        serial_mpt_store
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("prague serial_mpt shutdown: {e}"));
    }

    // --- Part 2b: Amsterdam BAL reorg crashes (staged SIGKILL + FCU BeforeWrite mid-A->B!) ---
    {
        let corpus = build_amsterdam_reorg_forks().await;
        let genesis_hash = corpus.genesis_header.hash();
        let mut canon_b_chain = Vec::with_capacity(4);
        canon_b_chain.push(corpus.c1.clone());
        canon_b_chain.extend(corpus.fork_b.iter().cloned());
        let canon_b_blocks: Vec<Block> = canon_b_chain.iter().map(|(b, _)| b.clone()).collect();

        let serial_mpt_dir =
            tempfile::tempdir().unwrap_or_else(|e| panic!("ams serial_mpt tempdir: {e}"));
        let mut serial_mpt_store = Store::new_with_config(
            serial_mpt_dir.path(),
            EngineType::InMemory,
            small_store_config(),
        )
        .unwrap_or_else(|e| panic!("open ams in-memory MPT: {e}"));
        serial_mpt_store
            .add_initial_state(corpus.genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("init ams in-memory MPT: {e}"));
        let serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone());
        for (blk, bal) in &canon_b_chain {
            serial_mpt_bc
                .add_block_pipeline_bal(blk.clone(), Some(Arc::new(bal.clone())))
                .unwrap_or_else(|e| panic!("serial_mpt ams B{}: {e}", blk.header.number));
            apply_fork_choice_with_deep_reorg(
                &serial_mpt_bc,
                blk.hash(),
                genesis_hash,
                genesis_hash,
            )
            .await
            .unwrap_or_else(|e| panic!("serial_mpt ams FCU B{}: {e}", blk.header.number));
        }
        let serial_mpt_b4 = capture_persisted_snapshot(
            &serial_mpt_store,
            &corpus.fork_b[2].0,
            &corpus.watched_accounts,
            &corpus.watched_slots,
        )
        .await;
        // Verify in-memory MPT itself persisted every canonical BAL (non-vacuous reference parity!).
        for (blk, expected_bal) in &canon_b_chain {
            assert_eq!(
                serial_mpt_store
                    .get_block_access_list(blk.hash())
                    .unwrap_or_else(|e| panic!("serial_mpt get BAL B{}: {e}", blk.header.number)),
                Some(expected_bal.clone())
            );
        }

        let fixture_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("ams fixture dir: {e}"));
        let fixture_path = fixture_dir.path().join("ams_reorg.rlp");
        let mut all_blocks = Vec::with_capacity(6);
        let mut all_bals = Vec::with_capacity(6);
        for (blk, bal) in std::iter::once(&corpus.c1)
            .chain(corpus.fork_a.iter())
            .chain(corpus.fork_b.iter())
        {
            all_blocks.push(blk.clone());
            all_bals.push(Some(bal.clone()));
        }
        write_fixture_bundle(&fixture_path, &all_blocks, &all_bals);

        for mode in [
            "amsterdam_reorg_staged_sigkill",
            "amsterdam_reorg_fcu_before_write_crash",
        ] {
            let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{mode} tempdir: {e}"));
            if mode == "amsterdam_reorg_staged_sigkill" {
                spawn_and_sigkill_at_ready(mode, edb_dir.path(), &fixture_path);
            } else {
                spawn_and_expect_failpoint_abort(
                    mode,
                    edb_dir.path(),
                    &fixture_path,
                    CrashPoint::ForkchoiceBeforeWrite,
                    4,
                );
            }

            let mut store = Store::new_with_config(
                edb_dir.path(),
                EngineType::EthrexDbPureRust,
                small_store_config(),
            )
            .unwrap_or_else(|e| panic!("{mode} reopen: {e}"));
            store
                .add_initial_state(corpus.genesis.clone())
                .await
                .unwrap_or_else(|e| panic!("{mode} reopen init: {e}"));
            assert_eq!(
                store.inline_merkle_v2_durable_head_block(),
                Some((1, corpus.c1.0.hash(), corpus.c1.0.header.state_root)),
                "{mode}: Amsterdam EthrexDB durable head must point at common ancestor C1"
            );
            assert_ethrexdb_full_merkle_root(
                &format!("{mode} durable C1"),
                &store,
                corpus.c1.0.header.state_root,
            );
            // Verify COMPLETE pre-rewind Fork A canonical identity (1..=3) before rewind!
            for (h, expected_hash) in [
                (1u64, corpus.c1.0.hash()),
                (2u64, corpus.fork_a[0].0.hash()),
                (3u64, corpus.fork_a[1].0.hash()),
            ] {
                assert_eq!(
                    store
                        .get_canonical_block_hash_sync(h)
                        .unwrap_or_else(|e| panic!("{mode} pre-rewind canon {h}: {e}")),
                    Some(expected_hash),
                    "{mode}: unexpected Amsterdam pre-rewind canonical hash at height {h}"
                );
            }
            assert_eq!(
                store
                    .reconcile_v2_head_on_startup(true)
                    .unwrap_or_else(|e| panic!("{mode} reconcile: {e}")),
                V2StartupReconcileOutcome::Rewound {
                    from_latest: 3,
                    to_number: 1,
                    to_hash: corpus.c1.0.hash(),
                }
            );
            // Inspect ALL staged Fork B BALs BEFORE replaying Fork B (B2..B3 for staged SIGKILL,
            // B2..B4 including B4 for ForkchoiceBeforeWrite)!
            let staged_len = if mode == "amsterdam_reorg_fcu_before_write_crash" {
                3
            } else {
                2
            };
            for (staged_blk, staged_bal) in &corpus.fork_b[0..staged_len] {
                assert_eq!(
                    store
                        .get_block_access_list(staged_blk.hash())
                        .unwrap_or_else(|e| {
                            panic!(
                                "{mode}: read pre-replay staged BAL B{}: {e}",
                                staged_blk.header.number
                            )
                        }),
                    Some(staged_bal.clone()),
                    "{mode}: staged B{} BAL must already be intact on disk after crash before replay",
                    staged_blk.header.number
                );
            }

            let bc = Blockchain::default_with_store(store.clone());
            for (blk, bal) in &corpus.fork_b {
                bc.add_block_pipeline_bal(blk.clone(), Some(Arc::new(bal.clone())))
                    .unwrap_or_else(|e| panic!("{mode} converge B{}: {e}", blk.header.number));
            }
            apply_fork_choice_with_deep_reorg(
                &bc,
                corpus.fork_b[2].0.hash(),
                genesis_hash,
                genesis_hash,
            )
            .await
            .unwrap_or_else(|e| panic!("{mode} converge FCU B4: {e}"));

            assert_full_canonical_chain_persisted(&store, &corpus.genesis_header, &canon_b_blocks)
                .await;
            let edb_b4 = capture_persisted_snapshot(
                &store,
                &corpus.fork_b[2].0,
                &corpus.watched_accounts,
                &corpus.watched_slots,
            )
            .await;
            assert_eq!(
                edb_b4, serial_mpt_b4,
                "{mode}: post-crash Amsterdam BAL reorg diverged from clean in-memory MPT Fork B!"
            );
            assert_eq!(
                edb_b4.storage[&(STORAGE_RW_ADDR, H256::from_low_u64_be(99))],
                None
            );
            assert!(edb_b4.accounts[&FORK_A_FEE_RECIPIENT].is_none());
            for (blk, expected_bal) in &canon_b_chain {
                let edb_bal = store
                    .get_block_access_list(blk.hash())
                    .unwrap_or_else(|e| panic!("{mode} get BAL B{}: {e}", blk.header.number));
                let serial_mpt_bal = serial_mpt_store
                    .get_block_access_list(blk.hash())
                    .unwrap_or_else(|e| panic!("serial_mpt get BAL B{}: {e}", blk.header.number));
                assert_eq!(edb_bal, Some(expected_bal.clone()));
                assert_eq!(edb_bal, serial_mpt_bal);
            }
            store
                .checkpoint_inline_merkle_v2_through(corpus.fork_b[2].0.hash())
                .unwrap_or_else(|e| panic!("{mode} checkpoint B4: {e}"));
            assert_ethrexdb_full_merkle_root(
                &format!("{mode} final B4"),
                &store,
                corpus.fork_b[2].0.header.state_root,
            );
            assert_eq!(store.ira_pin_counts(), (0, 0));

            drop(bc);
            store
                .shutdown()
                .await
                .unwrap_or_else(|e| panic!("{mode} shutdown: {e}"));
        }

        drop(serial_mpt_bc);
        serial_mpt_store
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("ams serial_mpt shutdown: {e}"));
    }
}

/// Test 3 (`P0.G4`): Genuine `AutoSfltCoordinator` activation + clean `shutdown()`
/// (`flush_for_shutdown()` 0-block gap + real `.sflt` & `.lidx` positive-control reload),
/// same-generation B34 in-place 1-bit CRC payload flip -> detachment + clean restore re-attachment,
/// followed by real OS `SIGKILL` advancing durable head to B36, stale-generation B34 `.sflt`
/// rejection against B36, truncated `.lidx` -> rebuild + same-generation B36 cold-reopen reuse,
/// and orphaned `ethrexdb.dat.sflt.tmp` cleanup.
#[tokio::test]
async fn hybrid_sigkill_auto_sflt_and_corrupt_sidecars_fail_closed_recovery() {
    assert_no_external_storage_path_overrides();
    let (genesis, genesis_header, blocks, watched_accounts, watched_slots, deployed_child) =
        build_40_block_sflt_chain().await;
    let genesis_hash = genesis_header.hash();

    // 1. Unkilled in-memory MPT reference executing B1..B40 cleanly.
    let serial_mpt_dir =
        tempfile::tempdir().unwrap_or_else(|e| panic!("sflt serial_mpt tempdir: {e}"));
    let mut serial_mpt_store = Store::new_with_config(
        serial_mpt_dir.path(),
        EngineType::InMemory,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("open sflt in-memory MPT: {e}"));
    serial_mpt_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init sflt in-memory MPT: {e}"));
    let serial_mpt_bc = Blockchain::default_with_store(serial_mpt_store.clone());
    for blk in &blocks {
        serial_mpt_bc
            .add_block_pipeline(blk.clone(), None)
            .unwrap_or_else(|e| panic!("sflt serial_mpt B{}: {e}", blk.header.number));
        apply_fork_choice_with_deep_reorg(&serial_mpt_bc, blk.hash(), genesis_hash, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("sflt serial_mpt FCU B{}: {e}", blk.header.number));
    }
    let serial_mpt_b40 = capture_persisted_snapshot(
        &serial_mpt_store,
        &blocks[39],
        &watched_accounts,
        &watched_slots,
    )
    .await;

    let fixture_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("sflt fixture dir: {e}"));
    let fixture_path = fixture_dir.path().join("sflt_40.rlp");
    write_fixture_bundle(&fixture_path, &blocks, &vec![None; blocks.len()]);

    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("sflt edb tempdir: {e}"));
    let lidx_path = edb_dir
        .path()
        .join(format!("{ETHREXDB_STATE_FILENAME}.lidx"));
    let sflt_path = edb_dir
        .path()
        .join(format!("{ETHREXDB_STATE_FILENAME}.sflt"));
    let sflt_tmp_path = edb_dir
        .path()
        .join(format!("{ETHREXDB_STATE_FILENAME}.sflt.tmp"));

    // 3a. Positive control: Child #1 triggers real `AutoSfltCoordinator` (34 commits >= 32), waits
    // for Ribbon filter attachment, and persists REAL generation-bound `.sflt` on `shutdown()`!
    spawn_and_expect_clean_exit("sflt_clean_shutdown_at_b34", edb_dir.path(), &fixture_path);
    assert!(
        sflt_path.exists(),
        "clean shutdown after AutoSfltCoordinator attachment MUST persist real ethrexdb.dat.sflt"
    );
    let valid_b34_sflt_bytes =
        std::fs::read(&sflt_path).unwrap_or_else(|e| panic!("read persisted B34 .sflt: {e}"));
    assert!(
        valid_b34_sflt_bytes.len() >= 64,
        "persisted B34 .sflt unexpectedly tiny ({} bytes)",
        valid_b34_sflt_bytes.len()
    );
    {
        let (backend, mut store) = open_hybrid_with_backend(edb_dir.path());
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("3a reopen init: {e}"));
        assert_eq!(
            store
                .reconcile_v2_head_on_startup(false)
                .unwrap_or_else(|e| panic!("3a reconcile: {e}")),
            V2StartupReconcileOutcome::InSync {
                block_number: 34,
                block_hash: blocks[33].hash(),
            },
            "clean shutdown after a checkpoint at B34 MUST leave 0-block lag at B34"
        );
        assert!(
            backend.storage_filter_stats().is_some(),
            "positive control: valid B34-bound .sflt MUST reload & attach on cold reopen!"
        );
        assert!(
            backend.leaf_directory_stats().is_some(),
            "positive control: .lidx leaf directory MUST build/attach on cold reopen!"
        );
        assert!(lidx_path.exists());
        assert_ethrexdb_full_merkle_root("3a B34", &store, blocks[33].header.state_root);
        store
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("3a shutdown: {e}"));
    }

    // 3a-ii. Same-generation (B34) in-place 1-bit flip in the final serialized CRC-covered delta
    // word of the REAL `.sflt` (exact same length, matching B34 generation/root header, AND valid
    // structural shard counts!) -> MUST fail CRC verification specifically, then restoring exact
    // original bytes MUST re-attach!
    {
        let mut bit_flipped_b34_sflt = valid_b34_sflt_bytes.clone();
        let flip_idx = bit_flipped_b34_sflt.len() - 1;
        bit_flipped_b34_sflt[flip_idx] ^= 0x01;
        assert_eq!(bit_flipped_b34_sflt.len(), valid_b34_sflt_bytes.len());
        std::fs::write(&sflt_path, &bit_flipped_b34_sflt)
            .unwrap_or_else(|e| panic!("3a-ii write 1-bit-flipped B34 .sflt: {e}"));
        {
            let (backend, mut store) = open_hybrid_with_backend(edb_dir.path());
            store
                .add_initial_state(genesis.clone())
                .await
                .unwrap_or_else(|e| panic!("3a-ii flipped reopen init: {e}"));
            assert!(
                backend.storage_filter_stats().is_none(),
                "3a-ii: same-generation B34 .sflt with 1-bit payload flip MUST be rejected fail-closed!"
            );
            assert!(
                backend.leaf_directory_stats().is_some(),
                "3a-ii: valid B34 .lidx must remain attached when .sflt fails CRC check"
            );
            assert_eq!(
                store
                    .reconcile_v2_head_on_startup(false)
                    .unwrap_or_else(|e| panic!("3a-ii flipped reconcile: {e}")),
                V2StartupReconcileOutcome::InSync {
                    block_number: 34,
                    block_hash: blocks[33].hash(),
                }
            );
            assert_eq!(
                store
                    .get_storage_at(34, STORAGE_RW_ADDR, absent_storage_slot_1())
                    .unwrap_or_else(|e| panic!("3a-ii absent slot read: {e}")),
                None
            );
            assert_ethrexdb_full_merkle_root(
                "3a-ii flipped B34",
                &store,
                blocks[33].header.state_root,
            );
            drop(store);
            drop(backend);
        }
        // Positive restore check at unchanged B34: restoring exact original bytes MUST re-attach!
        std::fs::write(&sflt_path, &valid_b34_sflt_bytes)
            .unwrap_or_else(|e| panic!("3a-ii restore valid B34 .sflt: {e}"));
        {
            let (backend, mut store) = open_hybrid_with_backend(edb_dir.path());
            store
                .add_initial_state(genesis.clone())
                .await
                .unwrap_or_else(|e| panic!("3a-ii restore reopen init: {e}"));
            assert!(
                backend.storage_filter_stats().is_some(),
                "3a-ii: restoring unmodified B34 .sflt at unchanged B34 MUST re-attach cleanly!"
            );
            drop(store);
            drop(backend);
        }
    }

    // 3b. Child #2 reloads B34 `.sflt` & `.lidx`, advances B35..B38, checkpoints B36 (advancing
    // EthrexDB durable generation past B34!), FCU B38 -> REAL OS SIGKILL!
    spawn_and_sigkill_at_ready("sflt_sigkill_at_b38", edb_dir.path(), &fixture_path);

    // 3b-i. Stale-generation `.sflt` rejection: restore the valid-checksum B34-bound `.sflt` while
    // EthrexDB's durable head is now B36 (different generation!) -> MUST reject fail-closed!
    std::fs::write(&sflt_path, &valid_b34_sflt_bytes)
        .unwrap_or_else(|e| panic!("restore stale B34 .sflt: {e}"));
    {
        let (backend, mut store) = open_hybrid_with_backend(edb_dir.path());
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("3b-i reopen init: {e}"));
        assert!(
            backend.storage_filter_stats().is_none(),
            "stale-generation B34 .sflt MUST be rejected fail-closed against B36 durable head!"
        );
        assert!(
            backend.leaf_directory_stats().is_some(),
            "valid .lidx must still attach while stale .sflt is rejected"
        );
        // Drop without calling `shutdown()` so B38 in-memory MPT lag stays intact for 3b-ii below!
        drop(store);
        drop(backend);
    }

    // 3b-ii. Truncated/corrupted `.lidx` rebuild + orphaned `ethrexdb.dat.sflt.tmp` cleanup at
    // B36! Drop without advancing past B36 so 3b-iii can prove same-generation `.lidx` REUSE!
    let corrupt_lidx_sentinel = vec![0x5au8; 37];
    let orphan_tmp_sentinel = vec![0xdeu8, 0xad, 0xbe, 0xef, 0x42];
    std::fs::write(&lidx_path, &corrupt_lidx_sentinel)
        .unwrap_or_else(|e| panic!("truncate/corrupt .lidx: {e}"));
    std::fs::write(&sflt_tmp_path, &orphan_tmp_sentinel)
        .unwrap_or_else(|e| panic!("write orphan .sflt.tmp: {e}"));
    assert!(sflt_tmp_path.exists());

    let (rebuilt_lidx_bytes, rebuilt_lidx_ino, rebuilt_lidx_mtime) = {
        let (backend, mut store) = open_hybrid_with_backend(edb_dir.path());
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("3b-ii reopen init: {e}"));

        assert!(
            !sflt_tmp_path.exists(),
            "startup cleanup MUST remove orphaned ethrexdb.dat.sflt.tmp"
        );
        assert!(
            backend.storage_filter_stats().is_none(),
            "stale B34 .sflt MUST remain detached against B36 durable head"
        );
        assert!(
            backend.leaf_directory_stats().is_some(),
            "truncated/corrupted .lidx MUST be cleanly rebuilt and attached in memory!"
        );
        let rebuilt_lidx =
            std::fs::read(&lidx_path).unwrap_or_else(|e| panic!("read rebuilt .lidx: {e}"));
        assert_ne!(rebuilt_lidx, corrupt_lidx_sentinel);
        let meta =
            std::fs::metadata(&lidx_path).unwrap_or_else(|e| panic!("metadata rebuilt .lidx: {e}"));
        let ino = meta.ino();
        let mtime = meta
            .modified()
            .unwrap_or_else(|e| panic!("mtime rebuilt .lidx: {e}"));
        // Drop WITHOUT advancing durable head past B36 so 3b-iii verifies direct `.lidx` reuse!
        drop(store);
        drop(backend);
        (rebuilt_lidx, ino, mtime)
    };

    // 3b-iii. Same-generation (B36) cold reopen proving the rebuilt `.lidx` is LOADED & REUSED
    // directly from disk (identical bytes, inode, and mtime — NOT rebuilt on every open!), then
    // reconcile `38 -> 36`, replay `B37..B40`, and assert 100% parity vs unkilled in-memory MPT!
    std::thread::sleep(Duration::from_millis(20));
    {
        let (backend, mut store) = open_hybrid_with_backend(edb_dir.path());
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("3b-iii reopen init: {e}"));
        assert!(
            backend.leaf_directory_stats().is_some(),
            "3b-iii: rebuilt B36 .lidx must attach on same-generation cold reopen"
        );
        let reopened_meta =
            std::fs::metadata(&lidx_path).unwrap_or_else(|e| panic!("3b-iii metadata .lidx: {e}"));
        let reopened_bytes =
            std::fs::read(&lidx_path).unwrap_or_else(|e| panic!("3b-iii read .lidx: {e}"));
        assert_eq!(
            reopened_bytes, rebuilt_lidx_bytes,
            "3b-iii: rebuilt B36 .lidx bytes must remain identical across same-generation reopen"
        );
        assert_eq!(
            reopened_meta.ino(),
            rebuilt_lidx_ino,
            "3b-iii: rebuilt B36 .lidx inode changed (sidecar was replaced/rebuilt instead of reused!)"
        );
        assert_eq!(
            reopened_meta
                .modified()
                .unwrap_or_else(|e| panic!("3b-iii mtime .lidx: {e}")),
            rebuilt_lidx_mtime,
            "3b-iii: rebuilt B36 .lidx mtime changed (sidecar was rewritten instead of reused!)"
        );

        assert_eq!(
            store
                .reconcile_v2_head_on_startup(true)
                .unwrap_or_else(|e| panic!("3b-iii reconcile: {e}")),
            V2StartupReconcileOutcome::Rewound {
                from_latest: 38,
                to_number: 36,
                to_hash: blocks[35].hash(),
            }
        );

        let bc = Blockchain::default_with_store(store.clone());
        for blk in &blocks[36..40] {
            bc.add_block_pipeline(blk.clone(), None)
                .unwrap_or_else(|e| panic!("3b-iii replay B{}: {e}", blk.header.number));
            apply_fork_choice_with_deep_reorg(&bc, blk.hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("3b-iii replay FCU B{}: {e}", blk.header.number));
        }

        assert_full_canonical_chain_persisted(&store, &genesis_header, &blocks).await;
        let edb_b40 =
            capture_persisted_snapshot(&store, &blocks[39], &watched_accounts, &watched_slots)
                .await;
        assert_eq!(
            edb_b40, serial_mpt_b40,
            "EthrexDbHybrid after SIGKILL + corrupt sidecars diverged from unkilled in-memory MPT!"
        );
        assert_eq!(
            edb_b40.storage[&(STORAGE_RW_ADDR, absent_storage_slot_1())],
            None
        );
        assert_eq!(
            edb_b40.storage[&(STORAGE_RW_ADDR, absent_storage_slot_2())],
            None
        );
        assert_ethrexdb_code_slab_attached("3b-iii B40", edb_dir.path(), &store);
        let cf_code = code_factory_code();
        let child_code = deployed_child_runtime_code();
        assert_code_and_metadata_parity(
            "3b-iii B40 vs in-memory MPT",
            &store,
            &serial_mpt_store,
            &[
                (
                    "code_factory",
                    ethrex_common::utils::keccak(&cf_code),
                    cf_code.as_ref(),
                ),
                (
                    "deployed_child",
                    ethrex_common::utils::keccak(&child_code),
                    child_code.as_slice(),
                ),
            ],
            &[ABSENT_CODE_HASH],
        );
        assert_eq!(
            edb_b40.accounts[&deployed_child]
                .as_ref()
                .map(|a| a.code_hash),
            Some(ethrex_common::utils::keccak(deployed_child_runtime_code()))
        );
        assert_eq!(store.ira_pin_counts(), (0, 0));

        drop(bc);
        store
            .checkpoint_inline_merkle_v2_through(blocks[39].hash())
            .unwrap_or_else(|e| panic!("3b-iii checkpoint B40: {e}"));
        store
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("3b-iii shutdown: {e}"));
    }

    // 3c. Final cold reopen at B40 proving clean `InSync(40)`, `.lidx` attachment, and full
    // EthrexDB v6 Merkle tree verification!
    {
        let (backend, mut store) = open_hybrid_with_backend(edb_dir.path());
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("3c cold reopen init: {e}"));
        assert!(
            backend.leaf_directory_stats().is_some(),
            "3c: .lidx must attach cleanly at B40 cold reopen"
        );
        assert_eq!(
            store
                .reconcile_v2_head_on_startup(false)
                .unwrap_or_else(|e| panic!("3c reconcile: {e}")),
            V2StartupReconcileOutcome::InSync {
                block_number: 40,
                block_hash: blocks[39].hash(),
            }
        );
        assert_ethrexdb_full_merkle_root(
            "3c cold reopen B40",
            &store,
            blocks[39].header.state_root,
        );
        store
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("3c shutdown: {e}"));
    }

    drop(serial_mpt_bc);
    serial_mpt_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("sflt serial_mpt shutdown: {e}"));
}

fn rebuild_block_with_header(mut header: BlockHeader, body: BlockBody) -> Block {
    header.hash = Default::default();
    Block::new(header, body)
}

/// Returns a stable inner classification string so `EthrexDbHybrid` and `in-memory MPT` must agree on
/// the exact inner `InvalidBlockError` / `EvmError` variant (not just outer `ChainError`!).
fn inner_error_class(err: &ChainError) -> &'static str {
    match err {
        ChainError::InvalidBlock(InvalidBlockError::StateRootMismatch) => "StateRootMismatch",
        ChainError::InvalidBlock(InvalidBlockError::ReceiptsRootMismatch) => "ReceiptsRootMismatch",
        ChainError::InvalidBlock(InvalidBlockError::GasUsedMismatch(_, _)) => "GasUsedMismatch",
        ChainError::InvalidBlock(InvalidBlockError::LogsBloomMismatch) => "LogsBloomMismatch",
        ChainError::InvalidBlock(InvalidBlockError::BlockAccessListHashMismatch) => {
            "BlockAccessListHashMismatch"
        }
        ChainError::InvalidBlock(InvalidBlockError::InvalidTransaction(_)) => "InvalidTransaction",
        ChainError::EvmError(EvmError::Transaction(_)) => "EvmError::Transaction",
        ChainError::InvalidBlock(_) => "InvalidBlock::Other",
        ChainError::EvmError(_) => "EvmError::Other",
        _ => "Other",
    }
}

/// Test 4 (`P0.G5` start): Full-block invalid-block rejection parity across `EthrexDbHybrid` and
/// `in-memory MPT`: all 7 invalid-block mutations (`state_root`, `receipts_root`, `gas_used`,
/// `logs_bloom`, invalid tx nonce, invalid tx signature, and corrupted Amsterdam BAL hash) MUST
/// reject identically with exact inner error variant parity (`is_invalid_block() == true`), leave
/// canonical tip, rejected-block artifacts, and `B1` state untouched IMMEDIATELY after EACH
/// individual mutation, and cleanly accept the valid sibling block right afterward!
#[tokio::test]
async fn full_block_invalid_rejection_parity_ethrexdb_vs_memory() {
    assert_no_external_storage_path_overrides();

    // --- Part 4a: Prague 6-mutation rejection parity + per-mutation isolation + valid B2 sibling ---
    {
        let (genesis, genesis_header, blocks, watched_accounts, watched_slots, _, _) =
            build_prague_12_block_chain().await;
        let genesis_hash = genesis_header.hash();
        let b1 = &blocks[0];
        let b2 = &blocks[1];
        let (_, [s0, _, _, _], _) = build_prague_genesis();
        let chain_id = genesis.config.chain_id;

        let mut bad_state_root_hdr = b2.header.clone();
        bad_state_root_hdr.state_root.0[0] ^= 0x01;
        let bad_state_root = rebuild_block_with_header(bad_state_root_hdr, b2.body.clone());

        let mut bad_receipts_root_hdr = b2.header.clone();
        bad_receipts_root_hdr.receipts_root.0[0] ^= 0x01;
        let bad_receipts_root = rebuild_block_with_header(bad_receipts_root_hdr, b2.body.clone());

        let mut bad_gas_used_hdr = b2.header.clone();
        bad_gas_used_hdr.gas_used = bad_gas_used_hdr.gas_used.saturating_add(1);
        let bad_gas_used = rebuild_block_with_header(bad_gas_used_hdr, b2.body.clone());

        let mut bad_logs_bloom_hdr = b2.header.clone();
        bad_logs_bloom_hdr.logs_bloom.0[0] ^= 0x01;
        let bad_logs_bloom = rebuild_block_with_header(bad_logs_bloom_hdr, b2.body.clone());

        let mut bad_nonce_body = b2.body.clone();
        bad_nonce_body.transactions[0] = s0.sign_eip1559(
            chain_id,
            99,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 102, 0x1002),
            300_000,
        );
        let mut bad_nonce_hdr = b2.header.clone();
        bad_nonce_hdr.transactions_root =
            compute_transactions_root(&bad_nonce_body.transactions, &NativeCrypto);
        let bad_tx_nonce = rebuild_block_with_header(bad_nonce_hdr, bad_nonce_body);

        let mut bad_sig_body = b2.body.clone();
        if let Transaction::EIP1559Transaction(ref mut tx) = bad_sig_body.transactions[0] {
            tx.signature_r = U256::zero();
            tx.signature_s = U256::zero();
            tx.inner_hash = Default::default();
            tx.sender_cache = Default::default();
            tx.cached_canonical = Default::default();
        } else {
            panic!("expected EIP1559Transaction at B2[0]");
        }
        let mut bad_sig_hdr = b2.header.clone();
        bad_sig_hdr.transactions_root =
            compute_transactions_root(&bad_sig_body.transactions, &NativeCrypto);
        let bad_tx_sig = rebuild_block_with_header(bad_sig_hdr, bad_sig_body);

        type InvalidCase<'a> = (&'a str, Block, fn(&ChainError) -> bool);
        let invalid_cases: [InvalidCase<'_>; 6] = [
            ("bad_state_root", bad_state_root, |e| {
                matches!(
                    e,
                    ChainError::InvalidBlock(InvalidBlockError::StateRootMismatch)
                )
            }),
            ("bad_receipts_root", bad_receipts_root, |e| {
                matches!(
                    e,
                    ChainError::InvalidBlock(InvalidBlockError::ReceiptsRootMismatch)
                )
            }),
            ("bad_gas_used", bad_gas_used, |e| {
                matches!(
                    e,
                    ChainError::InvalidBlock(InvalidBlockError::GasUsedMismatch(_, _))
                )
            }),
            ("bad_logs_bloom", bad_logs_bloom, |e| {
                matches!(
                    e,
                    ChainError::InvalidBlock(InvalidBlockError::LogsBloomMismatch)
                )
            }),
            ("bad_tx_nonce", bad_tx_nonce, |e| match e {
                ChainError::InvalidBlock(InvalidBlockError::InvalidTransaction(msg))
                | ChainError::EvmError(EvmError::Transaction(msg)) => {
                    msg.to_ascii_lowercase().contains("nonce")
                }
                _ => false,
            }),
            ("bad_tx_signature", bad_tx_sig, |e| match e {
                ChainError::InvalidBlock(InvalidBlockError::InvalidTransaction(msg))
                | ChainError::EvmError(EvmError::Transaction(msg)) => {
                    let lower = msg.to_ascii_lowercase();
                    lower.contains("signature")
                        || lower.contains("recover")
                        || lower.contains("sender")
                }
                _ => false,
            }),
        ];

        let mut snapshots_b2 = Vec::with_capacity(2);
        let mut error_classes = Vec::with_capacity(2);

        for (label, engine) in [
            ("memory", EngineType::InMemory),
            ("ethrexdb", EngineType::EthrexDbPureRust),
        ] {
            let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{label} tempdir: {e}"));
            let mut store = Store::new_with_config(dir.path(), engine, small_store_config())
                .unwrap_or_else(|e| panic!("open {label}: {e}"));
            store
                .add_initial_state(genesis.clone())
                .await
                .unwrap_or_else(|e| panic!("init {label}: {e}"));
            let bc = Blockchain::default_with_store(store.clone());
            bc.add_block_pipeline(b1.clone(), None)
                .unwrap_or_else(|e| panic!("{label} import B1: {e}"));
            apply_fork_choice_with_deep_reorg(&bc, b1.hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("{label} FCU B1: {e}"));
            let snap_b1_before =
                capture_persisted_snapshot(&store, b1, &watched_accounts, &watched_slots).await;

            let mut backend_classes = Vec::with_capacity(invalid_cases.len());
            for (case_name, invalid_blk, check_variant) in &invalid_cases {
                let err = bc
                    .add_block_pipeline(invalid_blk.clone(), None)
                    .expect_err(&format!(
                        "{label}: invalid block {case_name} MUST be rejected!"
                    ));
                assert!(
                    err.is_invalid_block(),
                    "{label}/{case_name}: MUST classify as consensus-invalid (is_invalid_block() == true), got {err:?}"
                );
                assert!(
                    check_variant(&err),
                    "{label}/{case_name}: unexpected error variant/message: {err:?}"
                );
                backend_classes.push(inner_error_class(&err));

                // Per-mutation isolation check IMMEDIATELY after each individual rejection!
                store
                    .wait_for_persistence_idle()
                    .await
                    .unwrap_or_else(|e| panic!("{label}/{case_name} idle: {e}"));
                assert_eq!(
                    store
                        .get_latest_block_number()
                        .unwrap_or_else(|e| panic!("{label}/{case_name} latest: {e}")),
                    1
                );
                assert_eq!(
                    store
                        .get_canonical_block_hash_sync(2)
                        .unwrap_or_else(|e| panic!("{label}/{case_name} canon 2: {e}")),
                    None
                );
                if engine == EngineType::EthrexDbPureRust {
                    assert_eq!(
                        store.inline_merkle_v2_head_block(),
                        Some((1, b1.hash(), b1.header.state_root)),
                        "{label}/{case_name}: rejected invalid block leaked hybrid live speculative head!"
                    );
                }
                assert!(
                    store
                        .get_block_header_by_hash(invalid_blk.hash())
                        .unwrap_or_else(|e| panic!("{label}/{case_name} invalid hdr lookup: {e}"))
                        .is_none(),
                    "{label}/{case_name}: rejected invalid block header leaked into HEADERS!"
                );
                assert!(
                    store
                        .get_block_body_by_hash_sync(invalid_blk.hash())
                        .unwrap_or_else(|e| panic!("{label}/{case_name} invalid body lookup: {e}"))
                        .is_none(),
                    "{label}/{case_name}: rejected invalid block body leaked into BODIES!"
                );
                assert!(
                    store
                        .get_block_number(invalid_blk.hash())
                        .await
                        .unwrap_or_else(|e| panic!("{label}/{case_name} invalid num lookup: {e}"))
                        .is_none(),
                    "{label}/{case_name}: rejected invalid block leaked into BLOCK_NUMBERS!"
                );
                assert!(
                    store
                        .get_receipts_for_block_sync(&invalid_blk.hash())
                        .unwrap_or_else(|e| panic!("{label}/{case_name} invalid rcpt lookup: {e}"))
                        .is_empty(),
                    "{label}/{case_name}: rejected invalid block leaked receipts!"
                );
                assert_eq!(
                    capture_persisted_snapshot(&store, b1, &watched_accounts, &watched_slots).await,
                    snap_b1_before,
                    "{label}/{case_name}: rejected invalid block mutated canonical B1 state!"
                );
            }
            error_classes.push(backend_classes);

            bc.add_block_pipeline(b2.clone(), None).unwrap_or_else(|e| {
                panic!("{label} valid sibling B2 failed after rejections: {e}")
            });
            apply_fork_choice_with_deep_reorg(&bc, b2.hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("{label} FCU valid sibling B2: {e}"));
            let snap_b2 =
                capture_persisted_snapshot(&store, b2, &watched_accounts, &watched_slots).await;
            if engine == EngineType::EthrexDbPureRust {
                store
                    .checkpoint_inline_merkle_v2_through(b2.hash())
                    .unwrap_or_else(|e| panic!("ethrexdb checkpoint B2: {e}"));
                assert_ethrexdb_full_merkle_root("4a valid B2", &store, b2.header.state_root);
            }
            assert_eq!(store.ira_pin_counts(), (0, 0));
            snapshots_b2.push(snap_b2);

            drop(bc);
            store
                .shutdown()
                .await
                .unwrap_or_else(|e| panic!("{label} shutdown: {e}"));
        }

        assert_eq!(
            error_classes[0], error_classes[1],
            "EthrexDbHybrid and in-memory MPT disagreed on exact inner error classes for invalid Prague blocks!"
        );
        assert_eq!(
            snapshots_b2[0], snapshots_b2[1],
            "valid sibling B2 after invalid rejections diverged between EthrexDbHybrid and in-memory MPT!"
        );
    }

    // --- Part 4b: Amsterdam corrupted `block_access_list_hash` rejection parity + valid sibling ---
    {
        let corpus = build_amsterdam_reorg_forks().await;
        let genesis_hash = corpus.genesis_header.hash();
        let (b1, bal1) = &corpus.c1;
        let (b2, bal2) = &corpus.fork_b[0];

        let mut bad_bal_hdr = b2.header.clone();
        let orig_bal_hash = bad_bal_hdr
            .block_access_list_hash
            .unwrap_or_else(|| panic!("Amsterdam B2 missing block_access_list_hash"));
        let mut flipped = orig_bal_hash.0;
        flipped[0] ^= 0x01;
        bad_bal_hdr.block_access_list_hash = Some(H256::from(flipped));
        let bad_bal_block = rebuild_block_with_header(bad_bal_hdr, b2.body.clone());

        let mut ams_snaps = Vec::with_capacity(2);
        let mut ams_classes = Vec::with_capacity(2);
        for (label, engine) in [
            ("memory", EngineType::InMemory),
            ("ethrexdb", EngineType::EthrexDbPureRust),
        ] {
            let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("ams {label} tempdir: {e}"));
            let mut store = Store::new_with_config(dir.path(), engine, small_store_config())
                .unwrap_or_else(|e| panic!("open ams {label}: {e}"));
            store
                .add_initial_state(corpus.genesis.clone())
                .await
                .unwrap_or_else(|e| panic!("init ams {label}: {e}"));
            let bc = Blockchain::default_with_store(store.clone());
            bc.add_block_pipeline_bal(b1.clone(), Some(Arc::new(bal1.clone())))
                .unwrap_or_else(|e| panic!("ams {label} B1: {e}"));
            apply_fork_choice_with_deep_reorg(&bc, b1.hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("ams {label} FCU B1: {e}"));
            let snap_b1_before = capture_persisted_snapshot(
                &store,
                b1,
                &corpus.watched_accounts,
                &corpus.watched_slots,
            )
            .await;

            let err = bc
                .add_block_pipeline_bal(bad_bal_block.clone(), Some(Arc::new(bal2.clone())))
                .expect_err(&format!(
                    "ams {label}: corrupted block_access_list_hash MUST be rejected!"
                ));
            assert!(
                matches!(
                    err,
                    ChainError::InvalidBlock(InvalidBlockError::BlockAccessListHashMismatch)
                ),
                "ams {label}: expected BlockAccessListHashMismatch, got {err:?}"
            );
            assert!(err.is_invalid_block());
            ams_classes.push(inner_error_class(&err));

            store
                .wait_for_persistence_idle()
                .await
                .unwrap_or_else(|e| panic!("ams {label} idle: {e}"));
            assert_eq!(
                store
                    .get_latest_block_number()
                    .unwrap_or_else(|e| panic!("ams {label} latest: {e}")),
                1
            );
            assert_eq!(
                store
                    .get_canonical_block_hash_sync(2)
                    .unwrap_or_else(|e| panic!("ams {label} canon 2: {e}")),
                None
            );
            if engine == EngineType::EthrexDbPureRust {
                assert_eq!(
                    store.inline_merkle_v2_head_block(),
                    Some((1, b1.hash(), b1.header.state_root)),
                    "ams {label}: rejected BAL block leaked hybrid live speculative head!"
                );
            }
            assert!(
                store
                    .get_block_header_by_hash(bad_bal_block.hash())
                    .unwrap_or_else(|e| panic!("ams {label} bad bal hdr lookup: {e}"))
                    .is_none(),
                "ams {label}: rejected BAL block leaked into HEADERS!"
            );
            assert!(
                store
                    .get_block_body_by_hash_sync(bad_bal_block.hash())
                    .unwrap_or_else(|e| panic!("ams {label} bad bal body lookup: {e}"))
                    .is_none(),
                "ams {label}: rejected BAL block leaked into BODIES!"
            );
            assert!(
                store
                    .get_block_number(bad_bal_block.hash())
                    .await
                    .unwrap_or_else(|e| panic!("ams {label} bad bal num lookup: {e}"))
                    .is_none(),
                "ams {label}: rejected BAL block leaked into BLOCK_NUMBERS!"
            );
            assert!(
                store
                    .get_receipts_for_block_sync(&bad_bal_block.hash())
                    .unwrap_or_else(|e| panic!("ams {label} bad bal rcpt lookup: {e}"))
                    .is_empty(),
                "ams {label}: rejected BAL block leaked receipts!"
            );
            assert!(
                store
                    .get_block_access_list(bad_bal_block.hash())
                    .unwrap_or_else(|e| panic!("ams {label} bad bal lookup: {e}"))
                    .is_none(),
                "ams {label}: rejected BAL block leaked into BLOCK_ACCESS_LISTS!"
            );
            assert_eq!(
                capture_persisted_snapshot(
                    &store,
                    b1,
                    &corpus.watched_accounts,
                    &corpus.watched_slots,
                )
                .await,
                snap_b1_before
            );

            bc.add_block_pipeline_bal(b2.clone(), Some(Arc::new(bal2.clone())))
                .unwrap_or_else(|e| panic!("ams {label} valid B2 sibling: {e}"));
            apply_fork_choice_with_deep_reorg(&bc, b2.hash(), genesis_hash, genesis_hash)
                .await
                .unwrap_or_else(|e| panic!("ams {label} FCU valid B2: {e}"));
            assert_eq!(
                store
                    .get_block_access_list(b2.hash())
                    .unwrap_or_else(|e| panic!("ams {label} get BAL B2: {e}")),
                Some(bal2.clone())
            );
            if engine == EngineType::EthrexDbPureRust {
                store
                    .checkpoint_inline_merkle_v2_through(b2.hash())
                    .unwrap_or_else(|e| panic!("ams ethrexdb checkpoint B2: {e}"));
                assert_ethrexdb_full_merkle_root("4b valid ams B2", &store, b2.header.state_root);
            }
            ams_snaps.push(
                capture_persisted_snapshot(
                    &store,
                    b2,
                    &corpus.watched_accounts,
                    &corpus.watched_slots,
                )
                .await,
            );
            assert_eq!(store.ira_pin_counts(), (0, 0));

            drop(bc);
            store
                .shutdown()
                .await
                .unwrap_or_else(|e| panic!("ams {label} shutdown: {e}"));
        }

        assert_eq!(
            ams_classes[0], ams_classes[1],
            "EthrexDbHybrid and in-memory MPT disagreed on inner error class for bad Amsterdam BAL hash!"
        );
        assert_eq!(
            ams_snaps[0], ams_snaps[1],
            "valid Amsterdam B2 sibling diverged between EthrexDbHybrid and in-memory MPT!"
        );
    }
}
