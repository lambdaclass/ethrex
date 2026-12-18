#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]
#![cfg_attr(not(feature = "ethrexdb"), allow(dead_code, unused_imports))]

//! End-to-end integration, reorg, crash-recovery, exclusive-lock, 1-bit corruption, archive
//! bytecode fallback, multi-segment rotation, and compression/latency benchmark tests for
//! `ethrex-archive-lite` over real `EthrexDB v6` + pure-Rust `LEVM`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use ethrex_archive_lite::{
    ArchiveLiteConfig, ArchiveLiteError, ArchiveLiteStore, CompressionCodec, EthrexStoreTipReader,
    HistoricalStateView, InMemoryTipState, PrevAccountState, ReverseBlockDiff, TipStateReader,
    build_reverse_block_diff,
};
use ethrex_common::{
    Address, H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    seeded_hash::SeededHashMap,
    types::{
        AccountInfo, AccountState, AccountUpdate, BlockHeader, ChainConfig, Code,
        GenericTransaction, Genesis, GenesisAccount, TxKind, compute_storage_root,
    },
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_storage::{EngineType, Store};
use ethrex_vm::VmDatabase;

fn slot_h256(n: u64) -> H256 {
    let mut b = [0u8; 32];
    b[24..].copy_from_slice(&n.to_be_bytes());
    H256::from(b)
}

fn osaka_chain_config() -> ChainConfig {
    ChainConfig {
        chain_id: 1,
        homestead_block: Some(0),
        dao_fork_block: Some(0),
        dao_fork_support: true,
        eip150_block: Some(0),
        eip155_block: Some(0),
        eip158_block: Some(0),
        byzantium_block: Some(0),
        constantinople_block: Some(0),
        petersburg_block: Some(0),
        istanbul_block: Some(0),
        muir_glacier_block: Some(0),
        berlin_block: Some(0),
        london_block: Some(0),
        arrow_glacier_block: Some(0),
        gray_glacier_block: Some(0),
        merge_netsplit_block: Some(0),
        shanghai_time: Some(0),
        cancun_time: Some(0),
        prague_time: Some(0),
        osaka_time: Some(0),
        terminal_total_difficulty: Some(U256::zero()),
        terminal_total_difficulty_passed: true,
        ..Default::default()
    }
}

/// Build EVM bytecode for a historical query contract:
/// - `calldata == 0x`: returns `SLOAD(0) + SLOAD(1) + SLOAD(2) + SLOAD(3) + BALANCE(watched_eoa)`.
/// - `calldata == 0x00..01` (32 bytes): returns `BLOCKHASH(NUMBER - 1)`.
fn build_vault_bytecode(watched_eoa: Address) -> Bytes {
    let mut code = Vec::new();
    code.extend_from_slice(&[0x60, 0x00, 0x35, 0x60, 0x01, 0x14, 0x60]);
    let patch_idx = code.len();
    code.push(0x00);
    code.push(0x57); // JUMPI

    code.extend_from_slice(&[
        0x60, 0x00, 0x54, // SLOAD(0)
        0x60, 0x01, 0x54, 0x01, // + SLOAD(1)
        0x60, 0x02, 0x54, 0x01, // + SLOAD(2)
        0x60, 0x03, 0x54, 0x01, // + SLOAD(3)
        0x73, // PUSH20 watched_eoa
    ]);
    code.extend_from_slice(watched_eoa.as_bytes());
    code.extend_from_slice(&[
        0x31, 0x01, // BALANCE + ADD
        0x60, 0x00, 0x52, // MSTORE(0)
        0x60, 0x20, 0x60, 0x00, 0xf3, // RETURN(0, 32)
    ]);

    let dest = u8::try_from(code.len()).expect("bytecode < 256 bytes");
    code[patch_idx] = dest;

    code.extend_from_slice(&[
        0x5b, // JUMPDEST
        0x60, 0x01, // PUSH1 1
        0x43, // NUMBER
        0x03, // SUB -> NUMBER - 1
        0x40, // BLOCKHASH
        0x60, 0x00, 0x52, // MSTORE(0)
        0x60, 0x20, 0x60, 0x00, 0xf3, // RETURN(0, 32)
    ]);

    Bytes::from(code)
}

#[derive(Clone, Debug)]
struct GroundTruthSnapshot {
    header: BlockHeader,
    accounts: BTreeMap<Address, Option<AccountState>>,
    storage: BTreeMap<(Address, H256), U256>,
}

/// Wrapper tip reader that deliberately hides a specific `code_hash` from the live tip store so
/// tests prove historical `LEVM` execution truly falls back to `codes.alcd`!
struct CodeHidingTipReader {
    inner: Arc<dyn TipStateReader>,
    hidden_code_hash: H256,
}

impl TipStateReader for CodeHidingTipReader {
    fn tip_block_number(&self) -> Result<u64, ArchiveLiteError> {
        self.inner.tip_block_number()
    }
    fn tip_block_hash(&self) -> Result<H256, ArchiveLiteError> {
        self.inner.tip_block_hash()
    }
    fn get_account_state(
        &self,
        address: Address,
    ) -> Result<Option<AccountState>, ArchiveLiteError> {
        self.inner.get_account_state(address)
    }
    fn get_storage_slot(&self, address: Address, slot: H256) -> Result<U256, ArchiveLiteError> {
        self.inner.get_storage_slot(address, slot)
    }
    fn get_account_code(&self, code_hash: H256) -> Result<Option<Code>, ArchiveLiteError> {
        if code_hash == self.hidden_code_hash {
            return Ok(None);
        }
        self.inner.get_account_code(code_hash)
    }
    fn get_canonical_block_hash(
        &self,
        block_number: u64,
    ) -> Result<Option<H256>, ArchiveLiteError> {
        self.inner.get_canonical_block_hash(block_number)
    }
}

/// Snapshot exact live EthrexDB post-block states for all tracked addresses & slots.
fn capture_ethrexdb_snapshot(
    store: &Store,
    header: &BlockHeader,
    tracked_addrs: &[Address],
    tracked_slots: &[(Address, H256)],
) -> GroundTruthSnapshot {
    let mut accounts = BTreeMap::new();
    for &addr in tracked_addrs {
        let st = store
            .get_account_state_by_root(header.state_root, addr)
            .expect("read account from EthrexDB");
        accounts.insert(addr, st);
    }
    let mut storage = BTreeMap::new();
    for &(addr, slot) in tracked_slots {
        let val = store
            .get_storage_at_root(header.state_root, addr, slot)
            .expect("read slot from EthrexDB")
            .unwrap_or_default();
        storage.insert((addr, slot), val);
    }
    GroundTruthSnapshot {
        header: header.clone(),
        accounts,
        storage,
    }
}

/// Commit one synthetic block directly to `EthrexDB v6` (`Store`), returning the committed header
/// and appending its reverse state diff into `archive`.
async fn commit_block_to_ethrexdb_and_archive(
    store: &Store,
    archive: &ArchiveLiteStore,
    parent_header: &BlockHeader,
    parent_hash: H256,
    updates: &[AccountUpdate],
    wiped_slots: &BTreeMap<Address, Vec<(H256, U256)>>,
    seed_extra: u64,
) -> (BlockHeader, H256) {
    let block_number = parent_header.number + 1;
    let pre_reader = EthrexStoreTipReader::at_state_root(
        store.clone(),
        parent_header.number,
        parent_hash,
        parent_header.state_root,
    )
    .expect("pre_reader");

    let new_state_root = store
        .preview_account_updates_state_root(parent_hash, updates)
        .expect("preview state root")
        .expect("parent header exists");

    let header = BlockHeader {
        parent_hash,
        state_root: new_state_root,
        number: block_number,
        gas_limit: 30_000_000,
        gas_used: 150_000,
        timestamp: parent_header.timestamp + 12,
        extra_data: Bytes::from(seed_extra.to_be_bytes().to_vec()),
        base_fee_per_gas: Some(1_000_000_000),
        withdrawals_root: Some(*EMPTY_TRIE_HASH),
        blob_gas_used: Some(0),
        excess_blob_gas: Some(0),
        parent_beacon_block_root: Some(H256::from_low_u64_be(block_number)),
        requests_hash: Some(H256::from_low_u64_be(0xabcd)),
        ..Default::default()
    };
    let block_hash = header.hash();

    let diff = build_reverse_block_diff(
        block_number,
        block_hash,
        parent_hash,
        &pre_reader,
        updates,
        wiped_slots,
    )
    .expect("build reverse diff");

    let applied = store
        .apply_account_updates_for_block(parent_hash, block_number, block_hash, updates)
        .expect("apply_account_updates_for_block")
        .expect("parent existed");
    assert_eq!(applied.state_trie_hash, new_state_root);
    for (_, code) in &applied.code_updates {
        store
            .add_account_code(code.clone())
            .await
            .expect("add_account_code");
    }
    store
        .add_block_header(block_hash, header.clone())
        .await
        .expect("add_block_header");
    store
        .forkchoice_update(
            vec![(block_number, block_hash)],
            block_number,
            block_hash,
            None,
            None,
        )
        .await
        .expect("forkchoice_update");

    archive.append_block(&diff).expect("append_block");

    (header, block_hash)
}

#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn e2e_60_blocks_bit_identical_rewind_levm_calls_reorg_and_compression_metrics() {
    let db_dir = tempfile::tempdir().expect("ethrexdb tempdir");
    let arch_dir = tempfile::tempdir().expect("archive tempdir");

    let eoas: Vec<Address> = (1u64..=10).map(Address::from_low_u64_be).collect();
    let vault_addr = Address::from_low_u64_be(0x1001);
    let ephemeral_addr = Address::from_low_u64_be(0x2002);

    let mut tracked_addrs = eoas.clone();
    tracked_addrs.push(vault_addr);
    tracked_addrs.push(ephemeral_addr);

    let tracked_slots_raw: Vec<H256> = (0u64..8).map(slot_h256).collect();
    let mut tracked_slots = Vec::new();
    for &s in &tracked_slots_raw {
        tracked_slots.push((vault_addr, s));
        tracked_slots.push((ephemeral_addr, s));
    }

    let vault_code_bytes = build_vault_bytecode(eoas[0]);
    let vault_code_hash = H256(keccak_hash(&vault_code_bytes));
    let vault_code = Code::from_bytecode_unchecked(vault_code_bytes, vault_code_hash);

    let ephemeral_code_bytes = Bytes::from_static(&[
        0x60, 0x00, 0x54, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3,
    ]);
    let ephemeral_code_hash = H256(keccak_hash(&ephemeral_code_bytes));
    let ephemeral_code = Code::from_bytecode_unchecked(ephemeral_code_bytes, ephemeral_code_hash);

    let mut store = Store::new(db_dir.path(), EngineType::EthrexDbHybrid).expect("open EthrexDB");
    let chain_cfg = osaka_chain_config();
    let mut genesis = Genesis {
        config: chain_cfg,
        base_fee_per_gas: Some(1_000_000_000),
        timestamp: 1_765_000_000,
        ..Default::default()
    };

    for (i, &addr) in eoas.iter().enumerate() {
        let bal = U256::from((i as u64 + 1) * 100) * U256::exp10(18);
        genesis.alloc.insert(
            addr,
            GenesisAccount {
                code: Bytes::new(),
                storage: Default::default(),
                balance: bal,
                nonce: 0,
            },
        );
    }

    store.add_initial_state(genesis).await.expect("add genesis");
    let genesis_header = store
        .get_block_header(0)
        .expect("read genesis hdr")
        .expect("genesis hdr");
    let genesis_hash = genesis_header.hash();

    let mut snapshots: BTreeMap<u64, GroundTruthSnapshot> = BTreeMap::new();
    snapshots.insert(
        0,
        capture_ethrexdb_snapshot(&store, &genesis_header, &tracked_addrs, &tracked_slots),
    );

    let archive = Arc::new(
        ArchiveLiteStore::open(
            arch_dir.path(),
            ArchiveLiteConfig {
                codec: CompressionCodec::Deflate,
                blocks_per_segment: 16,
                diff_cache_capacity: 64,
                fsync_on_write: false,
            },
        )
        .expect("open archive"),
    );

    let mut cur_header = genesis_header.clone();
    let mut cur_hash = genesis_hash;

    type WipedSlotsMap = BTreeMap<Address, Vec<(H256, U256)>>;
    let build_block_updates = |b: u64,
                               fork_salt: u64,
                               prev_snap: &GroundTruthSnapshot|
     -> (Vec<AccountUpdate>, WipedSlotsMap) {
        let mut updates: Vec<AccountUpdate> = Vec::new();
        let mut wiped: WipedSlotsMap = BTreeMap::new();

        let sender_idx = ((b as usize) + (fork_salt as usize)) % eoas.len();
        let recv_idx = (sender_idx + 1) % eoas.len();
        let sender = eoas[sender_idx];
        let recv = eoas[recv_idx];
        let amount = U256::from(1_000_000_000_000_000u64 * (b + 1 + fork_salt));

        let sender_st = prev_snap.accounts[&sender].expect("sender funded");
        updates.push(AccountUpdate {
            address: sender,
            removed: false,
            info: Some(AccountInfo {
                code_hash: sender_st.code_hash,
                balance: sender_st.balance - amount,
                nonce: sender_st.nonce + 1,
            }),
            code: None,
            added_storage: Default::default(),
            removed_storage: false,
        });

        let recv_st = prev_snap.accounts[&recv].expect("recv funded");
        updates.push(AccountUpdate {
            address: recv,
            removed: false,
            info: Some(AccountInfo {
                code_hash: recv_st.code_hash,
                balance: recv_st.balance + amount,
                nonce: recv_st.nonce,
            }),
            code: None,
            added_storage: Default::default(),
            removed_storage: false,
        });

        if b == 1 {
            let mut added_storage = SeededHashMap::default();
            for s in 0u64..4 {
                added_storage.insert(slot_h256(s), U256::from((s + 1) * 1_000));
            }
            updates.push(AccountUpdate {
                address: vault_addr,
                removed: false,
                info: Some(AccountInfo {
                    code_hash: vault_code_hash,
                    balance: U256::from(5_000u64),
                    nonce: 1,
                }),
                code: Some(vault_code.clone()),
                added_storage,
                removed_storage: false,
            });
        } else if b > 1 {
            let mut added_storage = SeededHashMap::default();
            let hot_slot = slot_h256(b % 4);
            let new_val = if b % 7 == 0 {
                U256::zero()
            } else {
                U256::from(b * 10_000 + fork_salt * 777 + 42)
            };
            added_storage.insert(hot_slot, new_val);
            if b % 2 == 0 {
                let aux = slot_h256(4 + (b % 4));
                let aux_val = if b % 6 == 0 {
                    U256::zero()
                } else {
                    U256::from(b * 999 + fork_salt)
                };
                added_storage.insert(aux, aux_val);
            }
            updates.push(AccountUpdate {
                address: vault_addr,
                removed: false,
                info: None,
                code: None,
                added_storage,
                removed_storage: false,
            });
        }

        if b == 10 {
            let mut added_storage = SeededHashMap::default();
            for s in 0u64..6 {
                added_storage.insert(slot_h256(s), U256::from(0xBEEF0000u64 + s));
            }
            updates.push(AccountUpdate {
                address: ephemeral_addr,
                removed: false,
                info: Some(AccountInfo {
                    code_hash: ephemeral_code_hash,
                    balance: U256::from(77_777u64),
                    nonce: 1,
                }),
                code: Some(ephemeral_code.clone()),
                added_storage,
                removed_storage: false,
            });
        } else if b == 20 {
            let mut added_storage = SeededHashMap::default();
            added_storage.insert(slot_h256(0), U256::from(0xCAFE_BABEu64));
            added_storage.insert(slot_h256(2), U256::zero());
            updates.push(AccountUpdate {
                address: ephemeral_addr,
                removed: false,
                info: None,
                code: None,
                added_storage,
                removed_storage: false,
            });
        } else if b == 30 {
            let prev_nonzero: Vec<(H256, U256)> = tracked_slots_raw
                .iter()
                .filter_map(|&s| {
                    let v = prev_snap
                        .storage
                        .get(&(ephemeral_addr, s))
                        .copied()
                        .unwrap_or_default();
                    (!v.is_zero()).then_some((s, v))
                })
                .collect();
            wiped.insert(ephemeral_addr, prev_nonzero);
            updates.push(AccountUpdate {
                address: ephemeral_addr,
                removed: true,
                info: None,
                code: None,
                added_storage: Default::default(),
                removed_storage: true,
            });
        } else if b == 45 {
            updates.push(AccountUpdate {
                address: ephemeral_addr,
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(123_456_789u64),
                    nonce: 0,
                }),
                code: None,
                added_storage: Default::default(),
                removed_storage: false,
            });
        }

        (updates, wiped)
    };

    // Commit canonical blocks 1..=55.
    for b in 1u64..=55 {
        let (updates, wiped) = build_block_updates(b, 0, &snapshots[&(b - 1)]);
        let (hdr, hash) = commit_block_to_ethrexdb_and_archive(
            &store,
            &archive,
            &cur_header,
            cur_hash,
            &updates,
            &wiped,
            b,
        )
        .await;
        snapshots.insert(
            b,
            capture_ethrexdb_snapshot(&store, &hdr, &tracked_addrs, &tracked_slots),
        );
        cur_header = hdr;
        cur_hash = hash;
    }

    let block55_header = cur_header.clone();
    let block55_hash = cur_hash;
    let mut fork_prev_snap = snapshots[&55].clone();

    // Commit doomed fork branch 56..=60.
    for b in 56u64..=60 {
        let (updates, wiped) = build_block_updates(b, 100, &fork_prev_snap);
        let (hdr, hash) = commit_block_to_ethrexdb_and_archive(
            &store,
            &archive,
            &cur_header,
            cur_hash,
            &updates,
            &wiped,
            10_000 + b,
        )
        .await;
        fork_prev_snap = capture_ethrexdb_snapshot(&store, &hdr, &tracked_addrs, &tracked_slots);
        cur_header = hdr;
        cur_hash = hash;
    }
    assert_eq!(archive.tip_block().expect("tip"), Some(60));

    // REORG back to block #55!
    assert_eq!(archive.rollback_to(55).expect("rollback_to 55"), 5);
    assert_eq!(archive.tip_block().expect("tip"), Some(55));
    assert_eq!(
        archive.tip_block_hash().expect("tip hash"),
        Some(block55_hash)
    );
    store
        .forkchoice_update(vec![], 55, block55_hash, None, None)
        .await
        .expect("fcu rollback to 55");

    // Commit canonical replacement blocks 56'..=60'!
    cur_header = block55_header;
    cur_hash = block55_hash;
    for b in 56u64..=60 {
        let (updates, wiped) = build_block_updates(b, 200, &snapshots[&(b - 1)]);
        let (hdr, hash) = commit_block_to_ethrexdb_and_archive(
            &store,
            &archive,
            &cur_header,
            cur_hash,
            &updates,
            &wiped,
            20_000 + b,
        )
        .await;
        snapshots.insert(
            b,
            capture_ethrexdb_snapshot(&store, &hdr, &tracked_addrs, &tracked_slots),
        );
        cur_header = hdr;
        cur_hash = hash;
    }

    // Drop and REOPEN ArchiveLiteStore fresh from disk.
    drop(archive);
    let reopened = Arc::new(
        ArchiveLiteStore::open(
            arch_dir.path(),
            ArchiveLiteConfig {
                codec: CompressionCodec::Deflate,
                blocks_per_segment: 16,
                diff_cache_capacity: 64,
                fsync_on_write: false,
            },
        )
        .expect("reopen archive from disk"),
    );
    assert_eq!(reopened.base_block().expect("base"), Some(0));
    assert_eq!(reopened.tip_block().expect("tip"), Some(60));
    assert_eq!(reopened.tip_block_hash().expect("tip hash"), Some(cur_hash));

    let tip_reader: Arc<dyn TipStateReader> = Arc::new(
        EthrexStoreTipReader::at_block(store.clone(), 60).expect("EthrexStoreTipReader at tip 60"),
    );
    assert_eq!(tip_reader.tip_block_hash().expect("hash"), cur_hash);
    let view = HistoricalStateView::new(Arc::clone(&reopened), Arc::clone(&tip_reader), chain_cfg);

    // Exhaustive bit-for-bit verification across ALL 61 blocks (0..=60) including exact
    // historical `storage_root`, every account, every slot, and real LEVM `eth_call_at`!
    let mut point_lookup_latencies_us: Vec<u64> = Vec::new();
    let mut call_latencies_us: Vec<u64> = Vec::new();

    for b in 0u64..=60 {
        let snap = &snapshots[&b];

        for (&addr, expected_opt) in &snap.accounts {
            let t0 = Instant::now();
            let actual = view.account_at(b, addr).expect("account_at");
            point_lookup_latencies_us.push(t0.elapsed().as_micros() as u64);
            assert_eq!(
                actual, *expected_opt,
                "block {b} {addr:#x} AccountState (including storage_root) mismatch"
            );
        }

        for (&(addr, slot), &expected_val) in &snap.storage {
            let t0 = Instant::now();
            let actual_val = view.storage_at(b, addr, slot).expect("storage_at");
            point_lookup_latencies_us.push(t0.elapsed().as_micros() as u64);
            assert_eq!(
                actual_val, expected_val,
                "block {b} ({addr:#x}, {slot:#x}) storage mismatch"
            );
        }

        if b >= 1 {
            let expected_sum = snap.storage[&(vault_addr, slot_h256(0))]
                + snap.storage[&(vault_addr, slot_h256(1))]
                + snap.storage[&(vault_addr, slot_h256(2))]
                + snap.storage[&(vault_addr, slot_h256(3))]
                + snap.accounts[&eoas[0]].expect("eoa0").balance;

            let call_out = view
                .eth_call_at(
                    b,
                    &snap.header,
                    GenericTransaction {
                        from: eoas[0],
                        to: TxKind::Call(vault_addr),
                        input: Bytes::new(),
                        ..Default::default()
                    },
                )
                .expect("historical Vault eth_call_at");
            call_latencies_us.push(call_out.stats.elapsed_us);
            assert_eq!(U256::from_big_endian(&call_out.output), expected_sum);

            if b % 10 == 0 {
                let mut mode_1 = [0u8; 32];
                mode_1[31] = 1;
                let bh_out = view
                    .eth_call_at(
                        b,
                        &snap.header,
                        GenericTransaction {
                            from: eoas[0],
                            to: TxKind::Call(vault_addr),
                            input: Bytes::copy_from_slice(&mode_1),
                            ..Default::default()
                        },
                    )
                    .expect("historical BLOCKHASH eth_call_at");
                assert_eq!(H256::from_slice(&bh_out.output), snap.header.parent_hash);
            }
        }
    }

    // Explicitly prove `codes.alcd` archive bytecode fallback: hide `ephemeral_code_hash` from the
    // live tip reader (simulating pruned bytecode after SELFDESTRUCT) and execute historical
    // `eth_call_at(25)` — succeeds strictly via `codes.alcd`!
    let code_hiding_tip = Arc::new(CodeHidingTipReader {
        inner: tip_reader,
        hidden_code_hash: ephemeral_code_hash,
    });
    let fallback_view = HistoricalStateView::new(Arc::clone(&reopened), code_hiding_tip, chain_cfg);
    let snap25 = &snapshots[&25];
    let eph_out = fallback_view
        .eth_call_at(
            25,
            &snap25.header,
            GenericTransaction {
                from: eoas[0],
                to: TxKind::Call(ephemeral_addr),
                input: Bytes::new(),
                ..Default::default()
            },
        )
        .expect("historical Ephemeral eth_call_at via codes.alcd fallback");
    assert_eq!(
        U256::from_big_endian(&eph_out.output),
        snap25.storage[&(ephemeral_addr, slot_h256(0))]
    );

    let stats = reopened.stats().expect("stats");
    assert_eq!(stats.blocks_stored, 60);
    assert_eq!(stats.segment_files, 4);
    assert!(stats.archived_codes >= 2);
    point_lookup_latencies_us.sort_unstable();
    call_latencies_us.sort_unstable();
    let avg_lookup_us = point_lookup_latencies_us.iter().sum::<u64>() as f64
        / point_lookup_latencies_us.len().max(1) as f64;
    let p99_lookup_us = point_lookup_latencies_us[(point_lookup_latencies_us.len() * 99) / 100];
    let avg_call_us =
        call_latencies_us.iter().sum::<u64>() as f64 / call_latencies_us.len().max(1) as f64;
    let p99_call_us = call_latencies_us[(call_latencies_us.len() * 99) / 100];

    eprintln!(
        "ArchiveLite 60-block E2E metrics: blocks={} segments={} mutations={} (accts={} slots={}) \
         uncompressed={}B compressed_segs={}B sharded_indexes={}B codes={}B total_disk={}B \
         ratio={:.2}x bytes/mutation={:.1}B | point_lookup avg={:.1}us p99={}us | \
         historical_eth_call avg={:.1}us p99={}us",
        stats.blocks_stored,
        stats.segment_files,
        stats.total_mutations(),
        stats.account_mutations,
        stats.storage_mutations,
        stats.uncompressed_diff_bytes,
        stats.compressed_segment_bytes,
        stats.index_file_bytes,
        stats.code_archive_bytes,
        stats.total_disk_bytes(),
        stats.compression_ratio(),
        stats.bytes_per_mutation(),
        avg_lookup_us,
        p99_lookup_us,
        avg_call_us,
        p99_call_us,
    );

    store.shutdown().await.expect("shutdown store");
}

#[test]
fn corrupted_manifest_segment_code_and_sharded_index_fail_closed_plus_crash_recovery() {
    let dir = tempfile::tempdir().expect("tempdir");
    let code_bytes =
        Bytes::from_static(&[0x60, 0x42, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);
    let code_hash = H256(keccak_hash(&code_bytes));
    let genesis_hash = H256::from_low_u64_be(0x100);
    let b1_hash = H256::from_low_u64_be(0x101);
    let b2_hash = H256::from_low_u64_be(0x102);

    {
        let store = ArchiveLiteStore::open(dir.path(), ArchiveLiteConfig::default()).expect("open");
        // Exclusive writer lock MUST reject a concurrent second open on the same directory!
        assert!(matches!(
            ArchiveLiteStore::open(dir.path(), ArchiveLiteConfig::default()),
            Err(ArchiveLiteError::InvalidInput(_))
        ));

        store
            .append_block(&ReverseBlockDiff {
                block_number: 1,
                block_hash: b1_hash,
                parent_hash: genesis_hash,
                account_diffs: vec![(
                    Address::from_low_u64_be(1),
                    PrevAccountState::Present(AccountState {
                        nonce: 1,
                        balance: U256::from(100u64),
                        storage_root: H256::from_low_u64_be(0x999),
                        code_hash,
                    }),
                )],
                storage_diffs: vec![(
                    Address::from_low_u64_be(1),
                    slot_h256(0),
                    U256::from(999u64),
                )],
                codes: vec![(code_hash, code_bytes)],
            })
            .expect("append b1");
        store
            .append_block(&ReverseBlockDiff {
                block_number: 2,
                block_hash: b2_hash,
                parent_hash: b1_hash,
                account_diffs: vec![
                    (
                        Address::from_low_u64_be(1),
                        PrevAccountState::Present(AccountState {
                            nonce: 1,
                            balance: U256::from(100u64),
                            storage_root: H256::from_low_u64_be(0x99a),
                            code_hash, // Already archived in block #1 (tests codes.alcd lookup!)
                        }),
                    ),
                    (Address::from_low_u64_be(2), PrevAccountState::Absent),
                ],
                storage_diffs: vec![(
                    Address::from_low_u64_be(1),
                    slot_h256(0),
                    U256::from(1000u64),
                )],
                codes: vec![],
            })
            .expect("append b2");
    }

    let clone_dir = || {
        let tmp = tempfile::tempdir().expect("clone dir");
        for entry in fs::read_dir(dir.path()).expect("read dir") {
            let entry = entry.expect("entry");
            if entry.file_name() == "archive.lock" {
                continue;
            }
            fs::copy(entry.path(), tmp.path().join(entry.file_name())).expect("copy");
        }
        tmp
    };

    let flip_and_expect_corruption = |rel_path: &str, offset: usize| {
        let tmp = clone_dir();
        let target = tmp.path().join(rel_path);
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target)
            .expect("open target");
        f.seek(SeekFrom::Start(offset as u64)).expect("seek");
        let mut byte = [0u8; 1];
        f.read_exact(&mut byte).expect("read byte");
        byte[0] ^= 0x01;
        f.seek(SeekFrom::Start(offset as u64)).expect("seek back");
        f.write_all(&byte).expect("write flipped byte");
        drop(f);

        let err = ArchiveLiteStore::open(tmp.path(), ArchiveLiteConfig::default())
            .err()
            .expect("1-bit flip MUST fail closed");
        assert!(
            matches!(err, ArchiveLiteError::Corruption(_)),
            "expected Corruption for {rel_path}@{offset}, got {err:?}"
        );
    };

    // (a) Manifest 1-bit flip
    flip_and_expect_corruption("manifest.almn", 16);
    // (b) Segment file header 1-bit flip
    flip_and_expect_corruption("diff-00000000.alst", 10);
    // (c) Record header 1-bit flip
    flip_and_expect_corruption("diff-00000000.alst", 26);
    // (d) Compressed record payload 1-bit flip
    flip_and_expect_corruption("diff-00000000.alst", 52);
    // (e) Bytecode archive `codes.alcd` 1-bit flip
    flip_and_expect_corruption("codes.alcd", 20);
    // (f) Persisted sharded `idx-00000000.alix` 1-bit flip
    flip_and_expect_corruption("idx-00000000.alix", 22);

    // (g) Deleting `codes.alcd` when manifest commits non-zero code bytes MUST fail closed!
    {
        let tmp = clone_dir();
        fs::remove_file(tmp.path().join("codes.alcd")).expect("remove codes");
        assert!(matches!(
            ArchiveLiteStore::open(tmp.path(), ArchiveLiteConfig::default()),
            Err(ArchiveLiteError::Corruption(_))
        ));
    }

    // (h) Crash recovery: uncommitted partial record tail appended to active segment BEFORE
    //     `manifest.almn` swap MUST recover cleanly to committed block #2!
    {
        let tmp = clone_dir();
        let mut f = OpenOptions::new()
            .append(true)
            .open(tmp.path().join("diff-00000000.alst"))
            .expect("open seg");
        f.write_all(&[0xde, 0xad, 0xbe, 0xef, 0x01, 0x02, 0x03])
            .expect("write partial uncommitted tail");
        drop(f);
        // Also simulate an uncommitted newer segment `diff-00000001.alst` left from an interrupted rotation.
        fs::write(tmp.path().join("diff-00000001.alst"), b"uncommitted").expect("write stale seg");

        let recovered = ArchiveLiteStore::open(tmp.path(), ArchiveLiteConfig::default())
            .expect("recover uncommitted crash tail");
        assert_eq!(recovered.tip_block().expect("tip"), Some(2));
        assert_eq!(recovered.tip_block_hash().expect("hash"), Some(b2_hash));
        assert!(!tmp.path().join("diff-00000001.alst").exists());
    }

    // (i) Missing sharded index recovers cleanly from verified committed segment.
    {
        let tmp = clone_dir();
        fs::remove_file(tmp.path().join("idx-00000000.alix")).expect("remove idx");
        let rebuilt = ArchiveLiteStore::open(tmp.path(), ArchiveLiteConfig::default())
            .expect("rebuild missing shard index");
        assert_eq!(rebuilt.tip_block().expect("tip"), Some(2));
        assert!(tmp.path().join("idx-00000000.alix").exists());
    }

    // (j) Interrupted rollback crash-window tests:
    //     Create a 2-block snapshot and a 1-block rolled-back copy, then simulate crashing:
    //     - Window 1: after manifest publish, BEFORE segment truncation and index rewrite.
    //     - Window 2: after manifest publish AND segment truncation, BEFORE index rewrite (no stale segments!).
    {
        let rb_dir = clone_dir();
        {
            let rb_store =
                ArchiveLiteStore::open(rb_dir.path(), ArchiveLiteConfig::default()).expect("open");
            assert_eq!(rb_store.rollback_to(1).expect("rollback to 1"), 1);
        }
        let rb_manifest = fs::read(rb_dir.path().join("manifest.almn")).expect("rb manifest");
        let rb_seg = fs::read(rb_dir.path().join("diff-00000000.alst")).expect("rb seg");
        let old_idx = fs::read(dir.path().join("idx-00000000.alix")).expect("old 2-block idx");

        // Window 1: new manifest + old un-truncated 2-block segment + old 2-block index.
        let win1 = clone_dir();
        fs::write(win1.path().join("manifest.almn"), &rb_manifest).expect("write rb manifest");
        let rec1 = ArchiveLiteStore::open(win1.path(), ArchiveLiteConfig::default())
            .expect("recover rollback window 1");
        assert_eq!(rec1.tip_block().expect("tip"), Some(1));
        assert_eq!(rec1.tip_block_hash().expect("hash"), Some(b1_hash));
        drop(rec1);

        // Window 2: new manifest + ALREADY-truncated 1-block segment + old longer 2-block index.
        let win2 = clone_dir();
        fs::write(win2.path().join("manifest.almn"), &rb_manifest).expect("write rb manifest");
        fs::write(win2.path().join("diff-00000000.alst"), &rb_seg).expect("write truncated seg");
        fs::write(win2.path().join("idx-00000000.alix"), &old_idx).expect("write old longer idx");
        let rec2 = ArchiveLiteStore::open(win2.path(), ArchiveLiteConfig::default())
            .expect("recover rollback window 2");
        assert_eq!(rec2.tip_block().expect("tip"), Some(1));
        assert_eq!(rec2.tip_block_hash().expect("hash"), Some(b1_hash));
        // Prove subsequent append succeeds cleanly after recovery!
        rec2.append_block(&ReverseBlockDiff {
            block_number: 2,
            block_hash: H256::from_low_u64_be(0x202),
            parent_hash: b1_hash,
            account_diffs: vec![(Address::from_low_u64_be(3), PrevAccountState::Absent)],
            storage_diffs: vec![],
            codes: vec![],
        })
        .expect("append after rollback recovery");
        assert_eq!(rec2.tip_block().expect("tip"), Some(2));
    }

    // (k) Privilege-independent post-write I/O failure MUST poison the live handle fail-closed
    //     (including `get_code(EMPTY_KECCAK_HASH)`!), while reopening deterministically recovers
    //     from `manifest.almn` and cleans up abandoned temp files!
    {
        // (k1) Append failure after segment frame write (obstacle directory at `idx-00000000.alix`
        //      causes POSIX `rename` -> `EISDIR` regardless of user privileges / root!).
        let tmp = clone_dir();
        let store = ArchiveLiteStore::open(tmp.path(), ArchiveLiteConfig::default()).expect("open");
        let b3_diff = ReverseBlockDiff {
            block_number: 3,
            block_hash: H256::from_low_u64_be(0x103),
            parent_hash: b2_hash,
            account_diffs: vec![(Address::from_low_u64_be(9), PrevAccountState::Absent)],
            storage_diffs: vec![],
            codes: vec![],
        };
        let idx_path = tmp.path().join("idx-00000000.alix");
        fs::remove_file(&idx_path).expect("remove idx");
        fs::create_dir(&idx_path).expect("create obstacle dir");
        let err = store.append_block(&b3_diff);
        fs::remove_dir(&idx_path).expect("remove obstacle dir");
        assert!(
            matches!(err, Err(ArchiveLiteError::Io(_))),
            "expected Io error during atomic index rename over obstacle dir, got {err:?}"
        );

        // Live handle MUST fail closed on reads, retries, AND `get_code(EMPTY_KECCAK_HASH)`!
        assert!(matches!(
            store.tip_block(),
            Err(ArchiveLiteError::Corruption(_))
        ));
        assert!(matches!(
            store.get_code(*EMPTY_KECCAK_HASH),
            Err(ArchiveLiteError::Corruption(_))
        ));
        assert!(matches!(
            store.append_block(&b3_diff),
            Err(ArchiveLiteError::Corruption(_))
        ));
        drop(store);

        // Also plant abandoned crash temp files matching current PID to prove `open()` cleans them
        // up and never collides on restart!
        let pid = std::process::id();
        let stale_tmp = tmp.path().join(format!(".manifest.almn.tmp.{pid}.1"));
        fs::write(&stale_tmp, b"abandoned crash tmp").expect("write stale tmp");

        let recovered =
            ArchiveLiteStore::open(tmp.path(), ArchiveLiteConfig::default()).expect("reopen");
        assert!(
            !stale_tmp.exists(),
            "open() must remove abandoned temp files"
        );
        assert_eq!(recovered.tip_block().expect("tip"), Some(2));
        recovered.append_block(&b3_diff).expect("clean retry b3");
        assert_eq!(recovered.tip_block().expect("tip"), Some(3));
    }

    {
        // (k2) Rollback manifest publication failure MUST also poison the live handle fail-closed!
        let tmp = clone_dir();
        let saved_manifest = fs::read(tmp.path().join("manifest.almn")).expect("read manifest");
        let store = ArchiveLiteStore::open(tmp.path(), ArchiveLiteConfig::default()).expect("open");
        let manifest_path = tmp.path().join("manifest.almn");
        fs::remove_file(&manifest_path).expect("remove manifest");
        fs::create_dir(&manifest_path).expect("create manifest obstacle dir");
        let err = store.rollback_to(1);
        fs::remove_dir(&manifest_path).expect("remove manifest obstacle dir");
        fs::write(&manifest_path, &saved_manifest).expect("restore manifest");
        assert!(
            matches!(err, Err(ArchiveLiteError::Io(_))),
            "expected Io error during rollback manifest publish, got {err:?}"
        );
        assert!(matches!(
            store.tip_block(),
            Err(ArchiveLiteError::Corruption(_))
        ));
        drop(store);
        let recovered =
            ArchiveLiteStore::open(tmp.path(), ArchiveLiteConfig::default()).expect("reopen");
        assert_eq!(recovered.tip_block().expect("tip"), Some(2));
    }

    {
        // (k3) Rollback post-manifest failure (manifest committed, index rename fails with EISDIR)
        //      MUST poison the live handle fail-closed and recover cleanly to block #1 on reopen!
        let tmp = clone_dir();
        let store = ArchiveLiteStore::open(tmp.path(), ArchiveLiteConfig::default()).expect("open");
        let idx_path = tmp.path().join("idx-00000000.alix");
        fs::remove_file(&idx_path).expect("remove idx");
        fs::create_dir(&idx_path).expect("create idx obstacle dir");
        let err = store.rollback_to(1);
        fs::remove_dir(&idx_path).expect("remove idx obstacle dir");
        assert!(
            matches!(err, Err(ArchiveLiteError::Io(_))),
            "expected Io error during rollback index rewrite, got {err:?}"
        );
        assert!(matches!(
            store.tip_block(),
            Err(ArchiveLiteError::Corruption(_))
        ));
        drop(store);
        let recovered =
            ArchiveLiteStore::open(tmp.path(), ArchiveLiteConfig::default()).expect("reopen");
        assert_eq!(recovered.tip_block().expect("tip"), Some(1));
        assert_eq!(recovered.tip_block_hash().expect("hash"), Some(b1_hash));
    }
}

#[test]
fn concurrent_cached_reads_and_appends_never_deadlock() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(
        ArchiveLiteStore::open(
            dir.path(),
            ArchiveLiteConfig {
                codec: CompressionCodec::Snappy,
                blocks_per_segment: 16,
                diff_cache_capacity: 64,
                fsync_on_write: false,
            },
        )
        .expect("open"),
    );

    let contract = Address::from_low_u64_be(0xC001);
    let slot = slot_h256(1);
    let genesis_hash = H256::from_low_u64_be(0xF000);
    let b1_hash = H256::from_low_u64_be(0xF001);
    store
        .append_block(&ReverseBlockDiff {
            block_number: 1,
            block_hash: b1_hash,
            parent_hash: genesis_hash,
            account_diffs: vec![(
                contract,
                PrevAccountState::Present(AccountState {
                    nonce: 1,
                    balance: U256::zero(),
                    storage_root: H256::from_low_u64_be(0x1111),
                    code_hash: *EMPTY_KECCAK_HASH,
                }),
            )],
            storage_diffs: vec![(contract, slot, U256::from(1u64))],
            codes: vec![],
        })
        .expect("seed block 1");

    let live_tip = Arc::new(std::sync::RwLock::new((1u64, b1_hash)));
    let done = Arc::new(AtomicBool::new(false));

    struct DynamicTip(Arc<std::sync::RwLock<(u64, H256)>>);
    impl TipStateReader for DynamicTip {
        fn tip_block_number(&self) -> Result<u64, ArchiveLiteError> {
            Ok(self.0.read().expect("tip read").0)
        }
        fn tip_block_hash(&self) -> Result<H256, ArchiveLiteError> {
            Ok(self.0.read().expect("tip read").1)
        }
        fn get_account_state(
            &self,
            _address: Address,
        ) -> Result<Option<AccountState>, ArchiveLiteError> {
            Ok(None)
        }
        fn get_storage_slot(
            &self,
            _address: Address,
            _slot: H256,
        ) -> Result<U256, ArchiveLiteError> {
            Ok(U256::from(999u64))
        }
        fn get_account_code(&self, _code_hash: H256) -> Result<Option<Code>, ArchiveLiteError> {
            Ok(None)
        }
    }

    let mut handles = Vec::new();
    for _ in 0..4 {
        let s = Arc::clone(&store);
        let t = Arc::clone(&live_tip);
        let d = Arc::clone(&done);
        handles.push(std::thread::spawn(move || {
            let view = HistoricalStateView::new(s, Arc::new(DynamicTip(t)), osaka_chain_config());
            let mut ok_reads = 0usize;
            while !d.load(Ordering::Relaxed) {
                match view.storage_at(0, contract, slot) {
                    Ok(v) => {
                        assert_eq!(v, U256::from(1u64));
                        ok_reads += 1;
                    }
                    Err(ArchiveLiteError::TipMismatch(_)) => {}
                    Err(other) => panic!("unexpected concurrent read error: {other:?}"),
                }
            }
            ok_reads
        }));
    }

    let mut prev = b1_hash;
    for b in 2u64..=60 {
        let h = H256::from_low_u64_be(0xF000 + b);
        store
            .append_block(&ReverseBlockDiff {
                block_number: b,
                block_hash: h,
                parent_hash: prev,
                account_diffs: vec![(
                    contract,
                    PrevAccountState::Present(AccountState {
                        nonce: b,
                        balance: U256::zero(),
                        storage_root: H256::from_low_u64_be(0x1111 + b),
                        code_hash: *EMPTY_KECCAK_HASH,
                    }),
                )],
                storage_diffs: vec![(contract, slot, U256::from(b))],
                codes: vec![],
            })
            .expect("concurrent append");
        *live_tip.write().expect("tip write") = (b, h);
        prev = h;
    }

    done.store(true, Ordering::Relaxed);
    let total_ok: usize = handles
        .into_iter()
        .map(|h| h.join().expect("reader thread joined without deadlock"))
        .sum();
    assert!(total_ok > 0, "expected concurrent cached reads to succeed");
}

#[test]
fn strict_continuity_wipe_validation_empty_archive_auth_and_reorg_edge_cases() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(
        ArchiveLiteStore::open(
            dir.path(),
            ArchiveLiteConfig {
                codec: CompressionCodec::Snappy,
                blocks_per_segment: 8,
                diff_cache_capacity: 4,
                fsync_on_write: true,
            },
        )
        .expect("open"),
    );

    let hot_contract = Address::from_low_u64_be(0x7777);
    let hot_slot = slot_h256(42);
    let genesis_hash = H256::from_low_u64_be(0x5000);

    // 1. Empty archive header authentication: wrong header hash at live tip MUST fail closed!
    let empty_tip = InMemoryTipState {
        tip_block_number: 0,
        tip_block_hash: genesis_hash,
        ..Default::default()
    };
    let empty_view = HistoricalStateView::new(
        Arc::clone(&store),
        Arc::new(empty_tip),
        osaka_chain_config(),
    );
    let wrong_hdr = BlockHeader {
        number: 0,
        base_fee_per_gas: Some(1_000_000_000),
        ..Default::default()
    };
    assert!(matches!(
        empty_view.eth_call_at(
            0,
            &wrong_hdr,
            GenericTransaction {
                to: TxKind::Call(hot_contract),
                ..Default::default()
            }
        ),
        Err(ArchiveLiteError::InvalidInput(_))
    ));

    // 2. build_reverse_block_diff rejects stale pre_state, enforces cryptographic storage_root
    //    verification on wiped slots, and preserves historical absence on empty-account creation!
    let slot_a = slot_h256(10);
    let slot_b = slot_h256(20);
    let mut pre_slots_bt = BTreeMap::new();
    pre_slots_bt.insert(U256::from(10u64), U256::from(111u64));
    pre_slots_bt.insert(U256::from(20u64), U256::from(222u64));
    let real_pre_storage_root = compute_storage_root(&pre_slots_bt, &NativeCrypto);

    let mut pre_with_storage = InMemoryTipState {
        tip_block_number: 0,
        tip_block_hash: genesis_hash,
        ..Default::default()
    };
    pre_with_storage.accounts.insert(
        hot_contract,
        AccountState {
            nonce: 1,
            balance: U256::zero(),
            storage_root: real_pre_storage_root,
            code_hash: *EMPTY_KECCAK_HASH,
        },
    );
    // Stale block number (asking for block #5 when pre_state is #0) -> TipMismatch!
    assert!(matches!(
        build_reverse_block_diff(
            5,
            H256::from_low_u64_be(5),
            genesis_hash,
            &pre_with_storage,
            &[],
            &BTreeMap::new()
        ),
        Err(ArchiveLiteError::TipMismatch(_))
    ));
    let wipe_update = [AccountUpdate {
        address: hot_contract,
        removed: true,
        info: None,
        code: None,
        added_storage: Default::default(),
        removed_storage: true,
    }];
    // (a) Missing wiped_account_slots -> InvalidInput!
    assert!(matches!(
        build_reverse_block_diff(
            1,
            H256::from_low_u64_be(1),
            genesis_hash,
            &pre_with_storage,
            &wipe_update,
            &BTreeMap::new()
        ),
        Err(ArchiveLiteError::InvalidInput(_))
    ));
    // (b) Incomplete wipe (only 1 of 2 slots) -> fails compute_storage_root check!
    let mut incomplete_wipe = BTreeMap::new();
    incomplete_wipe.insert(hot_contract, vec![(slot_a, U256::from(111u64))]);
    assert!(matches!(
        build_reverse_block_diff(
            1,
            H256::from_low_u64_be(1),
            genesis_hash,
            &pre_with_storage,
            &wipe_update,
            &incomplete_wipe
        ),
        Err(ArchiveLiteError::InvalidInput(_))
    ));
    // (c) Spoofed slot value -> fails compute_storage_root check!
    let mut wrong_val_wipe = BTreeMap::new();
    wrong_val_wipe.insert(
        hot_contract,
        vec![(slot_a, U256::from(111u64)), (slot_b, U256::from(999u64))],
    );
    assert!(matches!(
        build_reverse_block_diff(
            1,
            H256::from_low_u64_be(1),
            genesis_hash,
            &pre_with_storage,
            &wipe_update,
            &wrong_val_wipe
        ),
        Err(ArchiveLiteError::InvalidInput(_))
    ));
    // (d) Duplicate slot key -> InvalidInput!
    let mut dup_wipe = BTreeMap::new();
    dup_wipe.insert(
        hot_contract,
        vec![
            (slot_a, U256::from(111u64)),
            (slot_a, U256::from(111u64)),
            (slot_b, U256::from(222u64)),
        ],
    );
    assert!(matches!(
        build_reverse_block_diff(
            1,
            H256::from_low_u64_be(1),
            genesis_hash,
            &pre_with_storage,
            &wipe_update,
            &dup_wipe
        ),
        Err(ArchiveLiteError::InvalidInput(_))
    ));
    // (e) Exact complete pre-state slots -> matches storage_root and succeeds!
    let mut exact_wipe = BTreeMap::new();
    exact_wipe.insert(
        hot_contract,
        vec![(slot_a, U256::from(111u64)), (slot_b, U256::from(222u64))],
    );
    let wipe_diff = build_reverse_block_diff(
        1,
        H256::from_low_u64_be(1),
        genesis_hash,
        &pre_with_storage,
        &wipe_update,
        &exact_wipe,
    )
    .expect("exact cryptographic wipe succeeds");
    assert_eq!(wipe_diff.storage_diffs.len(), 2);

    // (f) Empty-account creation (both `Some(AccountInfo::default())` AND ordered removal +
    //     `info: None` recreation) preserves `PrevAccountState::Absent` so historical reads return None!
    let empty_created_addr = Address::from_low_u64_be(0xE001);
    let empty_recreated_addr = Address::from_low_u64_be(0xE002);
    let empty_create_diff = build_reverse_block_diff(
        1,
        H256::from_low_u64_be(1),
        genesis_hash,
        &pre_with_storage,
        &[
            AccountUpdate {
                address: empty_created_addr,
                removed: false,
                info: Some(AccountInfo::default()),
                code: None,
                added_storage: Default::default(),
                removed_storage: false,
            },
            AccountUpdate {
                address: empty_recreated_addr,
                removed: true,
                info: None,
                code: None,
                added_storage: Default::default(),
                removed_storage: true,
            },
            AccountUpdate {
                address: empty_recreated_addr,
                removed: false,
                info: None,
                code: None,
                added_storage: Default::default(),
                removed_storage: false,
            },
        ],
        &BTreeMap::new(),
    )
    .expect("empty account creation & recreation diff");
    assert_eq!(
        empty_create_diff.lookup_account(empty_created_addr),
        Some(PrevAccountState::Absent)
    );
    assert_eq!(
        empty_create_diff.lookup_account(empty_recreated_addr),
        Some(PrevAccountState::Absent)
    );

    // 2b. Public `append_block` rejects storage-only diffs without matching account_diffs,
    //     contradictory non-zero storage on Absent / EMPTY_TRIE_HASH accounts, missing bytecode
    //     for Present accounts, and `u64::MAX` — leaving zero disk side effects!
    assert!(matches!(
        store.append_block(&ReverseBlockDiff {
            block_number: 1,
            block_hash: H256::from_low_u64_be(1),
            parent_hash: genesis_hash,
            account_diffs: vec![],
            storage_diffs: vec![(hot_contract, hot_slot, U256::from(1u64))],
            codes: vec![],
        }),
        Err(ArchiveLiteError::InvalidInput(_))
    ));
    assert!(matches!(
        store.append_block(&ReverseBlockDiff {
            block_number: 1,
            block_hash: H256::from_low_u64_be(1),
            parent_hash: genesis_hash,
            account_diffs: vec![(hot_contract, PrevAccountState::Absent)],
            storage_diffs: vec![(hot_contract, hot_slot, U256::from(1u64))],
            codes: vec![],
        }),
        Err(ArchiveLiteError::InvalidInput(_))
    ));
    assert!(matches!(
        store.append_block(&ReverseBlockDiff {
            block_number: 1,
            block_hash: H256::from_low_u64_be(1),
            parent_hash: genesis_hash,
            account_diffs: vec![(
                hot_contract,
                PrevAccountState::Present(AccountState {
                    nonce: 1,
                    balance: U256::zero(),
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash: *EMPTY_KECCAK_HASH,
                }),
            )],
            storage_diffs: vec![(hot_contract, hot_slot, U256::from(1u64))],
            codes: vec![],
        }),
        Err(ArchiveLiteError::InvalidInput(_))
    ));
    assert!(matches!(
        store.append_block(&ReverseBlockDiff {
            block_number: 1,
            block_hash: H256::from_low_u64_be(1),
            parent_hash: genesis_hash,
            account_diffs: vec![(
                hot_contract,
                PrevAccountState::Present(AccountState {
                    nonce: 1,
                    balance: U256::zero(),
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash: H256::from_low_u64_be(0xDEAD),
                }),
            )],
            storage_diffs: vec![],
            codes: vec![],
        }),
        Err(ArchiveLiteError::BytecodeIntegrity(_))
    ));
    assert!(matches!(
        store.append_block(&ReverseBlockDiff {
            block_number: u64::MAX,
            block_hash: H256::from_low_u64_be(1),
            parent_hash: genesis_hash,
            account_diffs: vec![],
            storage_diffs: vec![],
            codes: vec![],
        }),
        Err(ArchiveLiteError::InvalidInput(_))
    ));
    assert_eq!(store.tip_block().expect("still healthy & empty"), None);

    // 3. Append 40 blocks across 5 rotated segments, mutating `hot_slot` on 30 of the 40 blocks.
    let mut prev_hash = genesis_hash;
    let mut current_slot_val = U256::from(100u64);
    let mut expected_at_block: BTreeMap<u64, U256> = BTreeMap::new();
    expected_at_block.insert(0, current_slot_val);

    for b in 1u64..=40 {
        let block_hash = H256::from_low_u64_be(0x5000 + b);
        let mut account_diffs = Vec::new();
        let mut storage_diffs = Vec::new();
        if b % 4 != 0 {
            account_diffs.push((
                hot_contract,
                PrevAccountState::Present(AccountState {
                    nonce: 1,
                    balance: U256::zero(),
                    storage_root: H256::from_low_u64_be(0x7000 + b),
                    code_hash: *EMPTY_KECCAK_HASH,
                }),
            ));
            storage_diffs.push((hot_contract, hot_slot, current_slot_val));
            current_slot_val = U256::from(100 + b * 17);
        }
        store
            .append_block(&ReverseBlockDiff {
                block_number: b,
                block_hash,
                parent_hash: prev_hash,
                account_diffs,
                storage_diffs,
                codes: vec![],
            })
            .expect("append block");
        expected_at_block.insert(b, current_slot_val);
        prev_hash = block_hash;
    }

    assert_eq!(store.stats().expect("stats").segment_files, 5);

    // Non-contiguous block & wrong parent hash MUST fail closed.
    assert!(matches!(
        store.append_block(&ReverseBlockDiff {
            block_number: 42,
            block_hash: H256::from_low_u64_be(999),
            parent_hash: prev_hash,
            account_diffs: vec![],
            storage_diffs: vec![],
            codes: vec![],
        }),
        Err(ArchiveLiteError::ChainContinuity(_))
    ));
    assert!(matches!(
        store.append_block(&ReverseBlockDiff {
            block_number: 41,
            block_hash: H256::from_low_u64_be(999),
            parent_hash: H256::from_low_u64_be(0xDEAD),
            account_diffs: vec![],
            storage_diffs: vec![],
            codes: vec![],
        }),
        Err(ArchiveLiteError::ChainContinuity(_))
    ));

    let mut tip = InMemoryTipState {
        tip_block_number: 40,
        tip_block_hash: prev_hash,
        ..Default::default()
    };
    tip.storage
        .insert((hot_contract, hot_slot), current_slot_val);
    let view = HistoricalStateView::new(
        Arc::clone(&store),
        Arc::new(tip.clone()),
        osaka_chain_config(),
    );

    for b in 0u64..=40 {
        assert_eq!(
            view.storage_at(b, hot_contract, hot_slot).expect("storage"),
            expected_at_block[&b]
        );
    }

    // Missing in-window BLOCKHASH fails closed (does NOT silently return zero) when archive starts
    // at block #50 and lacks block #49!
    let base50_dir = tempfile::tempdir().expect("base50 dir");
    let base50_store = Arc::new(
        ArchiveLiteStore::open(base50_dir.path(), ArchiveLiteConfig::default()).expect("open"),
    );
    let b50_hash = H256::from_low_u64_be(50);
    let b51_hash = H256::from_low_u64_be(51);
    base50_store
        .append_block(&ReverseBlockDiff {
            block_number: 51,
            block_hash: b51_hash,
            parent_hash: b50_hash,
            account_diffs: vec![],
            storage_diffs: vec![],
            codes: vec![],
        })
        .expect("append b51");
    let base50_tip = InMemoryTipState {
        tip_block_number: 51,
        tip_block_hash: b51_hash,
        ..Default::default()
    };
    let base50_view = HistoricalStateView::new(
        Arc::clone(&base50_store),
        Arc::new(base50_tip),
        osaka_chain_config(),
    );
    // Block #50 is available (base_block_hash); block #49 is in-window [0..50] but missing -> Err!
    assert_eq!(
        base50_view.block_hash_for_call(51, 50).expect("b50 hash"),
        b50_hash
    );
    assert!(matches!(
        base50_view.block_hash_for_call(51, 49),
        Err(ArchiveLiteError::BlockOutOfRange(_))
    ));
    // Block #51 (self) is outside window -> Ok(H256::zero()) per Yellow Paper.
    assert_eq!(
        base50_view.block_hash_for_call(51, 51).expect("self"),
        H256::zero()
    );
    // Out-of-range target block on public `block_hash_for_call` MUST fail closed immediately!
    assert!(matches!(
        base50_view.block_hash_for_call(10, 9),
        Err(ArchiveLiteError::BlockOutOfRange(_))
    ));

    // Out-of-range block and mismatched tip hash MUST fail closed!
    assert!(matches!(
        view.storage_at(41, hot_contract, hot_slot),
        Err(ArchiveLiteError::BlockOutOfRange(_))
    ));
    let mut bad_tip = tip;
    bad_tip.tip_block_hash = H256::from_low_u64_be(0xBAD);
    let bad_view =
        HistoricalStateView::new(Arc::clone(&store), Arc::new(bad_tip), osaka_chain_config());
    assert!(matches!(
        bad_view.storage_at(10, hot_contract, hot_slot),
        Err(ArchiveLiteError::TipMismatch(_))
    ));

    // Explicit-root `EthrexStoreTipReader::at_state_root` MUST NOT fabricate H256::zero() for
    // `tip_block - 1` when the header is missing from EthrexStore!
    {
        let ethrex_store =
            Store::new("at-state-root-test", EngineType::InMemory).expect("in-memory store");
        let missing_tip_reader = EthrexStoreTipReader::at_state_root(
            ethrex_store,
            10,
            H256::from_low_u64_be(0x10),
            *EMPTY_TRIE_HASH,
        )
        .expect("at_state_root with absent header succeeds with None parent");
        assert_eq!(
            missing_tip_reader
                .get_canonical_block_hash(9)
                .expect("parent query"),
            None
        );
    }

    // Tampered bytecode returned by a live tip reader MUST fail closed with BytecodeIntegrity!
    {
        let real_code = Bytes::from_static(&[0x60, 0x01, 0x60, 0x00, 0xf3]);
        let expected_hash = H256(keccak_hash(&real_code));
        let tampered_code = Code::from_bytecode_unchecked(
            Bytes::from_static(&[0x60, 0x02, 0x60, 0x00, 0xf3]),
            expected_hash,
        );
        let mut bad_code_tip = InMemoryTipState {
            tip_block_number: 40,
            tip_block_hash: prev_hash,
            ..Default::default()
        };
        bad_code_tip.codes.insert(expected_hash, tampered_code);
        let bad_code_view = HistoricalStateView::new(
            Arc::clone(&store),
            Arc::new(bad_code_tip),
            osaka_chain_config(),
        );
        assert!(matches!(
            bad_code_view.code_by_hash(expected_hash),
            Err(ArchiveLiteError::BytecodeIntegrity(_))
        ));
    }

    // Rollback across multiple segments (40 -> 10), then all the way to base_block (0).
    assert_eq!(store.rollback_to(10).expect("rollback to 10"), 30);
    assert_eq!(store.stats().expect("stats").segment_files, 2);
    assert_eq!(store.rollback_to(0).expect("rollback to 0"), 10);
    assert_eq!(store.tip_block().expect("tip"), None);
    assert_eq!(store.stats().expect("stats").segment_files, 0);

    // Fresh append after full rollback works seamlessly.
    store
        .append_block(&ReverseBlockDiff {
            block_number: 1,
            block_hash: H256::from_low_u64_be(0x9001),
            parent_hash: genesis_hash,
            account_diffs: vec![(
                hot_contract,
                PrevAccountState::Present(AccountState {
                    nonce: 1,
                    balance: U256::zero(),
                    storage_root: H256::from_low_u64_be(0x9000),
                    code_hash: *EMPTY_KECCAK_HASH,
                }),
            )],
            storage_diffs: vec![(hot_contract, hot_slot, U256::from(100u64))],
            codes: vec![],
        })
        .expect("append after full rollback");
    assert_eq!(store.tip_block().expect("tip"), Some(1));
}

#[test]
fn synthetic_5000_mutations_compression_and_cold_vs_warm_rewind_benchmark() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = ArchiveLiteConfig {
        codec: CompressionCodec::Deflate,
        blocks_per_segment: 64,
        diff_cache_capacity: 128,
        fsync_on_write: false,
    };
    let contracts: Vec<Address> = (0u64..10)
        .map(|i| Address::from_low_u64_be(0xA000 + i))
        .collect();
    let eoas: Vec<Address> = (0u64..20)
        .map(|i| Address::from_low_u64_be(0xB000 + i))
        .collect();
    let genesis_hash = H256::from_low_u64_be(0x10000);
    let mut prev_hash = genesis_hash;

    let mut tip_accounts: BTreeMap<Address, AccountState> = BTreeMap::new();
    let mut tip_storage: BTreeMap<(Address, H256), U256> = BTreeMap::new();
    for &e in &eoas {
        tip_accounts.insert(
            e,
            AccountState {
                nonce: 0,
                balance: U256::from(1_000_000u64),
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: *EMPTY_KECCAK_HASH,
            },
        );
    }
    for (idx, &c) in contracts.iter().enumerate() {
        tip_accounts.insert(
            c,
            AccountState {
                nonce: 1,
                balance: U256::zero(),
                storage_root: H256::from_low_u64_be(0xC000 + idx as u64),
                code_hash: *EMPTY_KECCAK_HASH,
            },
        );
    }

    let mut snap_block_25_slot0 = U256::zero();
    {
        let store = ArchiveLiteStore::open(dir.path(), config.clone()).expect("open");
        for b in 1u64..=100 {
            let block_hash = H256::from_low_u64_be(0x10000 + b);
            let mut account_diffs = Vec::new();
            for i in 0..10usize {
                let e = eoas[(i + b as usize) % eoas.len()];
                let pre = tip_accounts[&e];
                account_diffs.push((e, PrevAccountState::Present(pre)));
                let post = AccountState {
                    nonce: pre.nonce + 1,
                    balance: pre.balance + U256::from(b * 100 + i as u64),
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash: *EMPTY_KECCAK_HASH,
                };
                tip_accounts.insert(e, post);
            }
            for &c in &contracts {
                let pre = tip_accounts[&c];
                account_diffs.push((c, PrevAccountState::Present(pre)));
                let post = AccountState {
                    nonce: pre.nonce,
                    balance: pre.balance,
                    storage_root: H256::from_low_u64_be(
                        0xD000 + b * 16 + u64::from(c.to_fixed_bytes()[19]),
                    ),
                    code_hash: *EMPTY_KECCAK_HASH,
                };
                tip_accounts.insert(c, post);
            }
            let mut storage_diffs = Vec::new();
            for s_idx in 0..30u64 {
                let c = contracts[(s_idx % 10) as usize];
                let slot = slot_h256(s_idx);
                let pre_v = tip_storage.get(&(c, slot)).copied().unwrap_or_default();
                storage_diffs.push((c, slot, pre_v));
                let post_v = U256::from(b * 1000 + s_idx);
                tip_storage.insert((c, slot), post_v);
            }
            if b == 25 {
                snap_block_25_slot0 = tip_storage[&(contracts[0], slot_h256(0))];
            }
            let diff = ReverseBlockDiff {
                block_number: b,
                block_hash,
                parent_hash: prev_hash,
                account_diffs,
                storage_diffs,
                codes: vec![],
            }
            .canonicalize()
            .expect("canonicalize");
            store.append_block(&diff).expect("append");
            prev_hash = block_hash;
        }
    }

    // Reopen fresh with an EMPTY application LRU diff cache (OS page cache is warm after open's
    // segment scan) so the first read measures genuine LRU-cold segment seek + CRC32C + Deflate
    // decode, and the second read measures LRU-warm hit latency!
    let reopened = Arc::new(ArchiveLiteStore::open(dir.path(), config).expect("reopen cold"));
    let tip = InMemoryTipState {
        tip_block_number: 100,
        tip_block_hash: prev_hash,
        accounts: tip_accounts.into_iter().collect(),
        storage: tip_storage.into_iter().collect(),
        ..Default::default()
    };
    let view = HistoricalStateView::new(Arc::clone(&reopened), Arc::new(tip), osaka_chain_config());
    let vm_db = view.vm_db_at(25).expect("vm_db_at 25");

    let t_lru_cold = Instant::now();
    let val_25_cold = vm_db
        .get_storage_slot(contracts[0], slot_h256(0))
        .expect("LRU-cold rewind block 25")
        .expect("slot value");
    let lru_cold_rewind_us = t_lru_cold.elapsed().as_micros();
    assert_eq!(val_25_cold, snap_block_25_slot0);
    let after_cold = vm_db.stats_snapshot();
    assert_eq!(after_cold.segment_reads, 1);
    assert_eq!(after_cold.cache_hits, 0);

    let t_lru_warm = Instant::now();
    let val_25_warm = vm_db
        .get_storage_slot(contracts[0], slot_h256(0))
        .expect("LRU-warm rewind block 25")
        .expect("slot value");
    let lru_warm_rewind_us = t_lru_warm.elapsed().as_micros();
    assert_eq!(val_25_warm, snap_block_25_slot0);
    let after_warm = vm_db.stats_snapshot();
    assert_eq!(after_warm.segment_reads, 1);
    assert_eq!(after_warm.cache_hits, 1);

    let stats = reopened.stats().expect("stats");
    assert_eq!(stats.total_mutations(), 5_000);
    assert!(stats.manifest_bytes > 0);
    assert!(
        stats.compression_ratio() > 1.5,
        "expected >1.5x compression on 5,000 synthetic mutations, got {:.2}x",
        stats.compression_ratio()
    );
    eprintln!(
        "ArchiveLite synthetic 5,000-mutation benchmark (20 accts + 30 slots/block): blocks={} segments={} \
         mutations={} uncompressed={}B compressed_segs={}B sharded_indexes={}B manifest={}B total_disk={}B \
         ratio={:.2}x bytes/mutation={:.1}B lru_cold_rewind_b25={}us lru_warm_rewind_b25={}us",
        stats.blocks_stored,
        stats.segment_files,
        stats.total_mutations(),
        stats.uncompressed_diff_bytes,
        stats.compressed_segment_bytes,
        stats.index_file_bytes,
        stats.manifest_bytes,
        stats.total_disk_bytes(),
        stats.compression_ratio(),
        stats.bytes_per_mutation(),
        lru_cold_rewind_us,
        lru_warm_rewind_us,
    );
}
