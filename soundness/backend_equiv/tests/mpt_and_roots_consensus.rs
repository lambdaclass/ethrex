#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! `P0.C5` — Exhaustive MPT / State-Root / Receipts / Logs-Bloom / Withdrawals / EIP-7685
//! Requests-Hash Differential Consensus Matrix.
//!
//! Standalone integration test binary (`cargo test --locked --manifest-path soundness/Cargo.toml
//! -p ethrex-soundness-backend-equiv --test mpt_and_roots_consensus -- --test-threads=1`),
//! intentionally kept independent of `soundness/Makefile` for conflict-free staging (while the
//! EIP-6110 production fix in `crates/common/types/requests.rs` also carries its own in-crate unit
//! tests run on every PR by standard workspace CI).
//!
//! Independently verifies Ethereum Yellow Paper & Prague/Osaka consensus root invariants across:
//! - **EthrexDB v6** inline-Merkle v2 (live overlay + `checkpoint_inline_merkle_v2_through` +
//!   `verify_inline_merkle_v2()` + cold drop-and-reopen from disk),
//! - **Cold sequential in-memory MPT**, and
//! - **Standalone from-scratch Yellow Paper Appendix B/C/D RLP + MPT + Bloom + EIP-2718 +
//!   EIP-4895 + EIP-7685 reference oracles** implemented directly in this file (sharing ZERO
//!   production RLP/trie/root/bloom/request-hash encoding helpers!).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use ethrex_blockchain::error::{ChainError, InvalidBlockError};
use ethrex_blockchain::flat_state_cache::FlatStateCacheBudget;
use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_blockchain::{Blockchain, BlockchainOptions};
use ethrex_common::constants::{DEPOSIT_TOPIC, EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH};
use ethrex_common::types::requests::Deposit;
use ethrex_common::types::{
    AccountInfo, AccountUpdate, Block, BlockBody, BlockHeader, Code, DEFAULT_BUILDER_GAS_CEIL,
    EIP2930Transaction, EIP4844Transaction, ELASTICITY_MULTIPLIER, Genesis, GenesisAccount,
    LegacyTransaction, Log, Receipt, Transaction, TxKind, TxType, Withdrawal,
};
use ethrex_common::utils::keccak;
use ethrex_common::{Address, Bloom, H256, U256};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_backend_equiv::{
    assert_ethrexdb_code_slab_attached, sign_eip7702_authorization, sign_eip7702_tx,
};
use ethrex_soundness_parallel_equiv::{
    FEE_RECIPIENT, TestAccount, build_test_genesis, derive_create_address, encode_u256,
    independently_reconstruct_state_root,
};
use ethrex_storage::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
use ethrex_storage::{EngineType, EthrexDbConfig, Store, StoreConfig, UpdateBatch};
use ethrex_vm::system_contracts::{
    CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS, SYSTEM_ADDRESS, WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
};
use secp256k1::{Message, SECP256K1};

// ============================================================================
// Standalone Yellow Paper Appendix B/C/D RLP + MPT + Bloom + EIP-2718/4895/7685
// Reference Oracles (ZERO calls to ethrex_rlp::encode, ethrex_trie::Trie,
// OrderedTrie, bloom_from_logs, or compute_*_root!)
// ============================================================================

#[derive(Default, Debug, Clone)]
struct MptBoundaryStats {
    inline_child_lt32: usize,
    inline_31_hits: usize,
    hash_32_hits: usize,
    hash_33_hits: usize,
    leaf_nodes: usize,
    extension_nodes: usize,
    branch_nodes: usize,
    branch_full_16_hits: usize,
}

fn minimal_be_u64(v: u64) -> Vec<u8> {
    if v == 0 {
        return Vec::new();
    }
    let be = v.to_be_bytes();
    let first_nz = be.iter().position(|&b| b != 0).unwrap_or(be.len());
    be[first_nz..].to_vec()
}

fn minimal_be_usize(v: usize) -> Vec<u8> {
    minimal_be_u64(u64::try_from(v).unwrap_or_else(|e| panic!("usize->u64 overflow: {e}")))
}

fn minimal_be_u256(v: U256) -> Vec<u8> {
    if v.is_zero() {
        return Vec::new();
    }
    let be = v.to_big_endian();
    let first_nz = be.iter().position(|&b| b != 0).unwrap_or(be.len());
    be[first_nz..].to_vec()
}

/// Pure Yellow Paper Appendix B RLP byte-string encoder.
fn yp_rlp_bytes(data: &[u8]) -> Vec<u8> {
    if data.len() == 1 && data[0] < 0x80 {
        return vec![data[0]];
    }
    if data.len() <= 55 {
        let len_byte = u8::try_from(0x80 + data.len())
            .unwrap_or_else(|e| panic!("short RLP length overflow: {e}"));
        let mut out = Vec::with_capacity(1 + data.len());
        out.push(len_byte);
        out.extend_from_slice(data);
        return out;
    }
    let len_be = minimal_be_usize(data.len());
    let prefix = u8::try_from(0xb7 + len_be.len())
        .unwrap_or_else(|e| panic!("long RLP prefix overflow: {e}"));
    let mut out = Vec::with_capacity(1 + len_be.len() + data.len());
    out.push(prefix);
    out.extend_from_slice(&len_be);
    out.extend_from_slice(data);
    out
}

fn yp_rlp_u64(v: u64) -> Vec<u8> {
    yp_rlp_bytes(&minimal_be_u64(v))
}

fn yp_rlp_u256(v: U256) -> Vec<u8> {
    yp_rlp_bytes(&minimal_be_u256(v))
}

/// Pure Yellow Paper Appendix B RLP list encoder from pre-encoded RLP items.
fn yp_rlp_list(items: &[Vec<u8>]) -> Vec<u8> {
    let payload_len: usize = items.iter().map(Vec::len).sum();
    let mut out = if payload_len <= 55 {
        let len_byte = u8::try_from(0xc0 + payload_len)
            .unwrap_or_else(|e| panic!("short list RLP length overflow: {e}"));
        let mut v = Vec::with_capacity(1 + payload_len);
        v.push(len_byte);
        v
    } else {
        let len_be = minimal_be_usize(payload_len);
        let prefix = u8::try_from(0xf7 + len_be.len())
            .unwrap_or_else(|e| panic!("long list RLP prefix overflow: {e}"));
        let mut v = Vec::with_capacity(1 + len_be.len() + payload_len);
        v.push(prefix);
        v.extend_from_slice(&len_be);
        v
    };
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

fn bytes_to_nibbles(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(b >> 4);
        out.push(b & 0x0f);
    }
    out
}

/// Yellow Paper Appendix C Hex-Prefix (HP) encoding.
fn hp_encode(nibbles: &[u8], is_leaf: bool) -> Vec<u8> {
    let flag = if is_leaf { 0x20u8 } else { 0x00u8 };
    let odd = nibbles.len() % 2 == 1;
    let mut out = Vec::with_capacity(1 + nibbles.len() / 2);
    if odd {
        out.push(flag | 0x10 | nibbles[0]);
        for pair in nibbles[1..].as_chunks::<2>().0 {
            out.push((pair[0] << 4) | pair[1]);
        }
    } else {
        out.push(flag);
        for pair in nibbles.as_chunks::<2>().0 {
            out.push((pair[0] << 4) | pair[1]);
        }
    }
    out
}

/// Recursive Yellow Paper Appendix D MPT node encoder returning the raw RLP bytes of the node
/// (before the caller decides whether to inline `< 32` bytes or hash `>= 32` bytes).
fn yp_encode_node(entries: &[(&[u8], &[u8])], stats: &mut MptBoundaryStats) -> Vec<u8> {
    if entries.is_empty() {
        return vec![0x80];
    }
    if entries.len() == 1 {
        stats.leaf_nodes += 1;
        let (path, val) = entries[0];
        let hp = yp_rlp_bytes(&hp_encode(path, true));
        let v = yp_rlp_bytes(val);
        return yp_rlp_list(&[hp, v]);
    }

    let first = entries[0].0;
    let last = entries[entries.len() - 1].0;
    let common_len = first
        .iter()
        .zip(last.iter())
        .take_while(|(a, b)| a == b)
        .count();

    if common_len > 0 {
        stats.extension_nodes += 1;
        let stripped: Vec<(&[u8], &[u8])> = entries
            .iter()
            .map(|&(p, v)| (&p[common_len..], v))
            .collect();
        let child_rlp = yp_encode_node(&stripped, stats);
        let child_ref = yp_child_ref(&child_rlp, stats);
        let hp = yp_rlp_bytes(&hp_encode(&first[..common_len], false));
        return yp_rlp_list(&[hp, child_ref]);
    }

    stats.branch_nodes += 1;
    let mut buckets: [Vec<(&[u8], &[u8])>; 16] = std::array::from_fn(|_| Vec::new());
    let mut branch_val: Option<&[u8]> = None;
    for &(path, val) in entries {
        if path.is_empty() {
            branch_val = Some(val);
        } else {
            let idx = usize::from(path[0]);
            buckets[idx].push((&path[1..], val));
        }
    }
    let populated_children = buckets.iter().filter(|b| !b.is_empty()).count();
    if populated_children == 16 {
        stats.branch_full_16_hits += 1;
    }

    let mut items: Vec<Vec<u8>> = Vec::with_capacity(17);
    for bucket in &buckets {
        if bucket.is_empty() {
            items.push(vec![0x80]);
        } else {
            let child_rlp = yp_encode_node(bucket, stats);
            items.push(yp_child_ref(&child_rlp, stats));
        }
    }
    match branch_val {
        Some(v) => items.push(yp_rlp_bytes(v)),
        None => items.push(vec![0x80]),
    }
    yp_rlp_list(&items)
}

/// Yellow Paper child reference rule: inline raw RLP if `len < 32`, else `RLP(keccak256(rlp))`.
fn yp_child_ref(child_rlp: &[u8], stats: &mut MptBoundaryStats) -> Vec<u8> {
    match child_rlp.len() {
        31 => stats.inline_31_hits += 1,
        32 => stats.hash_32_hits += 1,
        33 => stats.hash_33_hits += 1,
        _ => {}
    }
    if child_rlp.len() < 32 {
        stats.inline_child_lt32 += 1;
        child_rlp.to_vec()
    } else {
        let h = keccak(child_rlp);
        yp_rlp_bytes(&h.0)
    }
}

/// Compute exact Yellow Paper MPT root over raw `(key_bytes, val_bytes)` map (unhashed keys).
fn yellow_paper_mpt_root_with_stats(
    entries: &BTreeMap<Vec<u8>, Vec<u8>>,
    stats: &mut MptBoundaryStats,
) -> H256 {
    if entries.is_empty() {
        return keccak([0x80]);
    }
    let mut nibble_entries: Vec<(Vec<u8>, &[u8])> = entries
        .iter()
        .map(|(k, v)| (bytes_to_nibbles(k), v.as_slice()))
        .collect();
    nibble_entries.sort_by(|a, b| a.0.cmp(&b.0));
    let slices: Vec<(&[u8], &[u8])> = nibble_entries
        .iter()
        .map(|(k, v)| (k.as_slice(), *v))
        .collect();
    let root_rlp = yp_encode_node(&slices, stats);
    keccak(&root_rlp)
}

fn yellow_paper_mpt_root(entries: &BTreeMap<Vec<u8>, Vec<u8>>) -> H256 {
    let mut stats = MptBoundaryStats::default();
    yellow_paper_mpt_root_with_stats(entries, &mut stats)
}

/// Compute exact Yellow Paper ordered trie root (`yp_rlp_u64(index) -> item_bytes`).
fn yellow_paper_ordered_trie_root(items: &[Vec<u8>]) -> H256 {
    let mut map = BTreeMap::new();
    for (idx, item) in items.iter().enumerate() {
        let idx_u64 = u64::try_from(idx).unwrap_or_else(|e| panic!("idx overflow: {e}"));
        map.insert(yp_rlp_u64(idx_u64), item.clone());
    }
    yellow_paper_mpt_root(&map)
}

/// Compute exact Yellow Paper Logs Bloom (Eq. 24-27) from raw logs.
fn yellow_paper_bloom_from_logs(logs: &[Log]) -> Bloom {
    let mut bits = [0u8; 256];
    let mut add_item = |data: &[u8]| {
        let h = keccak(data).0;
        for k in 0..3 {
            let bit_idx = ((usize::from(h[2 * k]) << 8) | usize::from(h[2 * k + 1])) & 0x07ff;
            let byte_pos = 255 - (bit_idx / 8);
            let bit_in_byte = bit_idx % 8;
            bits[byte_pos] |= 1u8 << bit_in_byte;
        }
    };
    for log in logs {
        add_item(&log.address.0);
        for topic in &log.topics {
            add_item(&topic.0);
        }
    }
    Bloom::from(bits)
}

/// Independently encode a `Log` per Yellow Paper: `rlp([address, [topic_0, ...], data])`.
fn yellow_paper_encode_log(log: &Log) -> Vec<u8> {
    let topics: Vec<Vec<u8>> = log.topics.iter().map(|t| yp_rlp_bytes(&t.0)).collect();
    yp_rlp_list(&[
        yp_rlp_bytes(&log.address.0),
        yp_rlp_list(&topics),
        yp_rlp_bytes(&log.data),
    ])
}

/// Independently encode a consensus receipt per EIP-2718:
/// `[type_byte] || rlp([status, cumulative_gas_used, bloom, logs])`.
fn yellow_paper_encode_receipt(receipt: &Receipt) -> Vec<u8> {
    let bloom = yellow_paper_bloom_from_logs(&receipt.logs);
    let logs: Vec<Vec<u8>> = receipt.logs.iter().map(yellow_paper_encode_log).collect();
    let list_rlp = yp_rlp_list(&[
        yp_rlp_u64(u64::from(receipt.succeeded)),
        yp_rlp_u64(receipt.cumulative_gas_used),
        yp_rlp_bytes(&bloom.0),
        yp_rlp_list(&logs),
    ]);
    if receipt.tx_type == TxType::Legacy {
        list_rlp
    } else {
        let mut out = Vec::with_capacity(1 + list_rlp.len());
        out.push(receipt.tx_type as u8);
        out.extend_from_slice(&list_rlp);
        out
    }
}

/// Independently encode an EIP-4895 `Withdrawal`: `rlp([index, validator_index, address, amount])`.
fn yellow_paper_encode_withdrawal(w: &Withdrawal) -> Vec<u8> {
    yp_rlp_list(&[
        yp_rlp_u64(w.index),
        yp_rlp_u64(w.validator_index),
        yp_rlp_bytes(&w.address.0),
        yp_rlp_u64(w.amount),
    ])
}

fn yp_encode_tx_kind(kind: &TxKind) -> Vec<u8> {
    match kind {
        TxKind::Call(addr) => yp_rlp_bytes(&addr.0),
        TxKind::Create => yp_rlp_bytes(&[]),
    }
}

fn yp_encode_access_list(list: &[(Address, Vec<H256>)]) -> Vec<u8> {
    let items: Vec<Vec<u8>> = list
        .iter()
        .map(|(addr, keys)| {
            let ks: Vec<Vec<u8>> = keys.iter().map(|k| yp_rlp_bytes(&k.0)).collect();
            yp_rlp_list(&[yp_rlp_bytes(&addr.0), yp_rlp_list(&ks)])
        })
        .collect();
    yp_rlp_list(&items)
}

/// Independently encode consensus Ethereum transactions (Types 0, 1, 2, 3, 4) directly from their
/// struct fields per Yellow Paper / EIP-2718 / EIP-2930 / EIP-1559 / EIP-4844 / EIP-7702.
fn yellow_paper_encode_tx(tx: &Transaction) -> Vec<u8> {
    match tx {
        Transaction::LegacyTransaction(t) => yp_rlp_list(&[
            yp_rlp_u64(t.nonce),
            yp_rlp_u256(t.gas_price),
            yp_rlp_u64(t.gas),
            yp_encode_tx_kind(&t.to),
            yp_rlp_u256(t.value),
            yp_rlp_bytes(&t.data),
            yp_rlp_u256(t.v),
            yp_rlp_u256(t.r),
            yp_rlp_u256(t.s),
        ]),
        Transaction::EIP2930Transaction(t) => {
            let body = yp_rlp_list(&[
                yp_rlp_u64(t.chain_id),
                yp_rlp_u64(t.nonce),
                yp_rlp_u256(t.gas_price),
                yp_rlp_u64(t.gas_limit),
                yp_encode_tx_kind(&t.to),
                yp_rlp_u256(t.value),
                yp_rlp_bytes(&t.data),
                yp_encode_access_list(&t.access_list),
                yp_rlp_u256(t.signature_y_parity),
                yp_rlp_u256(t.signature_r),
                yp_rlp_u256(t.signature_s),
            ]);
            let mut out = Vec::with_capacity(1 + body.len());
            out.push(0x01);
            out.extend_from_slice(&body);
            out
        }
        Transaction::EIP1559Transaction(t) => {
            let body = yp_rlp_list(&[
                yp_rlp_u64(t.chain_id),
                yp_rlp_u64(t.nonce),
                yp_rlp_u256(t.max_priority_fee_per_gas),
                yp_rlp_u256(t.max_fee_per_gas),
                yp_rlp_u64(t.gas_limit),
                yp_encode_tx_kind(&t.to),
                yp_rlp_u256(t.value),
                yp_rlp_bytes(&t.data),
                yp_encode_access_list(&t.access_list),
                yp_rlp_u256(t.signature_y_parity),
                yp_rlp_u256(t.signature_r),
                yp_rlp_u256(t.signature_s),
            ]);
            let mut out = Vec::with_capacity(1 + body.len());
            out.push(0x02);
            out.extend_from_slice(&body);
            out
        }
        Transaction::EIP4844Transaction(t) => {
            let blob_hashes: Vec<Vec<u8>> = t
                .blob_versioned_hashes
                .iter()
                .map(|h| yp_rlp_bytes(&h.0))
                .collect();
            let body = yp_rlp_list(&[
                yp_rlp_u64(t.chain_id),
                yp_rlp_u64(t.nonce),
                yp_rlp_u256(t.max_priority_fee_per_gas),
                yp_rlp_u256(t.max_fee_per_gas),
                yp_rlp_u64(t.gas),
                yp_rlp_bytes(&t.to.0),
                yp_rlp_u256(t.value),
                yp_rlp_bytes(&t.data),
                yp_encode_access_list(&t.access_list),
                yp_rlp_u256(t.max_fee_per_blob_gas),
                yp_rlp_list(&blob_hashes),
                yp_rlp_u256(t.signature_y_parity),
                yp_rlp_u256(t.signature_r),
                yp_rlp_u256(t.signature_s),
            ]);
            let mut out = Vec::with_capacity(1 + body.len());
            out.push(0x03);
            out.extend_from_slice(&body);
            out
        }
        Transaction::EIP7702Transaction(t) => {
            let auths: Vec<Vec<u8>> = t
                .authorization_list
                .iter()
                .map(|a| {
                    yp_rlp_list(&[
                        yp_rlp_u256(a.chain_id),
                        yp_rlp_bytes(&a.address.0),
                        yp_rlp_u64(a.nonce),
                        yp_rlp_u256(a.y_parity),
                        yp_rlp_u256(a.r_signature),
                        yp_rlp_u256(a.s_signature),
                    ])
                })
                .collect();
            let body = yp_rlp_list(&[
                yp_rlp_u64(t.chain_id),
                yp_rlp_u64(t.nonce),
                yp_rlp_u256(t.max_priority_fee_per_gas),
                yp_rlp_u256(t.max_fee_per_gas),
                yp_rlp_u64(t.gas_limit),
                yp_rlp_bytes(&t.to.0),
                yp_rlp_u256(t.value),
                yp_rlp_bytes(&t.data),
                yp_encode_access_list(&t.access_list),
                yp_rlp_list(&auths),
                yp_rlp_u256(t.signature_y_parity),
                yp_rlp_u256(t.signature_r),
                yp_rlp_u256(t.signature_s),
            ]);
            let mut out = Vec::with_capacity(1 + body.len());
            out.push(0x04);
            out.extend_from_slice(&body);
            out
        }
        other => panic!("unexpected tx variant in P0.C5 reference encoder: {other:?}"),
    }
}

/// Compute exact EIP-7685 `requests_hash` from `(request_type, payload)` pairs:
/// sorted strictly by `request_type`, skipping empty payloads, hashing
/// `sha256(concat(sha256(type_byte || payload)))`.
fn yellow_paper_requests_hash(requests: &[(u8, &[u8])]) -> H256 {
    let mut sorted: Vec<(u8, &[u8])> = requests
        .iter()
        .copied()
        .filter(|(_, payload)| !payload.is_empty())
        .collect();
    sorted.sort_by_key(|(ty, _)| *ty);

    let mut concat = Vec::with_capacity(sorted.len() * 32);
    for (ty, payload) in sorted {
        let mut typed = Vec::with_capacity(1 + payload.len());
        typed.push(ty);
        typed.extend_from_slice(payload);
        concat.extend_from_slice(&NativeCrypto.sha256(&typed));
    }
    H256::from(NativeCrypto.sha256(&concat))
}

#[derive(Clone, Debug)]
struct RefAccount {
    nonce: u64,
    balance: U256,
    code_hash: H256,
    storage: BTreeMap<H256, U256>,
}

impl Default for RefAccount {
    fn default() -> Self {
        Self {
            nonce: 0,
            balance: U256::zero(),
            code_hash: *EMPTY_KECCAK_HASH,
            storage: BTreeMap::new(),
        }
    }
}

fn yellow_paper_storage_root(storage: &BTreeMap<H256, U256>, stats: &mut MptBoundaryStats) -> H256 {
    let mut trie_entries = BTreeMap::new();
    for (&slot, &val) in storage {
        if !val.is_zero() {
            let hashed_slot = keccak(slot.0).0.to_vec();
            trie_entries.insert(hashed_slot, yp_rlp_u256(val));
        }
    }
    yellow_paper_mpt_root_with_stats(&trie_entries, stats)
}

fn yellow_paper_state_root(
    world: &BTreeMap<Address, RefAccount>,
    stats: &mut MptBoundaryStats,
) -> H256 {
    let mut state_entries = BTreeMap::new();
    for (&addr, acct) in world {
        let storage_root = yellow_paper_storage_root(&acct.storage, stats);
        let acct_rlp = yp_rlp_list(&[
            yp_rlp_u64(acct.nonce),
            yp_rlp_u256(acct.balance),
            yp_rlp_bytes(&storage_root.0),
            yp_rlp_bytes(&acct.code_hash.0),
        ]);
        state_entries.insert(keccak(addr.0).0.to_vec(), acct_rlp);
    }
    yellow_paper_mpt_root_with_stats(&state_entries, stats)
}

fn apply_account_updates_to_ref(
    world: &mut BTreeMap<Address, RefAccount>,
    updates: &[AccountUpdate],
) {
    for upd in updates {
        if upd.removed {
            world.remove(&upd.address);
            continue;
        }
        let entry = world.entry(upd.address).or_default();
        if upd.removed_storage {
            entry.storage.clear();
        }
        if let Some(info) = &upd.info {
            entry.nonce = info.nonce;
            entry.balance = info.balance;
            entry.code_hash = info.code_hash;
        }
        for (&slot, &val) in &upd.added_storage {
            if val.is_zero() {
                entry.storage.remove(&slot);
            } else {
                entry.storage.insert(slot, val);
            }
        }
    }
}

// ============================================================================
// Shared Isolated Store & EVM Assembly Helpers
// ============================================================================

fn assert_no_external_storage_path_overrides() {
    for var in [
        "ETHREXDB_CODE_SLAB_PATH",
        "ETHREXDB_SFLT_PATH",
        "ETHREXDB_LIDX_PATH",
        "ETHREX_STORAGE_BACKEND",
        "ETHREXDB_TIGHT_STREAM",
    ] {
        assert!(
            std::env::var_os(var).is_none(),
            "external storage/runtime override {var} must be unset for isolated EthrexDB soundness tests"
        );
    }
    if let Ok(raw) = std::env::var("ETHREXDB_CODE_SLAB") {
        let trimmed = raw.trim();
        assert!(
            trimmed.is_empty()
                || matches!(trimmed.to_ascii_lowercase().as_str(), "1" | "true" | "on"),
            "ETHREXDB_CODE_SLAB is set to an incompatible/disabled value; CodeSlab is required by this soundness suite"
        );
    }
}

fn open_memory_cold_store(path: &Path) -> Store {
    Store::new_with_config(
        path,
        EngineType::InMemory,
        StoreConfig {
            history_cache_size: 32 * 1024 * 1024,
            ..Default::default()
        },
    )
    .unwrap_or_else(|e| panic!("open in-memory MPT at {}: {e}", path.display()))
}

fn open_ethrexdb_store(path: &Path) -> (Store, Arc<EthrexDbHybridBackend>) {
    assert_no_external_storage_path_overrides();
    let cfg = EthrexDbConfig {
        code_slab: Some(true),
        ..Default::default()
    };
    let backend = Arc::new(
        EthrexDbHybridBackend::open_with_config(path, 32 * 1024 * 1024, &cfg)
            .unwrap_or_else(|e| panic!("open EthrexDbHybrid at {}: {e}", path.display())),
    );
    let store = Store::from_backend_for_test(backend.clone(), path)
        .unwrap_or_else(|e| panic!("wrap EthrexDbHybrid Store at {}: {e}", path.display()));
    (store, backend)
}

fn build_cold_serial_blockchain(store: Store) -> Blockchain {
    Blockchain::new(
        store,
        BlockchainOptions {
            min_tip_wei: 0,
            mempool_prewarm_enabled: false,
            precompile_cache_enabled: false,
            bal_parallel_exec_enabled: false,
            bal_prefetch_enabled: false,
            ..Default::default()
        },
    )
    .with_flat_state_cache(FlatStateCacheBudget::default())
}

fn build_optimized_blockchain(store: Store) -> Blockchain {
    Blockchain::new(
        store,
        BlockchainOptions {
            min_tip_wei: 0,
            mempool_prewarm_enabled: false,
            precompile_cache_enabled: true,
            bal_parallel_exec_enabled: true,
            bal_prefetch_enabled: true,
            ..Default::default()
        },
    )
    .with_flat_state_cache(FlatStateCacheBudget {
        slot_bytes: 8 * 1024 * 1024,
        account_bytes: 4 * 1024 * 1024,
    })
}

fn decode_fresh_block(block: &Block) -> Block {
    let raw = block.encode_to_vec();
    Block::decode(&raw).unwrap_or_else(|e| panic!("fresh RLP decode: {e}"))
}

fn make_payload_args(
    parent: H256,
    timestamp: u64,
    fee_recipient: Address,
    random: H256,
    beacon_root: Option<H256>,
    withdrawals: Vec<Withdrawal>,
) -> BuildPayloadArgs {
    BuildPayloadArgs {
        parent,
        timestamp,
        fee_recipient,
        random,
        withdrawals: Some(withdrawals),
        beacon_root,
        version: 3,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        slot_number: None,
    }
}

/// Minimal deterministic EVM bytecode assembler.
struct Asm {
    code: Vec<u8>,
}

impl Asm {
    fn new() -> Self {
        Self { code: Vec::new() }
    }
    fn pc(&self) -> usize {
        self.code.len()
    }
    fn op(&mut self, opcode: u8) -> &mut Self {
        self.code.push(opcode);
        self
    }
    fn push1(&mut self, v: u8) -> &mut Self {
        self.code.push(0x60);
        self.code.push(v);
        self
    }
    fn push2(&mut self, v: u16) -> &mut Self {
        self.code.push(0x61);
        self.code.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn push4(&mut self, v: u32) -> &mut Self {
        self.code.push(0x63);
        self.code.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn push20(&mut self, addr: Address) -> &mut Self {
        self.code.push(0x73);
        self.code.extend_from_slice(&addr.0);
        self
    }
    fn push32(&mut self, bytes: [u8; 32]) -> &mut Self {
        self.code.push(0x7f);
        self.code.extend_from_slice(&bytes);
        self
    }
    fn finish(self) -> Bytes {
        Bytes::from(self.code)
    }
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn next_usize(&mut self, bound: usize) -> usize {
        assert!(bound > 0, "SplitMix64 bound must be non-zero");
        let b_u64 = u64::try_from(bound).unwrap_or_else(|e| panic!("bound overflow: {e}"));
        usize::try_from(self.next_u64() % b_u64).unwrap_or_else(|e| panic!("usize overflow: {e}"))
    }
}

const MAX_MINE_ITERS: u64 = 4_000_000;

/// Single-pass coupon-collector mining: finds all 16 distinct addresses whose `keccak(addr)`
/// starts with the 3-nibble anchor `[n0, n1, n2]` followed by child nibble `0x0..=0xf`.
fn mine_16_addrs_under_d3(n0: u8, n1: u8, n2: u8) -> Vec<Address> {
    let target_b0 = (n0 << 4) | n1;
    let mut found: [Option<Address>; 16] = [None; 16];
    let mut remaining = 16usize;
    for n in 1u64..=MAX_MINE_ITERS {
        let mut raw = [0u8; 20];
        raw[0] = 0xa5;
        raw[12..20].copy_from_slice(&n.to_be_bytes());
        let addr = Address::from(raw);
        let h = keccak(addr.0).0;
        if h[0] == target_b0 && (h[1] >> 4) == n2 {
            let child = usize::from(h[1] & 0x0f);
            if found[child].is_none() {
                found[child] = Some(addr);
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
            }
        }
    }
    assert_eq!(
        remaining, 0,
        "mine_16_addrs_under_d3 exceeded iteration cap"
    );
    found
        .into_iter()
        .map(|a| a.unwrap_or_else(|| panic!("missing mined child addr")))
        .collect()
}

/// Birthday-paradox mining: finds `pairs` distinct pairs of addresses sharing >= 6 leading hex
/// nibbles (`24 bits`) in ~5,000 hashes.
fn mine_6_nibble_colliding_addrs(pairs: usize) -> Vec<Address> {
    let mut seen: BTreeMap<u32, Address> = BTreeMap::new();
    let mut out = Vec::with_capacity(pairs * 2);
    for n in 1u64..=MAX_MINE_ITERS {
        let mut raw = [0u8; 20];
        raw[0] = 0xa6;
        raw[12..20].copy_from_slice(&n.to_be_bytes());
        let addr = Address::from(raw);
        let h = keccak(addr.0).0;
        let prefix24 = (u32::from(h[0]) << 16) | (u32::from(h[1]) << 8) | u32::from(h[2]);
        if let Some(prev) = seen.remove(&prefix24) {
            out.push(prev);
            out.push(addr);
            if out.len() >= pairs * 2 {
                return out;
            }
        } else {
            seen.insert(prefix24, addr);
        }
    }
    panic!("mine_6_nibble_colliding_addrs exceeded iteration cap");
}

/// Mine a single deterministic `Address` whose `keccak(addr)` starts with a short prefix (`<= 3` nibbles).
fn mine_address_with_hash_prefix(prefix_nibbles: &[u8], start_nonce: u64) -> (Address, u64) {
    for step in 0u64..MAX_MINE_ITERS {
        let n = start_nonce.wrapping_add(step);
        let mut raw = [0u8; 20];
        raw[0] = 0xa7;
        raw[12..20].copy_from_slice(&n.to_be_bytes());
        let addr = Address::from(raw);
        let h = keccak(addr.0).0;
        if hash_matches_nibbles(&h, prefix_nibbles) {
            return (addr, n.wrapping_add(1));
        }
    }
    panic!("mine_address_with_hash_prefix exceeded iteration cap");
}

/// Single-pass coupon-collector mining: finds all 16 distinct storage slots whose `keccak(slot)`
/// starts with the 3-nibble anchor `[n0, n1, n2]` followed by child nibble `0x0..=0xf`.
fn mine_16_slots_under_d3(n0: u8, n1: u8, n2: u8) -> Vec<H256> {
    let target_b0 = (n0 << 4) | n1;
    let mut found: [Option<H256>; 16] = [None; 16];
    let mut remaining = 16usize;
    for n in 1u64..=MAX_MINE_ITERS {
        let mut raw = [0u8; 32];
        raw[0] = 0x5a;
        raw[24..32].copy_from_slice(&n.to_be_bytes());
        let slot = H256::from(raw);
        let h = keccak(slot.0).0;
        if h[0] == target_b0 && (h[1] >> 4) == n2 {
            let child = usize::from(h[1] & 0x0f);
            if found[child].is_none() {
                found[child] = Some(slot);
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
            }
        }
    }
    assert_eq!(
        remaining, 0,
        "mine_16_slots_under_d3 exceeded iteration cap"
    );
    found
        .into_iter()
        .map(|s| s.unwrap_or_else(|| panic!("missing mined child slot")))
        .collect()
}

/// Birthday-paradox mining: finds a pair of storage slots whose `keccak(slot)` shares **EXACTLY 6**
/// leading hex nibbles (`h1[..3] == h2[..3]` and `h1[3]>>4 != h2[3]>>4`), so each leaf has 57
/// remaining nibbles (29-byte HP -> exact **32-byte** leaf RLP for `val = 1`!).
fn mine_exact_6_nibble_slot_pair() -> (H256, H256) {
    let mut seen: BTreeMap<u32, (H256, u8)> = BTreeMap::new();
    for n in 1u64..=MAX_MINE_ITERS {
        let mut raw = [0u8; 32];
        raw[0] = 0x5b;
        raw[24..32].copy_from_slice(&n.to_be_bytes());
        let slot = H256::from(raw);
        let h = keccak(slot.0).0;
        let prefix24 = (u32::from(h[0]) << 16) | (u32::from(h[1]) << 8) | u32::from(h[2]);
        let nib6 = h[3] >> 4;
        if let Some(&(prev, prev_nib6)) = seen.get(&prefix24) {
            if prev_nib6 != nib6 {
                return (prev, slot);
            }
        } else {
            seen.insert(prefix24, (slot, nib6));
        }
    }
    panic!("mine_exact_6_nibble_slot_pair exceeded iteration cap");
}

/// Birthday-paradox mining: finds a pair of storage slots whose `keccak(slot)` shares **EXACTLY 8**
/// leading hex nibbles (`h1[..4] == h2[..4]` and `h1[4]>>4 != h2[4]>>4`, ~65K hashes = < 50 ms in
/// debug!), so each leaf has 55 remaining nibbles (28-byte HP -> exact **31-byte INLINED** leaf
/// RLP for `val = 1`, and exact **33-byte HASHED** leaf RLP for `val = 0x80`!).
fn mine_exact_8_nibble_slot_pair() -> (H256, H256) {
    let mut seen: BTreeMap<u32, (H256, u8)> = BTreeMap::new();
    for n in 1u64..=MAX_MINE_ITERS {
        let mut raw = [0u8; 32];
        raw[0] = 0x5c;
        raw[24..32].copy_from_slice(&n.to_be_bytes());
        let slot = H256::from(raw);
        let h = keccak(slot.0).0;
        let prefix32 = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
        let nib8 = h[4] >> 4;
        if let Some(&(prev, prev_nib8)) = seen.get(&prefix32) {
            if prev_nib8 != nib8 {
                return (prev, slot);
            }
        } else {
            seen.insert(prefix32, (slot, nib8));
        }
    }
    panic!("mine_exact_8_nibble_slot_pair exceeded iteration cap");
}

fn hash_matches_nibbles(hash: &[u8; 32], prefix_nibbles: &[u8]) -> bool {
    for (i, &nib) in prefix_nibbles.iter().enumerate() {
        let b = hash[i / 2];
        let actual = if i % 2 == 0 { b >> 4 } else { b & 0x0f };
        if actual != nib {
            return false;
        }
    }
    true
}

// ============================================================================
// TEST 1: Standalone Yellow Paper Reference MPT & Bloom Self-Test
// ============================================================================

#[test]
fn p0c5_yellow_paper_reference_mpt_self_test() {
    // 1. Empty trie == hardcoded Yellow Paper empty trie hash (non-tautological fixed digest!)
    let expected_empty = H256::from_slice(&[
        0x56, 0xe8, 0x1f, 0x17, 0x1b, 0xcc, 0x55, 0xa6, 0xff, 0x83, 0x45, 0xe6, 0x92, 0xc0, 0xf8,
        0x6e, 0x5b, 0x48, 0xe0, 0x1b, 0x99, 0x6c, 0xad, 0xc0, 0x01, 0x62, 0x2f, 0xb5, 0xe3, 0x63,
        0xb4, 0x21,
    ]);
    assert_eq!(yellow_paper_mpt_root(&BTreeMap::new()), expected_empty);
    assert_eq!(expected_empty, *EMPTY_TRIE_HASH);

    // 2. Canonical Ethereum / go-ethereum test vector:
    //    {"doe": "reindeer", "dog": "puppy", "dogglesworth": "cat"}
    //    => 0x8aad789dff2f538bca5d8ea56e8abe10f4c7ba3a5dea95fea4cd6e7c3a1168d3
    let mut classic = BTreeMap::new();
    classic.insert(b"doe".to_vec(), b"reindeer".to_vec());
    classic.insert(b"dog".to_vec(), b"puppy".to_vec());
    classic.insert(b"dogglesworth".to_vec(), b"cat".to_vec());
    let expected_classic = H256::from_slice(&[
        0x8a, 0xad, 0x78, 0x9d, 0xff, 0x2f, 0x53, 0x8b, 0xca, 0x5d, 0x8e, 0xa5, 0x6e, 0x8a, 0xbe,
        0x10, 0xf4, 0xc7, 0xba, 0x3a, 0x5d, 0xea, 0x95, 0xfe, 0xa4, 0xcd, 0x6e, 0x7c, 0x3a, 0x11,
        0x68, 0xd3,
    ]);
    let mut stats = MptBoundaryStats::default();
    assert_eq!(
        yellow_paper_mpt_root_with_stats(&classic, &mut stats),
        expected_classic,
        "Yellow Paper reference MPT diverged from canonical doe/dog/dogglesworth vector!"
    );
    assert!(stats.inline_child_lt32 > 0);
    // `"dog"` is a prefix of `"dogglesworth"`, so `"dog"` lives in the branch value slot (2 leaves + branch value!)
    assert!(stats.branch_nodes > 0 && stats.extension_nodes > 0 && stats.leaf_nodes == 2);

    // 3. Exact 31-byte vs 32-byte vs 33-byte child RLP boundary verification vs ethrex_trie::Trie
    for (val_len, exp_31, exp_32, exp_33) in [(28usize, 1, 0, 0), (29, 0, 1, 0), (30, 0, 0, 1)] {
        let mut m = BTreeMap::new();
        m.insert(vec![0x00, 0x00], vec![0xaa; val_len]);
        m.insert(vec![0x00, 0x10], vec![0xbb; 40]);
        let mut st = MptBoundaryStats::default();
        let yp_root = yellow_paper_mpt_root_with_stats(&m, &mut st);
        assert_eq!(
            (st.inline_31_hits, st.hash_32_hits, st.hash_33_hits),
            (exp_31, exp_32, exp_33),
            "expected exact child RLP boundary hit for val_len={val_len}"
        );
        let mut prod_trie = ethrex_trie::Trie::new_temp();
        for (k, v) in &m {
            prod_trie
                .insert(k.clone(), v.clone())
                .unwrap_or_else(|e| panic!("prod_trie insert: {e}"));
        }
        let prod_root = prod_trie.hash_no_commit(&NativeCrypto);
        assert_eq!(
            yp_root,
            prod_root,
            "Yellow Paper reference MPT != ethrex_trie at child RLP len={}",
            val_len + 3
        );
    }

    // 4. Independent Yellow Paper Logs Bloom self-test (independently precomputed 256-byte
    //    known-answer vector for addr=[0u8;20] + topic=H256(1), proving log.data is ignored!)
    //    Independently computed from FIPS-202 Keccak-256:
    //      keccak([0u8;20]) = 5380c7b7ae81... -> bits {896, 1975, 1665} -> bytes (143,0x01), (9,0x80), (47,0x02)
    //      keccak(H256(1))  = b10e2d527612... -> bits {270, 1362, 1554} -> bytes (222,0x40), (85,0x04), (61,0x04)
    let addr = Address::from_slice(&[0u8; 20]);
    let topic = H256::from_low_u64_be(1);
    let log = Log {
        address: addr,
        topics: vec![topic],
        data: Bytes::from_static(b"data must NOT affect bloom bits"),
    };
    let bloom = yellow_paper_bloom_from_logs(&[log]);
    let mut expected_bloom = [0u8; 256];
    for &(byte_pos, byte_val) in &[
        (9usize, 0x80u8),
        (47, 0x02),
        (61, 0x04),
        (85, 0x04),
        (143, 0x01),
        (222, 0x40),
    ] {
        expected_bloom[byte_pos] = byte_val;
    }
    assert_eq!(
        bloom.0, expected_bloom,
        "Yellow Paper bloom diverged from independently precomputed 256-byte known-answer vector!"
    );
    let total_popcount: u32 = bloom.0.iter().map(|b| b.count_ones()).sum();
    assert_eq!(
        total_popcount, 6,
        "bloom must contain ONLY the 6 exact address+topic bits (never log.data)"
    );

    // 5. Empty requests_hash == sha256("")
    let empty_req_hash = yellow_paper_requests_hash(&[]);
    assert_eq!(
        empty_req_hash,
        H256::from_slice(&[
            0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
            0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
            0x78, 0x52, 0xb8, 0x55,
        ])
    );
}

// ============================================================================
// TEST 2: Adversarial MPT 31B/32B/33B Inline-RLP, Nibble Anchors (D=1..8),
//         SplitChildren16 Saturation & Collapse, and 1,200+ Seeded Multi-Block Ops
//         Across EthrexDB v6 (Live + Checkpoint + Cold Reopen) == in-memory MPT == Yellow Paper MPT
// ============================================================================

#[tokio::test]
async fn p0c5_adversarial_mpt_31b_32b_inline_rlp_and_nibble_anchor_transitions() {
    // 1. Mine deterministic colliding addresses & storage slots (< 0.5s in debug!):
    //    - ALL 16 nibble children [0x0..=0xf] under shared D=3 prefix `[0xa, 0xb, 0xc]`
    //    - Birthday-mined address pairs sharing >= 6 leading hex nibbles
    //    - Additional D=1 (`[0x0a]`) and D=2 (`[0x0a, 0x0b]`) boundary siblings
    let d3_full16_addrs = mine_16_addrs_under_d3(0x0a, 0x0b, 0x0c);
    let mut deep_prefix_addrs = mine_6_nibble_colliding_addrs(2);
    let mut addr_nonce = 1u64;
    for prefix in [
        &[0x0a, 0x00][..],
        &[0x0a, 0x0b, 0x00][..],
        &[0x0a, 0x0b, 0x0d][..],
    ] {
        let (addr, next) = mine_address_with_hash_prefix(prefix, addr_nonce);
        addr_nonce = next;
        deep_prefix_addrs.push(addr);
    }

    // Mine storage slots for colliding storage tries:
    // - ALL 16 nibble children under D=3 prefix `[0x0d, 0x0e, 0x0f]`
    // - Exact 6-nibble colliding slot pair (57 remaining nibbles -> 29B HP -> exact 32B leaf for val=1!)
    // - Exact 8-nibble colliding slot pair (55 remaining nibbles -> 28B HP -> exact 31B INLINED leaf
    //   for val=1, and exact 33B HASHED leaf for val=0x80!)
    let d3_full16_slots = mine_16_slots_under_d3(0x0d, 0x0e, 0x0f);
    let (slot_k6_a, slot_k6_b) = mine_exact_6_nibble_slot_pair();
    let (slot_k8_a, slot_k8_b) = mine_exact_8_nibble_slot_pair();
    let deep_slots = vec![slot_k6_a, slot_k6_b, slot_k8_a, slot_k8_b];
    let bulk_slots: Vec<H256> = (0u64..64u64).map(H256::from_low_u64_be).collect();

    // Verify exact mined prefixes (sanity guards)
    for (c, addr) in d3_full16_addrs.iter().enumerate() {
        let c_u8 = u8::try_from(c).unwrap_or_else(|e| panic!("c overflow: {e}"));
        assert!(hash_matches_nibbles(
            &keccak(addr.0).0,
            &[0x0a, 0x0b, 0x0c, c_u8]
        ));
    }
    assert_eq!(
        keccak(slot_k6_a.0).0[..3],
        keccak(slot_k6_b.0).0[..3],
        "K=6 slot pair must share 6 leading nibbles"
    );
    assert_ne!(
        keccak(slot_k6_a.0).0[3] >> 4,
        keccak(slot_k6_b.0).0[3] >> 4,
        "K=6 slot pair must diverge at nibble 6"
    );
    assert_eq!(
        keccak(slot_k8_a.0).0[..4],
        keccak(slot_k8_b.0).0[..4],
        "K=8 slot pair must share 8 leading nibbles"
    );
    assert_ne!(
        keccak(slot_k8_a.0).0[4] >> 4,
        keccak(slot_k8_b.0).0[4] >> 4,
        "K=8 slot pair must diverge at nibble 8"
    );

    // Dedicated contract address exclusively holding the deterministic 31B/32B/33B boundary slots
    let boundary_addr = Address::repeat_byte(0xb3);

    // 2. Initialize minimal Osaka genesis on BOTH EthrexDB v6 and in-memory MPT
    let mut genesis = Genesis::default();
    genesis.config.chain_id = 9;
    genesis.config.homestead_block = Some(0);
    genesis.config.eip150_block = Some(0);
    genesis.config.eip155_block = Some(0);
    genesis.config.eip158_block = Some(0);
    genesis.config.byzantium_block = Some(0);
    genesis.config.constantinople_block = Some(0);
    genesis.config.petersburg_block = Some(0);
    genesis.config.istanbul_block = Some(0);
    genesis.config.berlin_block = Some(0);
    genesis.config.london_block = Some(0);
    genesis.config.terminal_total_difficulty = Some(U256::zero());
    genesis.config.terminal_total_difficulty_passed = true;
    genesis.config.shanghai_time = Some(0);
    genesis.config.cancun_time = Some(0);
    genesis.config.prague_time = Some(0);
    genesis.config.osaka_time = Some(0);

    let seed_addr = Address::repeat_byte(0x11);
    genesis.alloc.insert(
        seed_addr,
        GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::from(1_000_000u64),
            nonce: 1,
        },
    );

    let mut ref_world: BTreeMap<Address, RefAccount> = BTreeMap::new();
    ref_world.insert(
        seed_addr,
        RefAccount {
            nonce: 1,
            balance: U256::from(1_000_000u64),
            code_hash: *EMPTY_KECCAK_HASH,
            storage: BTreeMap::new(),
        },
    );

    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("edb tempdir: {e}"));
    let (mut edb_store, _edb_backend) = open_ethrexdb_store(edb_dir.path());
    edb_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("edb genesis: {e}"));

    let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
    let mut serial_mpt_store = open_memory_cold_store(serial_mpt_dir.path());
    serial_mpt_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("serial_mpt genesis: {e}"));

    let genesis_hdr = serial_mpt_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("serial_mpt genesis hdr: {e}"))
        .unwrap_or_else(|| panic!("missing genesis hdr"));
    let mut init_stats = MptBoundaryStats::default();
    assert_eq!(
        genesis_hdr.state_root,
        yellow_paper_state_root(&ref_world, &mut init_stats),
        "genesis state_root != Yellow Paper reference!"
    );

    let mut parent_num = 0u64;
    let mut parent_hash = genesis_hdr.hash();
    let mut parent_root = genesis_hdr.state_root;
    let mut total_ops = 0usize;

    let commit_and_assert_block = |label: &str,
                                   updates: Vec<AccountUpdate>,
                                   edb_store: &Store,
                                   serial_mpt_store: &Store,
                                   ref_world: &mut BTreeMap<Address, RefAccount>,
                                   parent_num: u64,
                                   parent_hash: H256,
                                   parent_root: H256|
     -> (u64, H256, H256, MptBoundaryStats) {
        let block_num = parent_num + 1;
        apply_account_updates_to_ref(ref_world, &updates);
        let mut blk_stats = MptBoundaryStats::default();
        let yp_root = yellow_paper_state_root(ref_world, &mut blk_stats);

        let serial_mpt_applied = serial_mpt_store
            .apply_account_updates_batch(parent_hash, &updates)
            .unwrap_or_else(|e| panic!("{label}: serial_mpt apply_account_updates_batch: {e}"))
            .unwrap_or_else(|| panic!("{label}: serial_mpt apply returned None"));
        let serial_mpt_root = serial_mpt_applied.state_trie_hash;
        assert_eq!(
            serial_mpt_root, yp_root,
            "{label} (blk {block_num}): in-memory MPT state_root != Yellow Paper MPT!"
        );

        let mut hdr = BlockHeader {
            parent_hash,
            state_root: yp_root,
            number: block_num,
            timestamp: 1_790_000_000 + block_num * 12,
            gas_limit: 36_000_000,
            base_fee_per_gas: Some(1_000_000_000),
            ..Default::default()
        };
        hdr.transactions_root = *EMPTY_TRIE_HASH;
        hdr.receipts_root = *EMPTY_TRIE_HASH;
        hdr.withdrawals_root = Some(*EMPTY_TRIE_HASH);
        let blk = Block {
            header: hdr,
            body: BlockBody {
                transactions: vec![],
                ommers: vec![],
                withdrawals: Some(vec![]),
            },
        };
        let blk_hash = blk.hash();

        let (edb_root, _, _) = edb_store
            .commit_flat_v2_block(
                parent_num,
                parent_hash,
                parent_root,
                block_num,
                blk_hash,
                None,
                &updates,
            )
            .unwrap_or_else(|e| panic!("{label}: edb commit_flat_v2_block: {e}"));
        assert_eq!(
            edb_root, yp_root,
            "{label} (blk {block_num}): EthrexDB v6 inline-Merkle state_root != Yellow Paper MPT!"
        );

        let serial_mpt_batch = UpdateBatch {
            account_updates: serial_mpt_applied.state_updates,
            storage_updates: serial_mpt_applied.storage_updates,
            wiped_storages: serial_mpt_applied.wiped_storages,
            receipts: vec![(blk_hash, vec![])],
            blocks: vec![blk.clone()],
            code_updates: serial_mpt_applied.code_updates,
            commit_depth: Some(0),
            wait_for_flush: true,
        };
        serial_mpt_store
            .store_block_updates(serial_mpt_batch)
            .unwrap_or_else(|e| panic!("{label}: serial_mpt store_block_updates: {e}"));
        let mut edb_code_updates = Vec::new();
        for u in &updates {
            if let (Some(info), Some(code)) = (&u.info, &u.code) {
                edb_code_updates.push((info.code_hash, code.clone()));
            }
        }
        let edb_batch = UpdateBatch {
            account_updates: Vec::new(),
            storage_updates: Vec::new(),
            wiped_storages: Vec::new(),
            receipts: vec![(blk_hash, vec![])],
            blocks: vec![blk],
            code_updates: edb_code_updates,
            commit_depth: Some(0),
            wait_for_flush: true,
        };
        edb_store
            .store_block_updates(edb_batch)
            .unwrap_or_else(|e| panic!("{label}: edb store_block_updates: {e}"));

        (block_num, blk_hash, yp_root, blk_stats)
    };

    macro_rules! run_block {
        ($label:expr, $updates:expr, $ckpt:expr) => {{
            let __updates: Vec<AccountUpdate> = $updates;
            let ops_in_blk: usize = __updates.iter().map(|u| 1 + u.added_storage.len()).sum();
            total_ops += ops_in_blk;
            let (bnum, bhash, broot, blk_stats) = commit_and_assert_block(
                $label,
                __updates,
                &edb_store,
                &serial_mpt_store,
                &mut ref_world,
                parent_num,
                parent_hash,
                parent_root,
            );
            serial_mpt_store
                .forkchoice_update(vec![(bnum, bhash)], bnum, bhash, None, None)
                .await
                .unwrap_or_else(|e| panic!("{}: serial_mpt FCU: {e}", $label));
            edb_store
                .forkchoice_update(vec![(bnum, bhash)], bnum, bhash, None, None)
                .await
                .unwrap_or_else(|e| panic!("{}: edb FCU: {e}", $label));
            if $ckpt {
                edb_store
                    .checkpoint_inline_merkle_v2_through(bhash)
                    .unwrap_or_else(|e| panic!("{}: edb checkpoint: {e}", $label));
                assert_eq!(
                    edb_store
                        .verify_inline_merkle_v2()
                        .unwrap_or_else(|e| panic!("{}: verify_inline_merkle_v2: {e}", $label)),
                    Some(broot),
                    "{}: EthrexDB v6 verify_inline_merkle_v2 != Yellow Paper root!",
                    $label
                );
            }
            parent_num = bnum;
            parent_hash = bhash;
            parent_root = broot;
            blk_stats
        }};
    }

    // --- Phase A: Deterministic Structural & 31B/32B/33B Inline-RLP Transitions (Blocks 1..=8) ---

    // Block 1: Saturate 16-of-16 branch under D=3 `[0xa, 0xb, 0xc]` (state trie) and `[0xd, 0xe, 0xf]`
    //          (storage trie)!
    let b1_stats = {
        let mut upds = Vec::new();
        for (i, &addr) in d3_full16_addrs.iter().enumerate() {
            let i_u64 = u64::try_from(i).unwrap_or_else(|e| panic!("i overflow: {e}"));
            let mut u = AccountUpdate::new(addr);
            u.info = Some(AccountInfo {
                nonce: i_u64 + 1,
                balance: U256::from(1000u64 + i_u64),
                code_hash: *EMPTY_KECCAK_HASH,
            });
            if i == 0 {
                for (j, &s) in d3_full16_slots.iter().enumerate() {
                    let j_u64 = u64::try_from(j).unwrap_or_else(|e| panic!("j overflow: {e}"));
                    u.added_storage.insert(s, U256::from(j_u64 + 1));
                }
            }
            upds.push(u);
        }
        for (i, &addr) in deep_prefix_addrs.iter().enumerate() {
            let i_u64 = u64::try_from(i).unwrap_or_else(|e| panic!("i overflow: {e}"));
            let mut u = AccountUpdate::new(addr);
            u.info = Some(AccountInfo {
                nonce: i_u64 + 1,
                balance: U256::from(500u64),
                code_hash: *EMPTY_KECCAK_HASH,
            });
            upds.push(u);
        }
        run_block!("B1_full16_saturation", upds, false)
    };
    assert_eq!(
        b1_stats.branch_full_16_hits, 2,
        "B1 must hit 16-of-16 full branch on BOTH state trie and storage trie"
    );

    // Block 2: Delete 15 of 16 accounts under D=3 `[0xa, 0xb, 0xc]` & 15 of 16 slots under `[0xd, 0xe, 0xf]`
    //          -> forces 16 -> 1 singleton-child collapse back to Extension/Leaf!
    {
        let mut upds = Vec::new();
        for &addr in &d3_full16_addrs[1..] {
            let mut u = AccountUpdate::new(addr);
            u.removed = true;
            upds.push(u);
        }
        let mut u0 = AccountUpdate::new(d3_full16_addrs[0]);
        for &s in &d3_full16_slots[1..] {
            u0.added_storage.insert(s, U256::zero());
        }
        upds.push(u0);
        let b2_stats = run_block!("B2_singleton_collapse", upds, false);
        assert_eq!(
            b2_stats.branch_full_16_hits, 0,
            "B2 must collapse both 16-way branches"
        );
    }

    // Block 3: Re-promote collapsed D=3 branch back to 16-of-16 + deploy real bytecode into CodeSlab
    //          + seed 1-slot, 2-slot, 16-slot, and 64-slot accounts for Block 4 full storage wipes!
    {
        let mut upds = Vec::new();
        let sample_code = Code::from_bytecode(
            Bytes::from_static(&[0x60, 0x01, 0x60, 0x00, 0x55, 0x00]),
            &NativeCrypto,
        );
        for (i, &addr) in d3_full16_addrs[1..].iter().enumerate() {
            let i_u64 = u64::try_from(i).unwrap_or_else(|e| panic!("i overflow: {e}"));
            let mut u = AccountUpdate::new(addr);
            u.info = Some(AccountInfo {
                nonce: 2,
                balance: U256::from(2000u64 + i_u64),
                code_hash: sample_code.hash,
            });
            u.code = Some(sample_code.clone());
            if i == 0 {
                u.added_storage.insert(bulk_slots[0], U256::from(111u64));
            } else if i == 1 {
                u.added_storage.insert(bulk_slots[0], U256::from(221u64));
                u.added_storage.insert(bulk_slots[1], U256::from(222u64));
            } else if i == 2 {
                for &s in &bulk_slots[..16] {
                    u.added_storage.insert(s, U256::from(333u64));
                }
            }
            upds.push(u);
        }
        let mut u0 = AccountUpdate::new(d3_full16_addrs[0]);
        for (j, &s) in d3_full16_slots[1..].iter().enumerate() {
            let j_u64 = u64::try_from(j).unwrap_or_else(|e| panic!("j overflow: {e}"));
            u0.added_storage.insert(s, U256::from(900u64 + j_u64));
        }
        for (j, &s) in bulk_slots.iter().enumerate() {
            let j_u64 = u64::try_from(j).unwrap_or_else(|e| panic!("j overflow: {e}"));
            u0.added_storage.insert(s, U256::from(10_000u64 + j_u64));
        }
        upds.push(u0);
        let b3_stats = run_block!("B3_repromote_and_seed_wipes", upds, false);
        assert!(b3_stats.branch_full_16_hits >= 2);
    }

    // Block 4: Full storage-trie wipe (`removed_storage = true`) on 1-slot, 2-slot, 16-slot, and 64-slot
    //          accounts! Resurrect the 2-slot account in the SAME block (on NEW slots 5,6,7 leaving 0,1 wiped!).
    {
        let mut upds = Vec::new();
        let mut u0 = AccountUpdate::new(d3_full16_addrs[0]);
        u0.removed_storage = true;
        upds.push(u0);
        let mut u1 = AccountUpdate::new(d3_full16_addrs[1]);
        u1.removed_storage = true;
        upds.push(u1);
        let mut u2 = AccountUpdate::new(d3_full16_addrs[2]);
        u2.removed_storage = true;
        u2.added_storage.insert(bulk_slots[5], U256::from(555u64));
        u2.added_storage.insert(bulk_slots[6], U256::from(666u64));
        u2.added_storage.insert(bulk_slots[7], U256::from(777u64));
        upds.push(u2);
        let mut u3 = AccountUpdate::new(d3_full16_addrs[3]);
        u3.removed_storage = true;
        upds.push(u3);
        run_block!("B4_full_wipes_and_same_blk_resurrect", upds, false);
    }

    // Block 5: Later-block resurrection of the wiped 1-slot, 16-slot, and 64-slot accounts!
    {
        let mut upds = Vec::new();
        for &idx in &[0usize, 1, 3] {
            let idx_u64 = u64::try_from(idx).unwrap_or_else(|e| panic!("idx overflow: {e}"));
            let mut u = AccountUpdate::new(d3_full16_addrs[idx]);
            for &s in &bulk_slots[10..14] {
                u.added_storage.insert(s, U256::from(7777u64 + idx_u64));
            }
            upds.push(u);
        }
        run_block!("B5_next_blk_resurrect", upds, false);
    }

    // Block 6 (EXACT 31-byte INLINED & 32-byte HASHED storage leaves on EthrexDB v6 == in-memory MPT!):
    // - `(slot_k8_a, slot_k8_b)` share exactly 8 nibbles -> each leaf has 55 nibbles (28B HP) +
    //   `val = 1` (1B RLP) => exact **31-byte INLINED** child leaves (`inline_31_hits >= 2`)!
    // - `(slot_k6_a, slot_k6_b)` share exactly 6 nibbles -> each leaf has 57 nibbles (29B HP) +
    //   `val = 1` (1B RLP) => exact **32-byte HASHED** child leaves (`hash_32_hits >= 2`)!
    {
        let mut ub = AccountUpdate::new(boundary_addr);
        ub.info = Some(AccountInfo {
            nonce: 1,
            balance: U256::from(100u64),
            code_hash: *EMPTY_KECCAK_HASH,
        });
        ub.added_storage.insert(slot_k8_a, U256::one());
        ub.added_storage.insert(slot_k8_b, U256::one());
        ub.added_storage.insert(slot_k6_a, U256::one());
        ub.added_storage.insert(slot_k6_b, U256::one());
        let b6_stats = run_block!("B6_exact_31b_inline_and_32b_hashed", vec![ub], false);
        assert!(
            b6_stats.inline_31_hits >= 2,
            "B6 must produce >= 2 exact 31-byte INLINED storage leaves on EthrexDB v6 & in-memory MPT, got {}",
            b6_stats.inline_31_hits
        );
        assert!(
            b6_stats.hash_32_hits >= 2,
            "B6 must produce >= 2 exact 32-byte HASHED storage leaves on EthrexDB v6 & in-memory MPT, got {}",
            b6_stats.hash_32_hits
        );
    }

    // Block 7 (31B INLINED -> 33B HASHED transition on the EXACT same `slot_k8_a`/`slot_k8_b`!):
    // Mutating `val` from `1` (1B RLP) to `0x80` (`[0x82, 0x81, 0x80]` = 3B RLP) promotes BOTH
    // 31-byte inlined leaves to exact **33-byte HASHED** leaves (`inline_31_hits == 0, hash_33_hits >= 2`)!
    // Advance `seed_addr.nonce` (as a real tx sender does) so world state roots stay acyclic while
    // `boundary_addr`'s storage trie performs the exact `31B -> 33B -> 31B` round-trip.
    {
        let mut ub = AccountUpdate::new(boundary_addr);
        ub.added_storage.insert(slot_k8_a, U256::from(0x80u64));
        ub.added_storage.insert(slot_k8_b, U256::from(0x80u64));
        let mut us = AccountUpdate::new(seed_addr);
        us.info = Some(AccountInfo {
            nonce: 2,
            balance: U256::from(1_000_000u64),
            code_hash: *EMPTY_KECCAK_HASH,
        });
        let b7_stats = run_block!("B7_31b_to_33b_hashed_promotion_ckpt", vec![ub, us], true);
        assert_eq!(
            b7_stats.inline_31_hits, 0,
            "B7 must promote both 31B inline leaves out of inline range"
        );
        assert!(
            b7_stats.hash_33_hits >= 2,
            "B7 must produce >= 2 exact 33-byte HASHED storage leaves on EthrexDB v6 & in-memory MPT, got {}",
            b7_stats.hash_33_hits
        );
        // Verify all 4 boundary slots durably at B7 before B8 demotes from durable 33B -> 31B!
        for &(slot, exp) in &[
            (slot_k8_a, U256::from(0x80u64)),
            (slot_k8_b, U256::from(0x80u64)),
            (slot_k6_a, U256::one()),
            (slot_k6_b, U256::one()),
        ] {
            let edb_v = edb_store
                .get_storage_at(7, boundary_addr, slot)
                .unwrap_or_else(|e| panic!("B7 edb boundary slot: {e}"))
                .unwrap_or_default();
            let serial_mpt_v = serial_mpt_store
                .get_storage_at(7, boundary_addr, slot)
                .unwrap_or_else(|e| panic!("B7 serial_mpt boundary slot: {e}"))
                .unwrap_or_default();
            assert_eq!(
                (edb_v, serial_mpt_v),
                (exp, exp),
                "B7 boundary slot {slot:#x} mismatch before demotion"
            );
        }
    }

    // Block 8 (33B HASHED -> 31B INLINED demotion, then checkpoint & verify durable root!):
    // Demote `slot_k8_a`/`slot_k8_b` BACK to `val = 1` (31B inline!), while keeping `slot_k6_a`/`slot_k6_b`
    // at 32B hashed -> exercises both directions of the 31B <-> 33B inline-RLP boundary!
    {
        let mut ub = AccountUpdate::new(boundary_addr);
        ub.added_storage.insert(slot_k8_a, U256::one());
        ub.added_storage.insert(slot_k8_b, U256::one());
        let mut us = AccountUpdate::new(seed_addr);
        us.info = Some(AccountInfo {
            nonce: 3,
            balance: U256::from(1_000_000u64),
            code_hash: *EMPTY_KECCAK_HASH,
        });
        let b8_stats = run_block!("B8_33b_back_to_31b_inline_ckpt", vec![ub, us], true);
        assert!(
            b8_stats.inline_31_hits >= 2 && b8_stats.hash_32_hits >= 2,
            "B8 must observe both 31B inline ({}) and 32B hashed ({}) leaves across checkpoint",
            b8_stats.inline_31_hits,
            b8_stats.hash_32_hits
        );
    }

    // --- Phase B: 16 Seeded Adversarial Blocks (Blocks 9..=24, > 1,200 total ops!) ---
    let mut rng = SplitMix64::new(0x00c5_2026_beef_cafe);
    let mut addr_pool: Vec<Address> = Vec::new();
    addr_pool.push(boundary_addr);
    addr_pool.extend_from_slice(&d3_full16_addrs);
    addr_pool.extend_from_slice(&deep_prefix_addrs);
    for i in 0u64..48u64 {
        let mut raw = [0u8; 20];
        raw[0] = 0xc5;
        raw[12..20].copy_from_slice(&i.to_be_bytes());
        addr_pool.push(Address::from(raw));
    }
    let mut slot_pool: Vec<H256> = Vec::new();
    slot_pool.extend_from_slice(&d3_full16_slots);
    slot_pool.extend_from_slice(&deep_slots);
    slot_pool.extend_from_slice(&bulk_slots);

    for blk_idx in 9u64..=24u64 {
        let mut per_addr: BTreeMap<Address, AccountUpdate> = BTreeMap::new();
        for _ in 0..72 {
            let addr = addr_pool[rng.next_usize(addr_pool.len())];
            let action = rng.next_u64() % 10;
            let upd = per_addr
                .entry(addr)
                .or_insert_with(|| AccountUpdate::new(addr));
            match action {
                0 => {
                    // Delete account cleanly
                    upd.removed = true;
                    upd.removed_storage = false;
                    upd.info = None;
                    upd.code = None;
                    upd.added_storage.clear();
                }
                1 => {
                    // Full storage wipe (and recreate fresh account if deleted earlier in same block)
                    let was_removed = upd.removed;
                    upd.removed = false;
                    upd.removed_storage = true;
                    upd.added_storage.clear();
                    if was_removed || (upd.info.is_none() && !ref_world.contains_key(&addr)) {
                        upd.info = Some(AccountInfo {
                            nonce: 1,
                            balance: U256::from(rng.next_u64() % 100_000 + 1),
                            code_hash: *EMPTY_KECCAK_HASH,
                        });
                    }
                }
                2..=4 => {
                    // Insert/update account info + 1 storage slot (preserving delete+recreate wipe
                    // and preferring pending `upd.info` over pre-block `ref_world`!)
                    let was_removed = upd.removed;
                    if was_removed {
                        upd.removed = false;
                        upd.removed_storage = true;
                    }
                    let (base_nonce, base_code_hash) = if was_removed {
                        (0, *EMPTY_KECCAK_HASH)
                    } else if let Some(pending) = &upd.info {
                        (pending.nonce, pending.code_hash)
                    } else {
                        ref_world
                            .get(&addr)
                            .map_or((0, *EMPTY_KECCAK_HASH), |a| (a.nonce, a.code_hash))
                    };
                    upd.info = Some(AccountInfo {
                        nonce: base_nonce.saturating_add(1),
                        balance: U256::from(rng.next_u64()),
                        code_hash: base_code_hash,
                    });
                    let slot = slot_pool[rng.next_usize(slot_pool.len())];
                    let val = match rng.next_u64() % 5 {
                        0 => U256::one(),
                        1 => U256::from(0x7fu64),
                        2 => U256::from(0x80u64),
                        3 => U256::from(rng.next_u64() | 1),
                        _ => U256::from_big_endian(&keccak(rng.next_u64().to_be_bytes()).0),
                    };
                    upd.added_storage.insert(slot, val);
                }
                5..=7 => {
                    // Mutate existing or new storage slot (zero <-> nonzero!)
                    if !upd.removed {
                        if upd.info.is_none() && !ref_world.contains_key(&addr) {
                            upd.info = Some(AccountInfo {
                                nonce: 1,
                                balance: U256::from(1u64),
                                code_hash: *EMPTY_KECCAK_HASH,
                            });
                        }
                        let slot = slot_pool[rng.next_usize(slot_pool.len())];
                        let val = if rng.next_u64().is_multiple_of(3) {
                            U256::zero()
                        } else {
                            U256::from((rng.next_u64() % 1_000_000) + 1)
                        };
                        upd.added_storage.insert(slot, val);
                    }
                }
                _ => {
                    // Wipe storage AND resurrect 2 slots in the SAME block!
                    let was_removed = upd.removed;
                    upd.removed = false;
                    upd.removed_storage = true;
                    upd.added_storage.clear();
                    if was_removed || (upd.info.is_none() && !ref_world.contains_key(&addr)) {
                        upd.info = Some(AccountInfo {
                            nonce: 1,
                            balance: U256::from(42u64),
                            code_hash: *EMPTY_KECCAK_HASH,
                        });
                    }
                    let s1 = slot_pool[rng.next_usize(slot_pool.len())];
                    let s2 = slot_pool[rng.next_usize(slot_pool.len())];
                    upd.added_storage.insert(s1, U256::from(0xdead_beefu64));
                    upd.added_storage.insert(s2, U256::from(0xcafe_babeu64));
                }
            }
        }
        // Deterministic delete -> recreate -> modify sequence on an existing bytecode account
        // in B9 so fresh metadata (nonce=2, EMPTY_KECCAK_HASH, removed_storage=true) is always exercised!
        if blk_idx == 9 {
            let target = d3_full16_addrs[4];
            let mut u = AccountUpdate::new(target);
            u.removed = false;
            u.removed_storage = true;
            u.info = Some(AccountInfo {
                nonce: 2,
                balance: U256::from(777u64),
                code_hash: *EMPTY_KECCAK_HASH,
            });
            u.added_storage.insert(bulk_slots[20], U256::from(888u64));
            per_addr.insert(target, u);
        }
        let upds: Vec<AccountUpdate> = per_addr.into_values().collect();
        let do_ckpt = blk_idx == 16 || blk_idx == 24;
        run_block!(&format!("B{blk_idx}_seeded_fuzz"), upds, do_ckpt);
    }

    assert!(
        total_ops >= 1_200,
        "must execute >= 1,200 adversarial MPT operations, executed {total_ops}"
    );
    assert_ethrexdb_code_slab_attached("p0c5_mpt_B24", edb_dir.path(), &edb_store);

    // 3. Cold drop-and-reopen EthrexDB from disk and exhaustively verify durable root + ALL
    //    accounts in `addr_pool` and ALL 84 slots in `slot_pool` (both live AND deleted accounts)!
    let final_root = parent_root;
    let final_block = parent_num;
    drop(_edb_backend);
    drop(edb_store);

    let (reopened_edb, _reopened_backend) = open_ethrexdb_store(edb_dir.path());
    assert_eq!(
        reopened_edb
            .verify_inline_merkle_v2()
            .unwrap_or_else(|e| panic!("reopened verify_inline_merkle_v2: {e}")),
        Some(final_root),
        "cold-reopened EthrexDB v6 durable root != Yellow Paper MPT root!"
    );
    for &addr in &addr_pool {
        let edb_acct = reopened_edb
            .get_account_info(final_block, addr)
            .await
            .unwrap_or_else(|e| panic!("reopened get_account_info {addr:#x}: {e}"));
        let serial_mpt_acct = serial_mpt_store
            .get_account_info(final_block, addr)
            .await
            .unwrap_or_else(|e| panic!("serial_mpt get_account_info {addr:#x}: {e}"));
        assert_eq!(
            edb_acct, serial_mpt_acct,
            "cold-reopened EthrexDB != in-memory MPT for account {addr:#x}"
        );
        match ref_world.get(&addr) {
            Some(ref_a) => {
                let got = edb_acct.unwrap_or_else(|| {
                    panic!("live account {addr:#x} missing after EthrexDB cold reopen!")
                });
                assert_eq!(
                    (got.nonce, got.balance, got.code_hash),
                    (ref_a.nonce, ref_a.balance, ref_a.code_hash)
                );
                for &slot in &slot_pool {
                    let edb_v = reopened_edb
                        .get_storage_at(final_block, addr, slot)
                        .unwrap_or_else(|e| panic!("reopened slot: {e}"))
                        .unwrap_or_default();
                    let exp_v = ref_a.storage.get(&slot).copied().unwrap_or_default();
                    assert_eq!(
                        edb_v, exp_v,
                        "reopened storage mismatch for ({addr:#x}, {slot:#x})"
                    );
                }
            }
            None => {
                assert!(
                    edb_acct.is_none(),
                    "deleted account {addr:#x} resurrected after EthrexDB cold reopen!"
                );
                for &slot in &slot_pool {
                    let edb_v = reopened_edb
                        .get_storage_at(final_block, addr, slot)
                        .unwrap_or_else(|e| panic!("reopened deleted slot: {e}"))
                        .unwrap_or_default();
                    assert_eq!(
                        edb_v,
                        U256::zero(),
                        "deleted account {addr:#x} retained ghost slot {slot:#x} after cold reopen!"
                    );
                }
            }
        }
    }

    // 4. Independent in-memory MPT naive MPT reconstruction agrees with final_root too!
    let (reconstructed, _, _) = independently_reconstruct_state_root(&serial_mpt_store, final_root);
    assert_eq!(reconstructed, final_root);
}

// ============================================================================
// TEST 3: Storage Wipe <-> Resurrection (1/2/16/64 Slots), EIP-6780 Same-Tx
//         vs Pre-Existing SELFDESTRUCT, & EIP-161 Empty-Account Pruning End-to-End
// ============================================================================

const WIPE_CONTRACT_1: Address = Address::repeat_byte(0x21);
const WIPE_CONTRACT_2: Address = Address::repeat_byte(0x22);
const WIPE_CONTRACT_16: Address = Address::repeat_byte(0x23);
const WIPE_CONTRACT_64: Address = Address::repeat_byte(0x24);
const EIP6780_FACTORY_ADDR: Address = Address::repeat_byte(0x25);
const EIP6780_PREEXIST_OTHER_ADDR: Address = Address::repeat_byte(0x26);
const EIP6780_PREEXIST_SELF_ADDR: Address = Address::repeat_byte(0x27);
const EIP161_HARNESS_ADDR: Address = Address::repeat_byte(0x28);
const EIP6780_FACTORY_SELF_ADDR: Address = Address::repeat_byte(0x29);
const EIP6780_FACTORY_REVERT_ADDR: Address = Address::repeat_byte(0x2a);

const EMPTY_TARGET_CALL0: Address = Address::repeat_byte(0x91);
const EMPTY_TARGET_TX0: Address = Address::repeat_byte(0x92);
const EMPTY_TARGET_WD0: Address = Address::repeat_byte(0x93);
const NONZERO_TARGET_WD: Address = Address::repeat_byte(0x94);
const EMPTY_TARGET_SD0: Address = Address::repeat_byte(0x95);
const EMPTY_TARGET_REVERT: Address = Address::repeat_byte(0x96);
const PREEXIST_SD_BENEFICIARY: Address = Address::repeat_byte(0x97);
const REVERT_MARKER: u32 = 0xdead_c0de;

/// Generic slot-writer/wiper contract parameterized by 3 calldata words:
/// - `calldata[0..32]`  = `start` (first slot index)
/// - `calldata[32..64]` = `end` (inclusive last slot index, loop `i = start..=end`)
/// - `calldata[64..96]` = `val` (if 0 -> wipes slots `start..=end` to 0; else sets `slot i = val + i`)
fn slot_churner_code() -> Bytes {
    let mut a = Asm::new();
    // stack: [i = CALLDATALOAD(0)]
    a.push1(0).op(0x35);
    let loop_pc = a.pc();
    a.op(0x5b); // JUMPDEST
    // if GT(i, CALLDATALOAD(32)) -> exit
    a.push1(32).op(0x35).op(0x81).op(0x11); // GT(i, end)
    let exit_pos = a.pc() + 1;
    a.push1(0).op(0x57); // JUMPI exit
    // val = CALLDATALOAD(64); if val == 0 -> store 0 else store val + i
    a.push1(64).op(0x35); // [i, val]
    a.op(0x80).op(0x15); // [i, val, val==0]
    let store_zero_pos = a.pc() + 1;
    a.push1(0).op(0x57); // JUMPI store_zero
    // nonzero branch: [i, val] -> SSTORE(i, val + i)
    a.op(0x81).op(0x01).op(0x81).op(0x55); // [i]
    let next_pos = a.pc() + 1;
    a.push1(0).op(0x56); // JUMP next
    let store_zero_pc = a.pc();
    a.op(0x5b); // [i, 0]
    a.op(0x81).op(0x55); // SSTORE(i, 0); [i]
    let next_pc = a.pc();
    a.op(0x5b);
    a.push1(1).op(0x01); // i += 1
    a.push1(u8::try_from(loop_pc).unwrap_or_else(|e| panic!("pc overflow: {e}")))
        .op(0x56);
    let exit_pc = a.pc();
    a.op(0x5b).op(0x00); // STOP

    a.code[exit_pos] = u8::try_from(exit_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[store_zero_pos] =
        u8::try_from(store_zero_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[next_pos] = u8::try_from(next_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.finish()
}

/// Same-tx EIP-6780 `CREATE` + write 8 slots + `SELFDESTRUCT(beneficiary)` factory:
/// - `beneficiary` is baked into the child initcode (`SSTORE(1..=8, 0x42); SELFDESTRUCT(beneficiary)`).
/// - `calldata[0..32]` specifies the wei `value` forwarded to `CREATE`.
/// - Stores the returned child address from `CREATE` in slot 0 (non-zero iff `CREATE` succeeded!).
fn eip6780_create_and_destroy_factory_code(beneficiary: Address) -> Bytes {
    let mut init = Asm::new();
    for s in 1u8..=8u8 {
        init.push1(0x42).push1(s).op(0x55);
    }
    init.push20(beneficiary).op(0xff); // SELFDESTRUCT(beneficiary)
    let init_bytes = init.finish();
    assert!(init_bytes.len() <= 96);

    let mut a = Asm::new();
    for (idx, chunk) in init_bytes.chunks(32).enumerate() {
        let mut word = [0u8; 32];
        word[..chunk.len()].copy_from_slice(chunk);
        let mem_off = u8::try_from(idx * 32).unwrap_or_else(|e| panic!("mem_off overflow: {e}"));
        a.push32(word).push1(mem_off).op(0x52);
    }
    let init_len =
        u8::try_from(init_bytes.len()).unwrap_or_else(|e| panic!("init_len overflow: {e}"));
    a.push1(init_len)
        .push1(0)
        .push1(0)
        .op(0x35) // value from calldata[0..32]
        .op(0xf0); // CREATE -> [child_addr]
    a.push1(0).op(0x55); // SSTORE(0, child_addr)
    a.op(0x00);
    a.finish()
}

/// Pre-existing contract that writes 8 storage slots (`1..=8`) if `CALLDATALOAD(0) == 0`,
/// or executes `SELFDESTRUCT(beneficiary)` if `CALLDATALOAD(0) == 1`.
fn preexist_selfdestruct_code(beneficiary: Address) -> Bytes {
    let mut a = Asm::new();
    a.push1(0).op(0x35).op(0x15); // ISZERO(CALLDATALOAD(0))
    let write_pos = a.pc() + 1;
    a.push1(0).op(0x57); // JUMPI write
    a.push20(beneficiary).op(0xff); // SELFDESTRUCT(beneficiary)
    let write_pc = a.pc();
    a.op(0x5b);
    for s in 1u8..=8u8 {
        a.push1(0x77 + s).push1(s).op(0x55);
    }
    a.op(0x00);
    a.code[write_pos] = u8::try_from(write_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.finish()
}

/// Same-tx EIP-6780 `CREATE` + write 8 slots + `SELFDESTRUCT(ADDRESS)` factory:
/// deploys a pre-funded (`balance = 500, nonce = 0`) existing trie account and destroys it to self
/// so its balance burns to 0 and EIP-161/EIP-6780 ACTIVELY PRUNES the existing account (`removed = true`).
/// - If `revert_inner == false`: stores created child address in slot 0 and stops.
/// - If `revert_inner == true`:
///   - `calldata[0..32] == 0`: calls self with `1`, checks `call_ok == 0 && RETURNDATASIZE == 4 && marker == REVERT_MARKER`,
///     and stores `verified == 1` in slot 0 (proving inner `CREATE + SELFDESTRUCT(self)` actually ran and rolled back!).
///   - `calldata[0..32] == 1`: executes `CREATE` (`SELFDESTRUCT(ADDRESS)`); ONLY if `child_addr != 0`, emits `REVERT(28, 4)`
///     with `REVERT_MARKER` (else `STOP`s so outer check fails!).
fn eip6780_self_destroy_factory_code(revert_inner: bool) -> Bytes {
    let mut init = Asm::new();
    for s in 1u8..=8u8 {
        init.push1(0x42).push1(s).op(0x55);
    }
    init.op(0x30).op(0xff); // ADDRESS; SELFDESTRUCT(self)
    let init_bytes = init.finish();
    assert!(init_bytes.len() <= 96);
    let init_len =
        u8::try_from(init_bytes.len()).unwrap_or_else(|e| panic!("init_len overflow: {e}"));

    let mut a = Asm::new();
    if !revert_inner {
        for (idx, chunk) in init_bytes.chunks(32).enumerate() {
            let mut word = [0u8; 32];
            word[..chunk.len()].copy_from_slice(chunk);
            let mem_off =
                u8::try_from(idx * 32).unwrap_or_else(|e| panic!("mem_off overflow: {e}"));
            a.push32(word).push1(mem_off).op(0x52);
        }
        a.push1(init_len).push1(0).push1(0).op(0xf0); // CREATE(val=0) -> [child_addr]
        a.push1(0).op(0x55).op(0x00); // SSTORE(0, child_addr); STOP
        return a.finish();
    }

    // revert_inner == true: dispatch on CALLDATALOAD(0)
    a.push1(0).op(0x35).op(0x15); // mode == 0?
    let outer_pos = a.pc() + 1;
    a.push2(0).op(0x57);

    // mode == 1 (inner): run CREATE + SELFDESTRUCT(self); if child_addr == 0 -> STOP else REVERT(28, 4) with REVERT_MARKER!
    for (idx, chunk) in init_bytes.chunks(32).enumerate() {
        let mut word = [0u8; 32];
        word[..chunk.len()].copy_from_slice(chunk);
        let mem_off = u8::try_from(idx * 32).unwrap_or_else(|e| panic!("mem_off overflow: {e}"));
        a.push32(word).push1(mem_off).op(0x52);
    }
    a.push1(init_len).push1(0).push1(0).op(0xf0); // [child_addr]
    a.op(0x15); // ISZERO(child_addr)
    let bad_pos = a.pc() + 1;
    a.push2(0).op(0x57);
    a.push4(REVERT_MARKER).push1(0).op(0x52);
    a.push1(4).push1(28).op(0xfd); // REVERT(28, 4)
    let bad_pc = a.pc();
    a.op(0x5b).op(0x00); // STOP

    // mode == 0 (outer): CALL self with calldata=1, verify call_ok==0 && RETURNDATASIZE==4 && marker==REVERT_MARKER!
    let outer_pc = a.pc();
    a.op(0x5b);
    a.push1(1).push1(0).op(0x52); // MSTORE(0, 1)
    a.push1(0)
        .push1(0)
        .push1(32)
        .push1(0)
        .push1(0)
        .op(0x30) // ADDRESS
        .push2(0xffff)
        .push1(4)
        .op(0x02) // 4 * 65535 = 262_140 gas for inner CREATE + 8 SSTOREs
        .op(0xf1); // [call_ok]
    a.op(0x15); // !call_ok
    a.op(0x3d).push1(4).op(0x14).op(0x16); // && RETURNDATASIZE == 4
    a.push1(4).push1(0).push1(0).op(0x3e); // RETURNDATACOPY(0, 0, 4)
    a.push1(0).op(0x51).push1(224).op(0x1c); // MLOAD(0) >> 224
    a.push4(REVERT_MARKER).op(0x14).op(0x16); // && marker == REVERT_MARKER
    a.push1(0).op(0x55).op(0x00); // SSTORE(0, verified); STOP

    let outer_u16 = u16::try_from(outer_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    let bad_u16 = u16::try_from(bad_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[outer_pos..outer_pos + 2].copy_from_slice(&outer_u16.to_be_bytes());
    a.code[bad_pos..bad_pos + 2].copy_from_slice(&bad_u16.to_be_bytes());
    a.finish()
}

/// EIP-161 pruning harness (post-Merge Ethereum invariant: see `gen_db.rs:2425` & `account.rs:495`):
/// - `mode == 0`: `CALL(val=0)` to nonexistent `EMPTY_TARGET_CALL0`, storing `call_ok` (1) into slot 0.
/// - `mode == 1`: calls self with `mode == 2`, verifies inner returned failure (`call_ok == 0`) AND
///   exact 4-byte `REVERT_MARKER` (`0xdeadc0de`) via `RETURNDATASIZE`/`RETURNDATACOPY` (eliminating
///   exceptional-halt false positives!), storing `call_ok` in slot 1 and `verified_marker` (1) in slot 2.
/// - `mode == 2`: sends 1000 wei to `EMPTY_TARGET_REVERT`; ONLY if the transfer succeeded, emits
///   `REVERT(28, 4)` with `REVERT_MARKER` (else `STOP`s!).
fn eip161_harness_code() -> Bytes {
    let mut a = Asm::new();
    a.push1(0).op(0x35); // [mode]
    a.op(0x80).op(0x15); // mode == 0?
    let mode0_pos = a.pc() + 1;
    a.push2(0).op(0x57);
    a.push1(1).op(0x14); // mode == 1?
    let mode1_pos = a.pc() + 1;
    a.push2(0).op(0x57);

    // mode == 2: transfer 1000 wei to EMPTY_TARGET_REVERT; ONLY if transfer succeeded, REVERT with REVERT_MARKER!
    a.push1(0)
        .push1(0)
        .push1(0)
        .push1(0)
        .push2(1000)
        .push20(EMPTY_TARGET_REVERT)
        .push2(50_000)
        .op(0xf1); // [call_ok]
    a.op(0x15); // ISZERO(call_ok)
    let bad_fail_pos = a.pc() + 1;
    a.push2(0).op(0x57); // JUMPI bad_fail (would STOP -> outer verification fails!)
    a.push4(REVERT_MARKER).push1(0).op(0x52); // MSTORE(0, REVERT_MARKER) -> bytes [28..32]
    a.push1(4).push1(28).op(0xfd); // REVERT(28, 4)
    let bad_fail_pc = a.pc();
    a.op(0x5b).op(0x00); // STOP

    // mode == 0: CALL(value=0) to EMPTY_TARGET_CALL0
    let mode0_pc = a.pc();
    a.op(0x5b).op(0x50); // POP mode
    a.push1(0)
        .push1(0)
        .push1(0)
        .push1(0)
        .push1(0)
        .push20(EMPTY_TARGET_CALL0)
        .push2(50_000)
        .op(0xf1);
    a.push1(0).op(0x55).op(0x00); // SSTORE(0, 1); STOP

    // mode == 1: CALL self with calldata = 2 -> verify call_ok==0 && RETURNDATASIZE==4 && marker==REVERT_MARKER!
    let mode1_pc = a.pc();
    a.op(0x5b);
    a.push1(2).push1(0).op(0x52); // MSTORE(0, 2)
    a.push1(0)
        .push1(0)
        .push1(32)
        .push1(0)
        .push1(0)
        .op(0x30) // ADDRESS
        .push2(65_000)
        .op(0xf1); // [call_ok]
    a.op(0x80).push1(1).op(0x55); // DUP1; SSTORE(1, call_ok)
    a.op(0x15); // [!call_ok]
    a.op(0x3d).push1(4).op(0x14).op(0x16); // [!call_ok && RETURNDATASIZE == 4]
    a.push1(4).push1(0).push1(0).op(0x3e); // RETURNDATACOPY(dest=0, src=0, len=4)
    a.push1(0).op(0x51).push1(224).op(0x1c); // MLOAD(0) >> 224
    a.push4(REVERT_MARKER).op(0x14).op(0x16); // && marker == REVERT_MARKER
    a.push1(2).op(0x55).op(0x00); // SSTORE(2, verified); STOP

    let bad_fail_u16 = u16::try_from(bad_fail_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    let mode0_u16 = u16::try_from(mode0_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    let mode1_u16 = u16::try_from(mode1_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[bad_fail_pos..bad_fail_pos + 2].copy_from_slice(&bad_fail_u16.to_be_bytes());
    a.code[mode0_pos..mode0_pos + 2].copy_from_slice(&mode0_u16.to_be_bytes());
    a.code[mode1_pos..mode1_pos + 2].copy_from_slice(&mode1_u16.to_be_bytes());
    a.finish()
}

fn encode_three_u256(a: u64, b: u64, c: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(96);
    out.extend_from_slice(&encode_u256(a));
    out.extend_from_slice(&encode_u256(b));
    out.extend_from_slice(&encode_u256(c));
    out
}

fn expected_range_storage(start: u64, end: u64, base_val: u64) -> BTreeMap<H256, U256> {
    let mut m = BTreeMap::new();
    for i in start..=end {
        m.insert(H256::from_low_u64_be(i), U256::from(base_val + i));
    }
    m
}

#[allow(clippy::too_many_arguments)]
fn assert_contract_storage_exact(
    label: &str,
    edb_store: &Store,
    serial_mpt_store: &Store,
    block_num: u64,
    state_root: H256,
    addr: Address,
    expected_map: &BTreeMap<H256, U256>,
    probe_slots_upto: u64,
) {
    let mut st = MptBoundaryStats::default();
    let exp_sr = yellow_paper_storage_root(expected_map, &mut st);
    let serial_mpt_acct_state = serial_mpt_store
        .get_account_state_by_root(state_root, addr)
        .unwrap_or_else(|e| panic!("{label}: serial_mpt get_account_state_by_root {addr:#x}: {e}"))
        .unwrap_or_else(|| panic!("{label}: missing account {addr:#x}"));
    assert_eq!(
        serial_mpt_acct_state.storage_root, exp_sr,
        "{label}: contract {addr:#x} storage_root != independent Yellow Paper storage_root!"
    );
    for s in 1u64..=probe_slots_upto {
        let key = H256::from_low_u64_be(s);
        let exp = expected_map.get(&key).copied().unwrap_or_default();
        let edb_v = edb_store
            .get_storage_at(block_num, addr, key)
            .unwrap_or_else(|e| panic!("{label}: edb slot {s}: {e}"))
            .unwrap_or_default();
        let serial_mpt_v = serial_mpt_store
            .get_storage_at(block_num, addr, key)
            .unwrap_or_else(|e| panic!("{label}: serial_mpt slot {s}: {e}"))
            .unwrap_or_default();
        assert_eq!(
            (edb_v, serial_mpt_v),
            (exp, exp),
            "{label}: contract {addr:#x} slot {s} mismatch (expected {exp})"
        );
    }
}

#[tokio::test]
async fn p0c5_storage_wipe_resurrection_eip6780_and_eip161_pruning_end_to_end() {
    let senders: Vec<TestAccount> = (10u8..=19u8).map(TestAccount::from_seed_byte).collect();
    let drained_eoa = TestAccount::from_seed_byte(20);

    let mut genesis = build_test_genesis("fixtures/genesis/l1.json", &senders);
    genesis.config.osaka_time = Some(0);
    genesis.config.amsterdam_time = None;
    let chain_id = genesis.config.chain_id;

    // Seed 2 pre-funded EXISTING non-empty trie accounts (`balance=500, nonce=0, empty code/storage`):
    // Ethrex is a post-Merge client (`gen_db.rs:2425` / `account.rs:495`: post-Spurious-Dragon Mainnet
    // has zero empty accounts in pre-state, so active EIP-161 deletion fires when an EXISTING non-empty
    // account becomes empty!).
    // - `prefunded_pruned_child` is deployed & self-destructed to self in B2 -> MUST BE ACTIVELY PRUNED (`None`)!
    // - `prefunded_revert_child` undergoes the same inside a reverting frame -> MUST SURVIVE (`balance=500`)!
    let prefunded_pruned_child = derive_create_address(EIP6780_FACTORY_SELF_ADDR, 1);
    let prefunded_revert_child = derive_create_address(EIP6780_FACTORY_REVERT_ADDR, 1);
    for &prefunded in &[prefunded_pruned_child, prefunded_revert_child] {
        genesis.alloc.insert(
            prefunded,
            GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: U256::from(500u64),
                nonce: 0,
            },
        );
    }

    let drain_gas_price: u64 = 100_000_000_000;
    let drain_tx_fee = U256::from(21_000u64) * U256::from(drain_gas_price);
    genesis.alloc.insert(
        drained_eoa.address,
        GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: drain_tx_fee,
            nonce: 0,
        },
    );

    let preexist_other_code = preexist_selfdestruct_code(PREEXIST_SD_BENEFICIARY);
    let preexist_self_code = preexist_selfdestruct_code(EIP6780_PREEXIST_SELF_ADDR);
    let preexist_other_code_hash = keccak(&preexist_other_code);
    let preexist_self_code_hash = keccak(&preexist_self_code);

    for (addr, code, bal) in [
        (WIPE_CONTRACT_1, slot_churner_code(), U256::zero()),
        (WIPE_CONTRACT_2, slot_churner_code(), U256::zero()),
        (WIPE_CONTRACT_16, slot_churner_code(), U256::zero()),
        (WIPE_CONTRACT_64, slot_churner_code(), U256::zero()),
        (
            EIP6780_FACTORY_ADDR,
            eip6780_create_and_destroy_factory_code(EMPTY_TARGET_SD0),
            U256::from(10_000u64),
        ),
        (
            EIP6780_PREEXIST_OTHER_ADDR,
            preexist_other_code,
            U256::from(5_000u64),
        ),
        (
            EIP6780_PREEXIST_SELF_ADDR,
            preexist_self_code,
            U256::from(7_000u64),
        ),
        (
            EIP161_HARNESS_ADDR,
            eip161_harness_code(),
            U256::from(10_000u64),
        ),
        (
            EIP6780_FACTORY_SELF_ADDR,
            eip6780_self_destroy_factory_code(false),
            U256::zero(),
        ),
        (
            EIP6780_FACTORY_REVERT_ADDR,
            eip6780_self_destroy_factory_code(true),
            U256::zero(),
        ),
    ] {
        genesis.alloc.insert(
            addr,
            GenesisAccount {
                code,
                storage: BTreeMap::new(),
                balance: bal,
                nonce: 1,
            },
        );
    }

    let builder_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("builder tempdir: {e}"));
    let mut builder_store = open_memory_cold_store(builder_dir.path());
    builder_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("builder genesis: {e}"));
    let builder_bc = build_cold_serial_blockchain(builder_store.clone());
    let genesis_hash = builder_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("genesis hdr: {e}"))
        .unwrap_or_else(|| panic!("missing genesis hdr"))
        .hash();

    // --- Block 1 (10 txs): Populate 1/2/16/64 slots + pre-existing SELFDESTRUCT storage + EIP-161 cases ---
    let drain_tx = sign_legacy_tx(
        &drained_eoa,
        chain_id,
        0,
        FEE_RECIPIENT,
        U256::zero(),
        vec![],
        21_000,
        drain_gas_price,
    );
    let b1_txs = vec![
        senders[0].sign_eip1559(
            chain_id,
            0,
            WIPE_CONTRACT_1,
            U256::zero(),
            encode_three_u256(1, 1, 100),
            200_000,
        ),
        senders[1].sign_eip1559(
            chain_id,
            0,
            WIPE_CONTRACT_2,
            U256::zero(),
            encode_three_u256(1, 2, 200),
            300_000,
        ),
        senders[2].sign_eip1559(
            chain_id,
            0,
            WIPE_CONTRACT_16,
            U256::zero(),
            encode_three_u256(1, 16, 300),
            800_000,
        ),
        senders[3].sign_eip1559(
            chain_id,
            0,
            WIPE_CONTRACT_64,
            U256::zero(),
            encode_three_u256(1, 64, 400),
            2_500_000,
        ),
        senders[4].sign_eip1559(
            chain_id,
            0,
            EIP6780_PREEXIST_OTHER_ADDR,
            U256::zero(),
            encode_u256(0).to_vec(),
            400_000,
        ),
        senders[5].sign_eip1559(
            chain_id,
            0,
            EIP6780_PREEXIST_SELF_ADDR,
            U256::zero(),
            encode_u256(0).to_vec(),
            400_000,
        ),
        senders[6].sign_eip1559(
            chain_id,
            0,
            EIP161_HARNESS_ADDR,
            U256::zero(),
            encode_u256(0).to_vec(),
            200_000,
        ),
        senders[7].sign_eip1559(chain_id, 0, EMPTY_TARGET_TX0, U256::zero(), vec![], 50_000),
        senders[8].sign_eip1559(
            chain_id,
            0,
            EIP161_HARNESS_ADDR,
            U256::zero(),
            encode_u256(1).to_vec(),
            250_000,
        ),
        drain_tx,
    ];
    let b1_withdrawals = vec![
        Withdrawal {
            index: 0,
            validator_index: 1,
            address: EMPTY_TARGET_WD0,
            amount: 0,
        },
        Withdrawal {
            index: 1,
            validator_index: 2,
            address: NONZERO_TARGET_WD,
            amount: 1,
        },
    ];
    let b1_tpl = create_payload(
        &make_payload_args(
            genesis_hash,
            1_790_000_012,
            FEE_RECIPIENT,
            H256::repeat_byte(0x71),
            Some(H256::repeat_byte(0x72)),
            b1_withdrawals,
        ),
        &builder_store,
        Bytes::new(),
    )
    .unwrap_or_else(|e| panic!("b1 create_payload: {e}"));
    let b1 = builder_bc
        .build_payload_with_transactions(b1_tpl, b1_txs)
        .unwrap_or_else(|e| panic!("b1 build: {e}"))
        .payload;
    builder_bc
        .add_block(b1.clone())
        .unwrap_or_else(|e| panic!("builder add b1: {e}"));
    apply_fork_choice_with_deep_reorg(&builder_bc, b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("builder FCU b1: {e}"));

    // --- Block 2 (8 txs): Full wipes (1/2/16/64 slots -> EMPTY_TRIE_HASH), same-block resurrection
    //              on WIPE_CONTRACT_2 writing DISJOINT slots 3..=5 (leaving original slots 1..=2 wiped!),
    //              EIP-6780 same-tx CREATE+SELFDESTRUCT, and pre-existing SELFDESTRUCT (other & self)! ---
    let b2_txs = vec![
        senders[0].sign_eip1559(
            chain_id,
            1,
            WIPE_CONTRACT_1,
            U256::zero(),
            encode_three_u256(1, 1, 0),
            200_000,
        ),
        senders[1].sign_eip1559(
            chain_id,
            1,
            WIPE_CONTRACT_2,
            U256::zero(),
            encode_three_u256(1, 2, 0),
            300_000,
        ),
        // Same-block resurrection on DISJOINT slots 3..=5 (slots 1 & 2 MUST remain 0!)
        senders[1].sign_eip1559(
            chain_id,
            2,
            WIPE_CONTRACT_2,
            U256::zero(),
            encode_three_u256(3, 5, 999),
            300_000,
        ),
        senders[2].sign_eip1559(
            chain_id,
            1,
            WIPE_CONTRACT_16,
            U256::zero(),
            encode_three_u256(1, 16, 0),
            800_000,
        ),
        senders[3].sign_eip1559(
            chain_id,
            1,
            WIPE_CONTRACT_64,
            U256::zero(),
            encode_three_u256(1, 64, 0),
            2_500_000,
        ),
        senders[4].sign_eip1559(
            chain_id,
            1,
            EIP6780_FACTORY_ADDR,
            U256::zero(),
            encode_u256(0).to_vec(),
            500_000,
        ),
        senders[5].sign_eip1559(
            chain_id,
            1,
            EIP6780_PREEXIST_OTHER_ADDR,
            U256::zero(),
            encode_u256(1).to_vec(),
            200_000,
        ),
        senders[6].sign_eip1559(
            chain_id,
            1,
            EIP6780_PREEXIST_SELF_ADDR,
            U256::zero(),
            encode_u256(1).to_vec(),
            200_000,
        ),
        // Actively prune pre-existing `prefunded_pruned_child` (balance=500 -> burned to 0 -> removed!)
        senders[7].sign_eip1559(
            chain_id,
            1,
            EIP6780_FACTORY_SELF_ADDR,
            U256::zero(),
            vec![],
            500_000,
        ),
        // Rollback control: attempt same CREATE + SELFDESTRUCT(self) on `prefunded_revert_child` inside REVERT!
        senders[9].sign_eip1559(
            chain_id,
            0,
            EIP6780_FACTORY_REVERT_ADDR,
            U256::zero(),
            encode_u256(0).to_vec(),
            600_000,
        ),
    ];
    let b2_tpl = create_payload(
        &make_payload_args(
            b1.hash(),
            1_790_000_024,
            FEE_RECIPIENT,
            H256::repeat_byte(0x73),
            Some(H256::repeat_byte(0x74)),
            vec![],
        ),
        &builder_store,
        Bytes::new(),
    )
    .unwrap_or_else(|e| panic!("b2 create_payload: {e}"));
    let b2 = builder_bc
        .build_payload_with_transactions(b2_tpl, b2_txs)
        .unwrap_or_else(|e| panic!("b2 build: {e}"))
        .payload;
    builder_bc
        .add_block(b2.clone())
        .unwrap_or_else(|e| panic!("builder add b2: {e}"));
    apply_fork_choice_with_deep_reorg(&builder_bc, b2.hash(), b1.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("builder FCU b2: {e}"));

    // --- Block 3 (3 txs): Later-block resurrection of WIPE_CONTRACT_1, WIPE_CONTRACT_16, WIPE_CONTRACT_64 ---
    let b3_txs = vec![
        senders[0].sign_eip1559(
            chain_id,
            2,
            WIPE_CONTRACT_1,
            U256::zero(),
            encode_three_u256(1, 1, 5001),
            200_000,
        ),
        senders[2].sign_eip1559(
            chain_id,
            2,
            WIPE_CONTRACT_16,
            U256::zero(),
            encode_three_u256(1, 4, 5016),
            400_000,
        ),
        senders[3].sign_eip1559(
            chain_id,
            2,
            WIPE_CONTRACT_64,
            U256::zero(),
            encode_three_u256(1, 8, 5064),
            600_000,
        ),
    ];
    let b3_tpl = create_payload(
        &make_payload_args(
            b2.hash(),
            1_790_000_036,
            FEE_RECIPIENT,
            H256::repeat_byte(0x75),
            Some(H256::repeat_byte(0x76)),
            vec![],
        ),
        &builder_store,
        Bytes::new(),
    )
    .unwrap_or_else(|e| panic!("b3 create_payload: {e}"));
    let b3 = builder_bc
        .build_payload_with_transactions(b3_tpl, b3_txs)
        .unwrap_or_else(|e| panic!("b3 build: {e}"))
        .payload;

    // Import all 3 blocks on EthrexDB v6 (optimized pipeline) AND cold sequential in-memory MPT!
    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("edb tempdir: {e}"));
    let (mut edb_store, edb_backend) = open_ethrexdb_store(edb_dir.path());
    edb_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("edb genesis: {e}"));
    let edb_bc = build_optimized_blockchain(edb_store.clone());

    let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
    let mut serial_mpt_store = open_memory_cold_store(serial_mpt_dir.path());
    serial_mpt_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("serial_mpt genesis: {e}"));
    let serial_mpt_bc = build_cold_serial_blockchain(serial_mpt_store.clone());

    let preexist_8_slots = expected_range_storage(1, 8, 0x77);
    let expected_tx_counts = [10usize, 10, 3];
    let ephemeral_child = derive_create_address(EIP6780_FACTORY_ADDR, 1);

    // Pre-execution precondition: BOTH pre-funded child accounts MUST exist with balance=500 at genesis!
    for &prefunded in &[prefunded_pruned_child, prefunded_revert_child] {
        let edb_g = edb_store
            .get_account_info(0, prefunded)
            .await
            .unwrap_or_else(|e| panic!("edb genesis prefunded {prefunded:#x}: {e}"))
            .unwrap_or_else(|| panic!("missing genesis prefunded {prefunded:#x} in EthrexDB"));
        let serial_mpt_g = serial_mpt_store
            .get_account_info(0, prefunded)
            .await
            .unwrap_or_else(|e| panic!("serial_mpt genesis prefunded {prefunded:#x}: {e}"))
            .unwrap_or_else(|| panic!("missing genesis prefunded {prefunded:#x} in in-memory MPT"));
        assert_eq!(edb_g, serial_mpt_g);
        assert_eq!((edb_g.nonce, edb_g.balance), (0, U256::from(500u64)));
    }

    let blocks = [&b1, &b2, &b3];
    let mut parent = genesis_hash;
    for (idx, blk) in blocks.iter().enumerate() {
        let bnum = u64::try_from(idx + 1).unwrap_or_else(|e| panic!("bnum overflow: {e}"));
        assert_eq!(
            blk.body.transactions.len(),
            expected_tx_counts[idx],
            "B{bnum}: builder omitted expected transactions!"
        );

        edb_bc
            .add_block_pipeline(decode_fresh_block(blk), None)
            .unwrap_or_else(|e| panic!("edb B{bnum}: {e}"));
        apply_fork_choice_with_deep_reorg(&edb_bc, blk.hash(), parent, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("edb FCU B{bnum}: {e}"));
        edb_bc.flat_state_cache().settle();
        assert_eq!(edb_bc.flat_state_cache().tip(), Some(blk.hash()));

        serial_mpt_bc
            .add_block(decode_fresh_block(blk))
            .unwrap_or_else(|e| panic!("serial_mpt B{bnum}: {e}"));
        apply_fork_choice_with_deep_reorg(&serial_mpt_bc, blk.hash(), parent, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("serial_mpt FCU B{bnum}: {e}"));

        let edb_r = edb_store
            .get_receipts_for_block(&blk.hash())
            .await
            .unwrap_or_else(|e| panic!("edb receipts B{bnum}: {e}"));
        let serial_mpt_r = serial_mpt_store
            .get_receipts_for_block(&blk.hash())
            .await
            .unwrap_or_else(|e| panic!("serial_mpt receipts B{bnum}: {e}"));
        assert_eq!(edb_r, serial_mpt_r);
        assert_eq!(
            edb_r.len(),
            expected_tx_counts[idx],
            "B{bnum}: unexpected receipt count"
        );
        assert!(
            edb_r.iter().all(|r| r.succeeded),
            "B{bnum}: all txs in Test 3 must succeed"
        );

        edb_store
            .checkpoint_inline_merkle_v2_through(blk.hash())
            .unwrap_or_else(|e| panic!("edb checkpoint B{bnum}: {e}"));
        assert_eq!(
            edb_store
                .verify_inline_merkle_v2()
                .unwrap_or_else(|e| panic!("edb verify_inline_merkle_v2 B{bnum}: {e}")),
            Some(blk.header.state_root),
            "B{bnum}: EthrexDB v6 verify_inline_merkle_v2 != block state_root!"
        );
        let (reconstructed, _, _) =
            independently_reconstruct_state_root(&serial_mpt_store, blk.header.state_root);
        assert_eq!(reconstructed, blk.header.state_root);

        // Per-block exhaustive storage-map & Yellow Paper storage_root verification!
        match bnum {
            1 => {
                assert_contract_storage_exact(
                    "B1_w1",
                    &edb_store,
                    &serial_mpt_store,
                    1,
                    blk.header.state_root,
                    WIPE_CONTRACT_1,
                    &expected_range_storage(1, 1, 100),
                    1,
                );
                assert_contract_storage_exact(
                    "B1_w2",
                    &edb_store,
                    &serial_mpt_store,
                    1,
                    blk.header.state_root,
                    WIPE_CONTRACT_2,
                    &expected_range_storage(1, 2, 200),
                    5,
                );
                assert_contract_storage_exact(
                    "B1_w16",
                    &edb_store,
                    &serial_mpt_store,
                    1,
                    blk.header.state_root,
                    WIPE_CONTRACT_16,
                    &expected_range_storage(1, 16, 300),
                    16,
                );
                assert_contract_storage_exact(
                    "B1_w64",
                    &edb_store,
                    &serial_mpt_store,
                    1,
                    blk.header.state_root,
                    WIPE_CONTRACT_64,
                    &expected_range_storage(1, 64, 400),
                    64,
                );
                assert_contract_storage_exact(
                    "B1_pre_other",
                    &edb_store,
                    &serial_mpt_store,
                    1,
                    blk.header.state_root,
                    EIP6780_PREEXIST_OTHER_ADDR,
                    &preexist_8_slots,
                    8,
                );
                assert_contract_storage_exact(
                    "B1_pre_self",
                    &edb_store,
                    &serial_mpt_store,
                    1,
                    blk.header.state_root,
                    EIP6780_PREEXIST_SELF_ADDR,
                    &preexist_8_slots,
                    8,
                );
                // Non-vacuous EIP-161 harness markers:
                // - slot 0 == 1: CALL(0) to BOTH EMPTY_TARGET_CALL0 & EXISTING_EMPTY_CALL0 succeeded
                // - slot 1 == 0 & slot 2 == 1: inner CALL reverted with exact 4-byte REVERT_MARKER (not OOG!)
                // - balance stayed 10_000 wei
                assert_eq!(
                    edb_store
                        .get_storage_at(1, EIP161_HARNESS_ADDR, H256::zero())
                        .unwrap_or_else(|e| panic!("harness slot 0: {e}")),
                    Some(U256::one()),
                    "EIP-161 harness CALL(0) must have succeeded (slot 0 == 1)"
                );
                assert_eq!(
                    edb_store
                        .get_storage_at(1, EIP161_HARNESS_ADDR, H256::from_low_u64_be(1))
                        .unwrap_or_else(|e| panic!("harness slot 1: {e}"))
                        .unwrap_or_default(),
                    U256::zero(),
                    "EIP-161 harness inner transfer+REVERT must have reverted (slot 1 == 0)"
                );
                assert_eq!(
                    edb_store
                        .get_storage_at(1, EIP161_HARNESS_ADDR, H256::from_low_u64_be(2))
                        .unwrap_or_else(|e| panic!("harness slot 2: {e}")),
                    Some(U256::one()),
                    "EIP-161 harness inner REVERT must have returned exact 4-byte REVERT_MARKER (slot 2 == 1)!"
                );
                let harness_info = edb_store
                    .get_account_info(1, EIP161_HARNESS_ADDR)
                    .await
                    .unwrap_or_else(|e| panic!("harness info: {e}"))
                    .unwrap_or_else(|| panic!("missing harness"));
                assert_eq!(
                    harness_info.balance,
                    U256::from(10_000u64),
                    "reverted 1000-wei inner transfer must have rolled back to original 10_000 wei balance!"
                );
                // Pre-B2 preservation check: BOTH pre-funded accounts still exist with balance=500 after B1!
                for &prefunded in &[prefunded_pruned_child, prefunded_revert_child] {
                    let e_info = edb_store
                        .get_account_info(1, prefunded)
                        .await
                        .unwrap_or_else(|e| panic!("B1 edb prefunded {prefunded:#x}: {e}"));
                    let r_info = serial_mpt_store
                        .get_account_info(1, prefunded)
                        .await
                        .unwrap_or_else(|e| panic!("B1 serial_mpt prefunded {prefunded:#x}: {e}"));
                    assert!(
                        e_info.is_some() && e_info == r_info,
                        "B1: untouched prefunded account {prefunded:#x} must still exist before B2!"
                    );
                }
            }
            2 => {
                // Full wipe to EMPTY_TRIE_HASH on 1, 16, 64-slot contracts!
                let empty_map = BTreeMap::new();
                assert_contract_storage_exact(
                    "B2_w1_wiped",
                    &edb_store,
                    &serial_mpt_store,
                    2,
                    blk.header.state_root,
                    WIPE_CONTRACT_1,
                    &empty_map,
                    1,
                );
                assert_contract_storage_exact(
                    "B2_w16_wiped",
                    &edb_store,
                    &serial_mpt_store,
                    2,
                    blk.header.state_root,
                    WIPE_CONTRACT_16,
                    &empty_map,
                    16,
                );
                assert_contract_storage_exact(
                    "B2_w64_wiped",
                    &edb_store,
                    &serial_mpt_store,
                    2,
                    blk.header.state_root,
                    WIPE_CONTRACT_64,
                    &empty_map,
                    64,
                );
                // Same-block wipe (1..=2) + disjoint resurrection (3..=5) on WIPE_CONTRACT_2!
                assert_contract_storage_exact(
                    "B2_w2_same_blk_resurrect",
                    &edb_store,
                    &serial_mpt_store,
                    2,
                    blk.header.state_root,
                    WIPE_CONTRACT_2,
                    &expected_range_storage(3, 5, 999),
                    5,
                );
                // Non-vacuous EIP-6780 factory proof: CREATE returned exact `ephemeral_child` AND bumped nonce 1 -> 2!
                assert_eq!(
                    edb_store
                        .get_storage_at(2, EIP6780_FACTORY_ADDR, H256::zero())
                        .unwrap_or_else(|e| panic!("factory slot 0: {e}")),
                    Some(U256::from_big_endian(&ephemeral_child.0)),
                    "EIP-6780 factory CREATE must have succeeded and recorded exact child address in slot 0!"
                );
                let fac_info = edb_store
                    .get_account_info(2, EIP6780_FACTORY_ADDR)
                    .await
                    .unwrap_or_else(|e| panic!("factory info: {e}"))
                    .unwrap_or_else(|| panic!("missing factory"));
                assert_eq!(
                    fac_info.nonce, 2,
                    "EIP-6780 factory nonce must increment to 2 after CREATE"
                );
                // Active post-Merge EIP-161/EIP-6780 deletion proof immediately after B2 on BOTH backends:
                // 1) `prefunded_pruned_child` (existed with 500 wei in genesis & B1!) MUST now be DELETED (`None`)!
                // 2) `prefunded_revert_child` (reverted CREATE+SELFDESTRUCT with verified REVERT_MARKER!) MUST SURVIVE!
                assert_eq!(
                    edb_store
                        .get_storage_at(2, EIP6780_FACTORY_SELF_ADDR, H256::zero())
                        .unwrap_or_else(|e| panic!("self factory slot 0: {e}")),
                    Some(U256::from_big_endian(&prefunded_pruned_child.0)),
                    "EIP-6780 self-destroy factory CREATE must record exact prefunded_pruned_child!"
                );
                assert_eq!(
                    edb_store
                        .get_storage_at(2, EIP6780_FACTORY_REVERT_ADDR, H256::zero())
                        .unwrap_or_else(|e| panic!("revert factory slot 0: {e}")),
                    Some(U256::one()),
                    "EIP-6780 revert factory must verify exact 4-byte REVERT_MARKER (not OOG)!"
                );
                assert_eq!(
                    edb_store
                        .get_account_info(2, prefunded_pruned_child)
                        .await
                        .unwrap_or_else(|e| panic!("B2 edb pruned child: {e}")),
                    None,
                    "B2: pre-existing prefunded_pruned_child MUST be actively pruned in EthrexDB!"
                );
                assert_eq!(
                    serial_mpt_store
                        .get_account_info(2, prefunded_pruned_child)
                        .await
                        .unwrap_or_else(|e| panic!("B2 serial_mpt pruned child: {e}")),
                    None,
                    "B2: pre-existing prefunded_pruned_child MUST be actively pruned in in-memory MPT!"
                );
                let rev_e = edb_store
                    .get_account_info(2, prefunded_revert_child)
                    .await
                    .unwrap_or_else(|e| panic!("B2 edb revert child: {e}"))
                    .unwrap_or_else(|| panic!("B2: reverted prefunded_revert_child must survive!"));
                let rev_r = serial_mpt_store
                    .get_account_info(2, prefunded_revert_child)
                    .await
                    .unwrap_or_else(|e| panic!("B2 serial_mpt revert child: {e}"))
                    .unwrap_or_else(|| {
                        panic!("B2: reverted prefunded_revert_child must survive in in-memory MPT!")
                    });
                assert_eq!(rev_e, rev_r);
                assert_eq!((rev_e.nonce, rev_e.balance), (0, U256::from(500u64)));
            }
            _ => {}
        }

        parent = blk.hash();
    }

    // Cold drop-and-reopen EthrexDB at B3 head and verify EVERY post-state invariant exhaustively!
    drop(edb_bc);
    drop(edb_backend);
    drop(edb_store);
    let (reopened_edb, _reopened_backend) = open_ethrexdb_store(edb_dir.path());
    assert_eq!(
        reopened_edb
            .verify_inline_merkle_v2()
            .unwrap_or_else(|e| panic!("reopened B3 verify: {e}")),
        Some(b3.header.state_root)
    );

    // 1. All 5 nonexistent EIP-161 targets + ephemeral_child + actively pruned pre-existing `prefunded_pruned_child`
    //    MUST be absent from BOTH backends after cold reopen; rollback control `prefunded_revert_child` MUST survive!
    for &absent in &[
        EMPTY_TARGET_CALL0,
        EMPTY_TARGET_TX0,
        EMPTY_TARGET_WD0,
        EMPTY_TARGET_SD0,
        EMPTY_TARGET_REVERT,
        ephemeral_child,
        prefunded_pruned_child,
    ] {
        assert_eq!(
            reopened_edb
                .get_account_info(3, absent)
                .await
                .unwrap_or_else(|e| panic!("edb absent {absent:#x}: {e}")),
            None,
            "EIP-161/6780 account {absent:#x} must be pruned in EthrexDB!"
        );
        assert_eq!(
            serial_mpt_store
                .get_account_info(3, absent)
                .await
                .unwrap_or_else(|e| panic!("serial_mpt absent {absent:#x}: {e}")),
            None,
            "EIP-161/6780 account {absent:#x} must be pruned in in-memory MPT!"
        );
    }
    let rev_e3 = reopened_edb
        .get_account_info(3, prefunded_revert_child)
        .await
        .unwrap_or_else(|e| panic!("reopened edb revert child: {e}"))
        .unwrap_or_else(|| panic!("reverted prefunded_revert_child must survive cold reopen!"));
    let rev_r3 = serial_mpt_store
        .get_account_info(3, prefunded_revert_child)
        .await
        .unwrap_or_else(|e| panic!("serial_mpt revert child: {e}"))
        .unwrap_or_else(|| {
            panic!("reverted prefunded_revert_child must survive in in-memory MPT!")
        });
    assert_eq!(rev_e3, rev_r3);
    assert_eq!((rev_e3.nonce, rev_e3.balance), (0, U256::from(500u64)));

    // 2. Drained EOA (balance == 0, nonce == 1) MUST survive EIP-161!
    let drained_info = reopened_edb
        .get_account_info(3, drained_eoa.address)
        .await
        .unwrap_or_else(|e| panic!("drained_eoa: {e}"))
        .unwrap_or_else(|| panic!("drained EOA with nonce=1 must NOT be pruned!"));
    assert_eq!(
        (drained_info.nonce, drained_info.balance),
        (1, U256::zero())
    );

    // 3. Non-zero withdrawal target received 1 Gwei (1_000_000_000 wei)
    let wd_info = reopened_edb
        .get_account_info(3, NONZERO_TARGET_WD)
        .await
        .unwrap_or_else(|e| panic!("wd target: {e}"))
        .unwrap_or_else(|| panic!("non-zero withdrawal target missing!"));
    assert_eq!(wd_info.balance, U256::from(1_000_000_000u64));

    // 4. EIP-6780 pre-existing SELFDESTRUCT to other: beneficiary got 5000 wei, contract kept exact code_hash & ALL 8 slots!
    let ben_info = reopened_edb
        .get_account_info(3, PREEXIST_SD_BENEFICIARY)
        .await
        .unwrap_or_else(|e| panic!("beneficiary: {e}"))
        .unwrap_or_else(|| panic!("beneficiary missing!"));
    assert_eq!(ben_info.balance, U256::from(5_000u64));
    let other_sd = reopened_edb
        .get_account_info(3, EIP6780_PREEXIST_OTHER_ADDR)
        .await
        .unwrap_or_else(|e| panic!("preexist other: {e}"))
        .unwrap_or_else(|| panic!("preexist other must NOT be deleted per EIP-6780!"));
    assert_eq!(other_sd.balance, U256::zero());
    assert_eq!(other_sd.code_hash, preexist_other_code_hash);
    assert_contract_storage_exact(
        "B3_pre_other",
        &reopened_edb,
        &serial_mpt_store,
        3,
        b3.header.state_root,
        EIP6780_PREEXIST_OTHER_ADDR,
        &preexist_8_slots,
        8,
    );

    // 5. EIP-6780 pre-existing SELFDESTRUCT to SELF: balance (7000 wei), exact code_hash, AND ALL 8 slots preserved!
    let self_sd = reopened_edb
        .get_account_info(3, EIP6780_PREEXIST_SELF_ADDR)
        .await
        .unwrap_or_else(|e| panic!("preexist self: {e}"))
        .unwrap_or_else(|| panic!("preexist self must NOT be deleted per EIP-6780!"));
    assert_eq!(self_sd.balance, U256::from(7_000u64));
    assert_eq!(self_sd.code_hash, preexist_self_code_hash);
    assert_contract_storage_exact(
        "B3_pre_self",
        &reopened_edb,
        &serial_mpt_store,
        3,
        b3.header.state_root,
        EIP6780_PREEXIST_SELF_ADDR,
        &preexist_8_slots,
        8,
    );

    // 6. Exhaustive B3 resurrected storage maps & Yellow Paper storage_roots across ALL 4 wipe contracts!
    assert_contract_storage_exact(
        "B3_w1",
        &reopened_edb,
        &serial_mpt_store,
        3,
        b3.header.state_root,
        WIPE_CONTRACT_1,
        &expected_range_storage(1, 1, 5001),
        1,
    );
    assert_contract_storage_exact(
        "B3_w2",
        &reopened_edb,
        &serial_mpt_store,
        3,
        b3.header.state_root,
        WIPE_CONTRACT_2,
        &expected_range_storage(3, 5, 999),
        5,
    );
    assert_contract_storage_exact(
        "B3_w16",
        &reopened_edb,
        &serial_mpt_store,
        3,
        b3.header.state_root,
        WIPE_CONTRACT_16,
        &expected_range_storage(1, 4, 5016),
        16,
    );
    assert_contract_storage_exact(
        "B3_w64",
        &reopened_edb,
        &serial_mpt_store,
        3,
        b3.header.state_root,
        WIPE_CONTRACT_64,
        &expected_range_storage(1, 8, 5064),
        64,
    );
}

// ============================================================================
// TEST 4: All 5 Tx Types (0..=4), Receipts Root, Logs Bloom, Withdrawals Root,
//         EIP-7685 Requests Hash (Realistic 76B/116B Payloads, Lexicographical
//         Order & Empty-Type Omission), Empty Block, AND Full-Block EIP-6110
//         Rejection & State-Integrity Proof!
// ============================================================================

const LOG_EMITTER_ADDR: Address = Address::repeat_byte(0x31);
const REVERT_LOG_ADDR: Address = Address::repeat_byte(0x32);
const EIP7702_QUEUE_DELEGATE_ADDR: Address = Address::repeat_byte(0x33);

/// Build a canonical 576-byte EIP-6110 ABI-encoded `DepositEvent` payload.
fn build_canonical_deposit_abi(seed: u8) -> (Vec<u8>, [u8; 192]) {
    let mut data = vec![0u8; 576];
    let offsets: [u32; 5] = [160, 256, 320, 384, 512];
    let sizes: [u32; 5] = [48, 32, 8, 96, 8];
    for (i, (&off, &sz)) in offsets.iter().zip(sizes.iter()).enumerate() {
        data[i * 32 + 28..i * 32 + 32].copy_from_slice(&off.to_be_bytes());
        let o = usize::try_from(off).unwrap_or_else(|e| panic!("offset overflow: {e}"));
        data[o + 28..o + 32].copy_from_slice(&sz.to_be_bytes());
    }
    let pubkey = [seed.wrapping_add(1); 48];
    let creds = [seed.wrapping_add(2); 32];
    let amount: u64 = 32_000_000_000u64 + u64::from(seed);
    let sig = [seed.wrapping_add(3); 96];
    let index: u64 = u64::from(seed);

    data[160 + 32..160 + 32 + 48].copy_from_slice(&pubkey);
    data[256 + 32..256 + 32 + 32].copy_from_slice(&creds);
    data[320 + 32..320 + 32 + 8].copy_from_slice(&amount.to_le_bytes());
    data[384 + 32..384 + 32 + 96].copy_from_slice(&sig);
    data[512 + 32..512 + 32 + 8].copy_from_slice(&index.to_le_bytes());

    let mut summary = [0u8; 192];
    summary[0..48].copy_from_slice(&pubkey);
    summary[48..80].copy_from_slice(&creds);
    summary[80..88].copy_from_slice(&amount.to_le_bytes());
    summary[88..184].copy_from_slice(&sig);
    summary[184..192].copy_from_slice(&index.to_le_bytes());
    (data, summary)
}

/// Deposit mock contract deployed at `chain_config.deposit_contract_address`:
/// Copies entire calldata into memory and emits `LOG1(0, CALLDATASIZE, DEPOSIT_TOPIC)`.
fn deposit_emitter_code() -> Bytes {
    let mut a = Asm::new();
    a.op(0x36).push1(0).push1(0).op(0x37); // CALLDATACOPY(0, 0, CALLDATASIZE)
    a.push32(DEPOSIT_TOPIC.0).op(0x36).push1(0).op(0xa1); // LOG1
    a.op(0x00);
    a.finish()
}

/// Realistic EIP-7002 (76-byte) / EIP-7251 (116-byte) system request queue contract:
/// - When `CALLER == SYSTEM_ADDRESS`: loads slot 0 (`tag_word`), clears slot 0 to 0; if `tag_word == 0`
///   returns empty 0 bytes, else writes `tag_word` into mem[0..32], mem[32..64], mem[64..96], mem[96..128]
///   and returns `record_len` bytes (`76` for EIP-7002 withdrawals, `116` for EIP-7251 consolidations!).
/// - Otherwise (user tx): stores `CALLDATALOAD(0)` in slot 0.
fn system_request_queue_code(record_len: u8) -> Bytes {
    assert!(record_len <= 128);
    let mut a = Asm::new();
    a.op(0x33).push20(SYSTEM_ADDRESS).op(0x14);
    let sys_pos = a.pc() + 1;
    a.push1(0).op(0x57); // JUMPI sys
    a.push1(0).op(0x35).push1(0).op(0x55).op(0x00); // SSTORE(0, CALLDATALOAD(0)); STOP

    let sys_pc = a.pc();
    a.op(0x5b);
    a.push1(0).op(0x54); // [word]
    a.push1(0).push1(0).op(0x55); // SSTORE(0, 0)
    a.op(0x80).op(0x15); // ISZERO(word)
    let empty_pos = a.pc() + 1;
    a.push1(0).op(0x57); // JUMPI empty
    // Populate 128 bytes with `word` and return exact `record_len` bytes (76B or 116B!)
    for off in [0u8, 32, 64, 96] {
        a.op(0x80).push1(off).op(0x52); // DUP1; MSTORE(off, word)
    }
    a.op(0x50).push1(record_len).push1(0).op(0xf3); // POP; RETURN(0, record_len)
    let empty_pc = a.pc();
    a.op(0x5b).push1(0).push1(0).op(0xf3); // RETURN(0, 0)

    a.code[sys_pos] = u8::try_from(sys_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[empty_pos] = u8::try_from(empty_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.finish()
}

fn expand_system_record(word: [u8; 32], len: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(128);
    for _ in 0..4 {
        buf.extend_from_slice(&word);
    }
    buf.truncate(len);
    buf
}

/// Multi-log emitter contract:
/// - `CALLDATALOAD(0) == 1`: emits 1 `LOG1` event
/// - `CALLDATALOAD(0) == 2`: emits `LOG0`, `LOG2`, `LOG4`, AND makes an inner `CALL` to `REVERT_LOG_ADDR`
///   (whose inner `LOG4` MUST be rolled back!), then succeeds!
fn log_emitter_code() -> Bytes {
    let mut a = Asm::new();
    a.push1(0xab).push1(0).op(0x52); // mem[0..32] = 0xab
    a.push1(0).op(0x35).push1(1).op(0x14); // mode == 1?
    let mode1_pos = a.pc() + 1;
    a.push2(0).op(0x57);

    // mode == 2: LOG0 + LOG2 + LOG4 + reverted inner call to REVERT_LOG_ADDR
    a.push1(32).push1(0).op(0xa0); // LOG0
    a.push32(H256::repeat_byte(0x12).0)
        .push32(H256::repeat_byte(0x11).0)
        .push1(32)
        .push1(0)
        .op(0xa2); // LOG2
    a.push32(H256::repeat_byte(0x44).0)
        .push32(H256::repeat_byte(0x43).0)
        .push32(H256::repeat_byte(0x42).0)
        .push32(H256::repeat_byte(0x41).0)
        .push1(32)
        .push1(0)
        .op(0xa4); // LOG4
    // Call REVERT_LOG_ADDR and verify it reached its explicit REVERT(28, 4) with REVERT_MARKER
    // (storing verified == 1 in slot 0 to rule out OOG / exceptional-halt false positives!).
    a.push1(0)
        .push1(0)
        .push1(0)
        .push1(0)
        .push1(0)
        .push20(REVERT_LOG_ADDR)
        .push2(50_000)
        .op(0xf1); // [call_ok]
    a.op(0x15); // [!call_ok]
    a.op(0x3d).push1(4).op(0x14).op(0x16); // && RETURNDATASIZE == 4
    a.push1(4).push1(0).push1(0).op(0x3e); // RETURNDATACOPY(0, 0, 4)
    a.push1(0).op(0x51).push1(224).op(0x1c); // MLOAD(0) >> 224
    a.push4(REVERT_MARKER).op(0x14).op(0x16); // && marker == REVERT_MARKER
    a.push1(0).op(0x55); // SSTORE(0, verified)
    a.op(0x00);

    let mode1_pc = a.pc();
    a.op(0x5b);
    a.push32(H256::repeat_byte(0xaa).0)
        .push1(32)
        .push1(0)
        .op(0xa1); // LOG1
    a.op(0x00);

    let mode1_u16 = u16::try_from(mode1_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[mode1_pos..mode1_pos + 2].copy_from_slice(&mode1_u16.to_be_bytes());
    a.finish()
}

/// Emits a distinctive `LOG4` (topics `0xee..eb`) and immediately `REVERT`s with 4-byte `REVERT_MARKER`!
fn revert_log_code() -> Bytes {
    let mut a = Asm::new();
    a.push1(0xee).push1(0).op(0x52);
    a.push32(H256::repeat_byte(0xee).0)
        .push32(H256::repeat_byte(0xed).0)
        .push32(H256::repeat_byte(0xec).0)
        .push32(H256::repeat_byte(0xeb).0)
        .push1(32)
        .push1(0)
        .op(0xa4); // LOG4
    a.push4(REVERT_MARKER).push1(0).op(0x52); // MSTORE(0, REVERT_MARKER)
    a.push1(4).push1(28).op(0xfd); // REVERT(28, 4)
    a.finish()
}

/// EIP-7702 delegate target: emits `LOG3` and queues withdrawal/consolidation requests if non-zero.
fn eip7702_queue_delegate_code() -> Bytes {
    let mut a = Asm::new();
    a.push32(H256::repeat_byte(0x73).0)
        .push32(H256::repeat_byte(0x72).0)
        .push32(H256::repeat_byte(0x71).0)
        .push1(0)
        .push1(0)
        .op(0xa3);
    a.push1(0).op(0x35).op(0x15);
    let skip_wd_pos = a.pc() + 1;
    a.push1(0).op(0x57);
    a.push1(0).op(0x35).push1(0).op(0x52);
    a.push1(0)
        .push1(0)
        .push1(32)
        .push1(0)
        .push1(0)
        .push20(WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address)
        .push2(50_000)
        .op(0xf1)
        .op(0x50);
    let skip_wd_pc = a.pc();
    a.op(0x5b);
    a.push1(32).op(0x35).op(0x15);
    let skip_cons_pos = a.pc() + 1;
    a.push1(0).op(0x57);
    a.push1(32).op(0x35).push1(0).op(0x52);
    a.push1(0)
        .push1(0)
        .push1(32)
        .push1(0)
        .push1(0)
        .push20(CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS.address)
        .push2(50_000)
        .op(0xf1)
        .op(0x50);
    let skip_cons_pc = a.pc();
    a.op(0x5b).op(0x00);

    a.code[skip_wd_pos] = u8::try_from(skip_wd_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.code[skip_cons_pos] =
        u8::try_from(skip_cons_pc).unwrap_or_else(|e| panic!("pc overflow: {e}"));
    a.finish()
}

#[allow(clippy::too_many_arguments)]
fn sign_legacy_tx(
    sender: &TestAccount,
    chain_id: u64,
    nonce: u64,
    to: Address,
    value: U256,
    data: Vec<u8>,
    gas: u64,
    gas_price: u64,
) -> Transaction {
    let mut tx = Transaction::LegacyTransaction(LegacyTransaction {
        nonce,
        gas_price: U256::from(gas_price),
        gas,
        to: TxKind::Call(to),
        value,
        data: Bytes::from(data),
        v: U256::from(chain_id * 2 + 35),
        ..Default::default()
    });
    let (payload, _) = tx
        .signing_payload()
        .unwrap_or_else(|e| panic!("legacy signing_payload: {e}"))
        .unwrap_or_else(|| panic!("legacy missing signing_payload"));
    let digest = keccak(&payload).0;
    let msg = Message::from_digest(digest);
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &sender.secret_key)
        .serialize_compact();
    if let Transaction::LegacyTransaction(inner) = &mut tx {
        inner.r = U256::from_big_endian(&sig[..32]);
        inner.s = U256::from_big_endian(&sig[32..]);
        let parity = u64::from(i32::from(rec_id) != 0);
        inner.v = U256::from(chain_id * 2 + 35 + parity);
    }
    tx
}

#[allow(clippy::too_many_arguments)]
fn sign_eip2930_tx(
    sender: &TestAccount,
    chain_id: u64,
    nonce: u64,
    to: Address,
    value: U256,
    data: Vec<u8>,
    gas_limit: u64,
    access_list: Vec<(Address, Vec<H256>)>,
) -> Transaction {
    let mut tx = Transaction::EIP2930Transaction(EIP2930Transaction {
        chain_id,
        nonce,
        gas_price: U256::from(100_000_000_000u64),
        gas_limit,
        to: TxKind::Call(to),
        value,
        data: Bytes::from(data),
        access_list,
        ..Default::default()
    });
    let (payload, _) = tx
        .signing_payload()
        .unwrap_or_else(|e| panic!("eip2930 signing_payload: {e}"))
        .unwrap_or_else(|| panic!("eip2930 missing signing_payload"));
    let digest = keccak(&payload).0;
    let msg = Message::from_digest(digest);
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &sender.secret_key)
        .serialize_compact();
    if let Transaction::EIP2930Transaction(inner) = &mut tx {
        inner.signature_r = U256::from_big_endian(&sig[..32]);
        inner.signature_s = U256::from_big_endian(&sig[32..]);
        inner.signature_y_parity = U256::from(u8::from(i32::from(rec_id) != 0));
    }
    tx
}

#[allow(clippy::too_many_arguments)]
fn sign_eip4844_tx(
    sender: &TestAccount,
    chain_id: u64,
    nonce: u64,
    to: Address,
    value: U256,
    data: Vec<u8>,
    gas: u64,
    blob_hashes: Vec<H256>,
) -> Transaction {
    let mut tx = Transaction::EIP4844Transaction(EIP4844Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::from(2_000_000_000u64),
        max_fee_per_gas: U256::from(100_000_000_000u64),
        gas,
        to,
        value,
        data: Bytes::from(data),
        access_list: Vec::new(),
        max_fee_per_blob_gas: U256::from(100_000_000_000u64),
        blob_versioned_hashes: blob_hashes,
        ..Default::default()
    });
    let (payload, _) = tx
        .signing_payload()
        .unwrap_or_else(|e| panic!("eip4844 signing_payload: {e}"))
        .unwrap_or_else(|| panic!("eip4844 missing signing_payload"));
    let digest = keccak(&payload).0;
    let msg = Message::from_digest(digest);
    let (rec_id, sig) = SECP256K1
        .sign_ecdsa_recoverable(&msg, &sender.secret_key)
        .serialize_compact();
    if let Transaction::EIP4844Transaction(inner) = &mut tx {
        inner.signature_r = U256::from_big_endian(&sig[..32]);
        inner.signature_s = U256::from_big_endian(&sig[32..]);
        inner.signature_y_parity = U256::from(u8::from(i32::from(rec_id) != 0));
    }
    tx
}

#[tokio::test]
async fn p0c5_all_tx_types_receipts_bloom_withdrawals_and_eip7685_requests_hash() {
    // 0. Exhaustive unit-level regression proof for EIP-6110 full 32-byte offset/size validation fix!
    let (valid_dep_abi, valid_dep_summary) = build_canonical_deposit_abi(7);
    let parsed = Deposit::from_abi_byte_array(&valid_dep_abi)
        .unwrap_or_else(|| panic!("canonical 576B deposit ABI must parse"));
    assert_eq!(parsed.to_summarized_byte_array(), valid_dep_summary);
    assert!(Deposit::from_abi_byte_array(&valid_dep_abi[..575]).is_none());
    let mut len_577 = valid_dep_abi.clone();
    len_577.push(0);
    assert!(Deposit::from_abi_byte_array(&len_577).is_none());
    for word_off in [0usize, 32, 64, 96, 128, 160, 256, 320, 384, 512] {
        for byte_idx in 0usize..32 {
            let mut corrupted = valid_dep_abi.clone();
            corrupted[word_off + byte_idx] ^= 0x01;
            assert!(
                Deposit::from_abi_byte_array(&corrupted).is_none(),
                "EIP-6110 violation: Deposit::from_abi_byte_array accepted mutated byte at word={word_off} + {byte_idx}!"
            );
        }
    }

    // 1. Setup Osaka genesis with Deposit (192B), EIP-7002 Withdrawal (76B), EIP-7251 Consolidation (116B), and log contracts
    let senders: Vec<TestAccount> = (60u8..=67u8).map(TestAccount::from_seed_byte).collect();
    let eip7702_auth = TestAccount::from_seed_byte(68);
    let mut genesis = build_test_genesis("fixtures/genesis/l1.json", &senders);
    genesis.config.osaka_time = Some(0);
    genesis.config.amsterdam_time = None;
    let chain_id = genesis.config.chain_id;
    let deposit_addr = genesis.config.deposit_contract_address;
    assert_ne!(
        deposit_addr,
        Address::zero(),
        "l1.json must configure non-zero deposit_contract_address"
    );

    const EIP7002_WITHDRAWAL_RECORD_LEN: u8 = 76;
    const EIP7251_CONSOLIDATION_RECORD_LEN: u8 = 116;

    for (addr, code) in [
        (deposit_addr, deposit_emitter_code()),
        (
            WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS.address,
            system_request_queue_code(EIP7002_WITHDRAWAL_RECORD_LEN),
        ),
        (
            CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS.address,
            system_request_queue_code(EIP7251_CONSOLIDATION_RECORD_LEN),
        ),
        (LOG_EMITTER_ADDR, log_emitter_code()),
        (REVERT_LOG_ADDR, revert_log_code()),
        (EIP7702_QUEUE_DELEGATE_ADDR, eip7702_queue_delegate_code()),
    ] {
        genesis.alloc.insert(
            addr,
            GenesisAccount {
                code,
                storage: BTreeMap::new(),
                balance: U256::zero(),
                nonce: 1,
            },
        );
    }

    let builder_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("builder tempdir: {e}"));
    let mut builder_store = open_memory_cold_store(builder_dir.path());
    builder_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("builder genesis: {e}"));
    let builder_bc = build_cold_serial_blockchain(builder_store.clone());
    let genesis_hash = builder_store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("genesis hdr: {e}"))
        .unwrap_or_else(|| panic!("missing genesis hdr"))
        .hash();

    // --- Block 1: All 5 Tx Types (0..=4) + Logs + Reverts + Withdrawals + ALL 3 EIP-7685 Requests ---
    let (dep1_abi, dep1_summary) = build_canonical_deposit_abi(1);
    let wd1_word = [0x11u8; 32];
    let cons1_word = [0x22u8; 32];
    let wd1_payload = expand_system_record(wd1_word, usize::from(EIP7002_WITHDRAWAL_RECORD_LEN));
    let cons1_payload =
        expand_system_record(cons1_word, usize::from(EIP7251_CONSOLIDATION_RECORD_LEN));
    let mut b1_auth_calldata = Vec::with_capacity(64);
    b1_auth_calldata.extend_from_slice(&wd1_word);
    b1_auth_calldata.extend_from_slice(&cons1_word);

    let mut blob_h1 = [0x01u8; 32];
    blob_h1[31] = 0xaa;
    let mut blob_h2 = [0x01u8; 32];
    blob_h2[31] = 0xbb;

    let b1_txs = vec![
        sign_legacy_tx(
            &senders[0],
            chain_id,
            0,
            Address::repeat_byte(0x81),
            U256::from(1234u64),
            vec![],
            21_000,
            100_000_000_000,
        ),
        sign_eip2930_tx(
            &senders[1],
            chain_id,
            0,
            LOG_EMITTER_ADDR,
            U256::zero(),
            encode_u256(1).to_vec(),
            150_000,
            vec![(LOG_EMITTER_ADDR, vec![H256::zero()])],
        ),
        senders[2].sign_eip1559(
            chain_id,
            0,
            LOG_EMITTER_ADDR,
            U256::zero(),
            encode_u256(2).to_vec(),
            250_000,
        ),
        senders[3].sign_eip1559(chain_id, 0, REVERT_LOG_ADDR, U256::zero(), vec![], 150_000),
        sign_eip4844_tx(
            &senders[4],
            chain_id,
            0,
            deposit_addr,
            U256::zero(),
            dep1_abi.clone(),
            250_000,
            vec![H256::from(blob_h1), H256::from(blob_h2)],
        ),
        sign_eip7702_tx(
            &senders[5],
            chain_id,
            0,
            eip7702_auth.address,
            U256::zero(),
            b1_auth_calldata,
            350_000,
            vec![sign_eip7702_authorization(
                &eip7702_auth,
                chain_id,
                EIP7702_QUEUE_DELEGATE_ADDR,
                0,
            )],
        ),
    ];
    let b1_withdrawals = vec![
        Withdrawal {
            index: 10,
            validator_index: 100,
            address: Address::repeat_byte(0x82),
            amount: 0,
        },
        Withdrawal {
            index: 11,
            validator_index: 101,
            address: Address::repeat_byte(0x83),
            amount: 500,
        },
        Withdrawal {
            index: 12,
            validator_index: 102,
            address: Address::repeat_byte(0x84),
            amount: 32_000_000_000,
        },
    ];
    let b1_withdrawals_fixture = b1_withdrawals.clone();
    let b1_tpl = create_payload(
        &make_payload_args(
            genesis_hash,
            1_790_000_012,
            FEE_RECIPIENT,
            H256::repeat_byte(0x81),
            Some(H256::repeat_byte(0x82)),
            b1_withdrawals,
        ),
        &builder_store,
        Bytes::new(),
    )
    .unwrap_or_else(|e| panic!("b1 create_payload: {e}"));
    let b1 = builder_bc
        .build_payload_with_transactions(b1_tpl, b1_txs)
        .unwrap_or_else(|e| panic!("b1 build: {e}"))
        .payload;
    builder_bc
        .add_block(b1.clone())
        .unwrap_or_else(|e| panic!("builder add b1: {e}"));
    apply_fork_choice_with_deep_reorg(&builder_bc, b1.hash(), genesis_hash, genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("builder FCU b1: {e}"));

    // --- Block 2: Sparse EIP-7685 Requests: ONLY 0x00 (Deposit) + 0x02 (116B Consolidation), 0x01 EMPTY! ---
    let (dep2_abi, dep2_summary) = build_canonical_deposit_abi(2);
    let cons2_word = [0x33u8; 32];
    let cons2_payload =
        expand_system_record(cons2_word, usize::from(EIP7251_CONSOLIDATION_RECORD_LEN));
    let mut b2_cons_calldata = Vec::with_capacity(64);
    b2_cons_calldata.extend_from_slice(&[0u8; 32]);
    b2_cons_calldata.extend_from_slice(&cons2_word);

    let b2_txs = vec![
        senders[4].sign_eip1559(
            chain_id,
            1,
            deposit_addr,
            U256::zero(),
            dep2_abi.clone(),
            250_000,
        ),
        senders[5].sign_eip1559(
            chain_id,
            1,
            eip7702_auth.address,
            U256::zero(),
            b2_cons_calldata,
            250_000,
        ),
    ];
    let b2_tpl = create_payload(
        &make_payload_args(
            b1.hash(),
            1_790_000_024,
            FEE_RECIPIENT,
            H256::repeat_byte(0x83),
            Some(H256::repeat_byte(0x84)),
            vec![],
        ),
        &builder_store,
        Bytes::new(),
    )
    .unwrap_or_else(|e| panic!("b2 create_payload: {e}"));
    let b2 = builder_bc
        .build_payload_with_transactions(b2_tpl, b2_txs)
        .unwrap_or_else(|e| panic!("b2 build: {e}"))
        .payload;
    builder_bc
        .add_block(b2.clone())
        .unwrap_or_else(|e| panic!("builder add b2: {e}"));
    apply_fork_choice_with_deep_reorg(&builder_bc, b2.hash(), b1.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("builder FCU b2: {e}"));

    // --- Block 3: Empty Block (0 txs, 0 withdrawals, 0 requests!) ---
    let b3_tpl = create_payload(
        &make_payload_args(
            b2.hash(),
            1_790_000_036,
            FEE_RECIPIENT,
            H256::repeat_byte(0x85),
            Some(H256::repeat_byte(0x86)),
            vec![],
        ),
        &builder_store,
        Bytes::new(),
    )
    .unwrap_or_else(|e| panic!("b3 create_payload: {e}"));
    let b3 = builder_bc
        .build_payload_with_transactions(b3_tpl, vec![])
        .unwrap_or_else(|e| panic!("b3 build: {e}"))
        .payload;

    // Import all 3 blocks on EthrexDB v6 AND cold sequential in-memory MPT!
    let edb_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("edb tempdir: {e}"));
    let (mut edb_store, _edb_backend) = open_ethrexdb_store(edb_dir.path());
    edb_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("edb genesis: {e}"));
    let edb_bc = build_optimized_blockchain(edb_store.clone());

    let serial_mpt_dir = tempfile::tempdir().unwrap_or_else(|e| panic!("serial_mpt tempdir: {e}"));
    let mut serial_mpt_store = open_memory_cold_store(serial_mpt_dir.path());
    serial_mpt_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("serial_mpt genesis: {e}"));
    let serial_mpt_bc = build_cold_serial_blockchain(serial_mpt_store.clone());

    let expected_block_tx_counts = [6usize, 2, 0];
    let expected_block_wd_counts = [3usize, 0, 0];
    let mut parent = genesis_hash;
    for (idx, blk) in [&b1, &b2, &b3].iter().enumerate() {
        let bnum = u64::try_from(idx + 1).unwrap_or_else(|e| panic!("bnum overflow: {e}"));
        assert_eq!(
            blk.body.transactions.len(),
            expected_block_tx_counts[idx],
            "B{bnum}: unexpected transaction count in built block body!"
        );
        edb_bc
            .add_block_pipeline(decode_fresh_block(blk), None)
            .unwrap_or_else(|e| panic!("roots edb B{bnum}: {e}"));
        apply_fork_choice_with_deep_reorg(&edb_bc, blk.hash(), parent, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("roots edb FCU B{bnum}: {e}"));
        edb_bc.flat_state_cache().settle();

        serial_mpt_bc
            .add_block(decode_fresh_block(blk))
            .unwrap_or_else(|e| panic!("roots serial_mpt B{bnum}: {e}"));
        apply_fork_choice_with_deep_reorg(&serial_mpt_bc, blk.hash(), parent, genesis_hash)
            .await
            .unwrap_or_else(|e| panic!("roots serial_mpt FCU B{bnum}: {e}"));

        edb_store
            .checkpoint_inline_merkle_v2_through(blk.hash())
            .unwrap_or_else(|e| panic!("roots edb ckpt B{bnum}: {e}"));
        assert_eq!(
            edb_store
                .verify_inline_merkle_v2()
                .unwrap_or_else(|e| panic!("roots edb verify B{bnum}: {e}")),
            Some(blk.header.state_root)
        );
        let (reconstructed, _, _) =
            independently_reconstruct_state_root(&serial_mpt_store, blk.header.state_root);
        assert_eq!(reconstructed, blk.header.state_root);

        let edb_receipts = edb_store
            .get_receipts_for_block(&blk.hash())
            .await
            .unwrap_or_else(|e| panic!("edb receipts B{bnum}: {e}"));
        let serial_mpt_receipts = serial_mpt_store
            .get_receipts_for_block(&blk.hash())
            .await
            .unwrap_or_else(|e| panic!("serial_mpt receipts B{bnum}: {e}"));
        assert_eq!(edb_receipts, serial_mpt_receipts);
        assert_eq!(
            edb_receipts.len(),
            expected_block_tx_counts[idx],
            "B{bnum}: receipt count != expected tx count!"
        );
        for (tx_i, (tx, rcpt)) in blk
            .body
            .transactions
            .iter()
            .zip(edb_receipts.iter())
            .enumerate()
        {
            assert_eq!(
                rcpt.tx_type,
                tx.tx_type(),
                "B{bnum} tx {tx_i}: EIP-2718 receipt tx_type mismatch!"
            );
        }

        // 1. Truly independent `transactions_root` via standalone Yellow Paper RLP + MPT!
        let encoded_txs: Vec<Vec<u8>> = blk
            .body
            .transactions
            .iter()
            .map(yellow_paper_encode_tx)
            .collect();
        assert_eq!(
            blk.header.transactions_root,
            yellow_paper_ordered_trie_root(&encoded_txs),
            "B{bnum}: transactions_root diverged from standalone Yellow Paper RLP + MPT!"
        );

        // 2. Truly independent `receipts_root` & `logs_bloom` via standalone Yellow Paper RLP + MPT + Bloom!
        let encoded_receipts: Vec<Vec<u8>> = edb_receipts
            .iter()
            .map(yellow_paper_encode_receipt)
            .collect();
        assert_eq!(
            blk.header.receipts_root,
            yellow_paper_ordered_trie_root(&encoded_receipts),
            "B{bnum}: receipts_root diverged from standalone Yellow Paper RLP + MPT!"
        );
        let all_logs: Vec<Log> = edb_receipts
            .iter()
            .flat_map(|r| r.logs.iter().cloned())
            .collect();
        assert_eq!(
            blk.header.logs_bloom,
            yellow_paper_bloom_from_logs(&all_logs),
            "B{bnum}: logs_bloom diverged from standalone Yellow Paper Bloom!"
        );

        // 3. Truly independent `withdrawals_root` (exact fixture equality + post-Shanghai `Some`!)
        let wds = blk
            .body
            .withdrawals
            .as_deref()
            .unwrap_or_else(|| panic!("B{bnum}: Osaka block body must have Some(withdrawals)"));
        assert_eq!(
            wds.len(),
            expected_block_wd_counts[idx],
            "B{bnum}: unexpected withdrawal count in block body!"
        );
        if bnum == 1 {
            assert_eq!(
                wds,
                b1_withdrawals_fixture.as_slice(),
                "B1 withdrawals body diverged from input fixture!"
            );
        }
        let encoded_wds: Vec<Vec<u8>> = wds.iter().map(yellow_paper_encode_withdrawal).collect();
        assert_eq!(
            blk.header.withdrawals_root,
            Some(yellow_paper_ordered_trie_root(&encoded_wds)),
            "B{bnum}: withdrawals_root diverged from standalone Yellow Paper RLP + MPT!"
        );

        parent = blk.hash();
    }

    // Non-vacuous Block 1 exact per-tx receipt assertions (exact types, emitters, topics, data, cumulative gas!):
    let b1_rcpts = edb_store
        .get_receipts_for_block(&b1.hash())
        .await
        .unwrap_or_else(|e| panic!("b1 rcpts: {e}"));
    assert_eq!(b1_rcpts.len(), 6);
    assert_eq!(
        b1_rcpts.iter().map(|r| r.tx_type).collect::<Vec<_>>(),
        vec![
            TxType::Legacy,
            TxType::EIP2930,
            TxType::EIP1559,
            TxType::EIP1559,
            TxType::EIP4844,
            TxType::EIP7702,
        ]
    );
    let mut prev_cum = 0u64;
    for (i, r) in b1_rcpts.iter().enumerate() {
        assert!(
            r.cumulative_gas_used > prev_cum,
            "B1 tx {i}: cumulative_gas_used must strictly increase"
        );
        prev_cum = r.cumulative_gas_used;
    }
    assert_eq!(prev_cum, b1.header.gas_used);
    assert!(b1_rcpts[0].succeeded && b1_rcpts[0].logs.is_empty());
    assert!(b1_rcpts[1].succeeded && b1_rcpts[1].logs.len() == 1);
    assert_eq!(b1_rcpts[1].logs[0].address, LOG_EMITTER_ADDR);
    assert_eq!(b1_rcpts[1].logs[0].topics, vec![H256::repeat_byte(0xaa)]);
    assert_eq!(b1_rcpts[1].logs[0].data.as_ref(), &encode_u256(0xab));
    // Tx 2: LOG0 + LOG2 + LOG4 succeeded from LOG_EMITTER_ADDR with exact 0xab data; inner REVERT_LOG_ADDR
    //       reverted with exact 4-byte REVERT_MARKER (proven by LOG_EMITTER_ADDR slot 0 == 1) and rolled back!
    assert!(b1_rcpts[2].succeeded && b1_rcpts[2].logs.len() == 3);
    for (log_i, l) in b1_rcpts[2].logs.iter().enumerate() {
        assert_eq!(
            l.address, LOG_EMITTER_ADDR,
            "B1 tx 2 log {log_i}: wrong emitter address"
        );
        assert_eq!(
            l.data.as_ref(),
            &encode_u256(0xab),
            "B1 tx 2 log {log_i}: wrong log data"
        );
    }
    assert!(b1_rcpts[2].logs[0].topics.is_empty());
    assert_eq!(
        b1_rcpts[2].logs[1].topics,
        vec![H256::repeat_byte(0x11), H256::repeat_byte(0x12)]
    );
    assert_eq!(
        b1_rcpts[2].logs[2].topics,
        vec![
            H256::repeat_byte(0x41),
            H256::repeat_byte(0x42),
            H256::repeat_byte(0x43),
            H256::repeat_byte(0x44),
        ]
    );
    assert_eq!(
        edb_store
            .get_storage_at(3, LOG_EMITTER_ADDR, H256::zero())
            .unwrap_or_else(|e| panic!("log emitter slot 0: {e}")),
        Some(U256::one()),
        "B1 tx 2 inner REVERT_LOG_ADDR must have hit explicit REVERT_MARKER (not OOG)!"
    );
    assert_eq!(
        serial_mpt_store
            .get_storage_at(3, LOG_EMITTER_ADDR, H256::zero())
            .unwrap_or_else(|e| panic!("serial_mpt log emitter slot 0: {e}")),
        Some(U256::one())
    );
    // Tx 3: top-level REVERT -> status=0 and 0 logs!
    assert!(!b1_rcpts[3].succeeded && b1_rcpts[3].logs.is_empty());
    // Tx 4 (EIP-4844): emitted 1 deposit log with exact ABI payload!
    assert!(b1_rcpts[4].succeeded && b1_rcpts[4].logs.len() == 1);
    assert_eq!(b1_rcpts[4].logs[0].address, deposit_addr);
    assert_eq!(b1_rcpts[4].logs[0].topics, vec![*DEPOSIT_TOPIC]);
    assert_eq!(b1_rcpts[4].logs[0].data.as_ref(), dep1_abi.as_slice());
    // Tx 5 (EIP-7702): delegated LOG3 MUST execute in authority's address context with empty data!
    assert!(b1_rcpts[5].succeeded && b1_rcpts[5].logs.len() == 1);
    assert_eq!(
        b1_rcpts[5].logs[0].address, eip7702_auth.address,
        "EIP-7702 delegated LOG3 must be attributed to authority address!"
    );
    assert!(b1_rcpts[5].logs[0].data.is_empty());
    assert_eq!(
        b1_rcpts[5].logs[0].topics,
        vec![
            H256::repeat_byte(0x71),
            H256::repeat_byte(0x72),
            H256::repeat_byte(0x73),
        ]
    );

    // Non-vacuous Block 2 exact per-tx receipt assertions (exact count, types, statuses, cumulative gas, logs!):
    let b2_rcpts = edb_store
        .get_receipts_for_block(&b2.hash())
        .await
        .unwrap_or_else(|e| panic!("b2 rcpts: {e}"));
    assert_eq!(b2_rcpts.len(), 2);
    assert_eq!(
        b2_rcpts.iter().map(|r| r.tx_type).collect::<Vec<_>>(),
        vec![TxType::EIP1559, TxType::EIP1559]
    );
    assert!(b2_rcpts[0].succeeded && b2_rcpts[1].succeeded);
    assert!(
        b2_rcpts[0].cumulative_gas_used > 0
            && b2_rcpts[1].cumulative_gas_used > b2_rcpts[0].cumulative_gas_used
            && b2_rcpts[1].cumulative_gas_used == b2.header.gas_used
    );
    assert_eq!(b2_rcpts[0].logs.len(), 1);
    assert_eq!(b2_rcpts[0].logs[0].address, deposit_addr);
    assert_eq!(b2_rcpts[0].logs[0].topics, vec![*DEPOSIT_TOPIC]);
    assert_eq!(b2_rcpts[0].logs[0].data.as_ref(), dep2_abi.as_slice());
    assert_eq!(b2_rcpts[1].logs.len(), 1);
    assert_eq!(b2_rcpts[1].logs[0].address, eip7702_auth.address);
    assert!(b2_rcpts[1].logs[0].data.is_empty());
    assert_eq!(
        b2_rcpts[1].logs[0].topics,
        vec![
            H256::repeat_byte(0x71),
            H256::repeat_byte(0x72),
            H256::repeat_byte(0x73),
        ]
    );

    // EIP-7685 Block 1 `requests_hash`: exact lexicographical 0x00 (192B) || 0x01 (76B) || 0x02 (116B)!
    let exp_b1_req = yellow_paper_requests_hash(&[
        (0x00, dep1_summary.as_slice()),
        (0x01, wd1_payload.as_slice()),
        (0x02, cons1_payload.as_slice()),
    ]);
    assert_eq!(
        b1.header.requests_hash,
        Some(exp_b1_req),
        "B1 requests_hash diverged from EIP-7685 reference!"
    );
    let mut swapped_concat = Vec::with_capacity(96);
    for (ty, payload) in [
        (0x00u8, dep1_summary.as_slice()),
        (0x02u8, cons1_payload.as_slice()),
        (0x01u8, wd1_payload.as_slice()),
    ] {
        let mut t = vec![ty];
        t.extend_from_slice(payload);
        swapped_concat.extend_from_slice(&NativeCrypto.sha256(&t));
    }
    assert_ne!(exp_b1_req, H256::from(NativeCrypto.sha256(&swapped_concat)));

    // Block 2 sparse EIP-7685 (`0x00` + `0x02`, `0x01` EMPTY -> omitted!):
    let exp_b2_req = yellow_paper_requests_hash(&[
        (0x00, dep2_summary.as_slice()),
        (0x02, cons2_payload.as_slice()),
    ]);
    assert_eq!(
        b2.header.requests_hash,
        Some(exp_b2_req),
        "B2 sparse requests_hash diverged from EIP-7685 empty-type-omission rule!"
    );
    let mut wrong_with_empty_01 = Vec::with_capacity(96);
    for (ty, payload) in [
        (0x00u8, dep2_summary.as_slice()),
        (0x01u8, &[][..]),
        (0x02u8, cons2_payload.as_slice()),
    ] {
        let mut t = vec![ty];
        t.extend_from_slice(payload);
        wrong_with_empty_01.extend_from_slice(&NativeCrypto.sha256(&t));
    }
    assert_ne!(
        exp_b2_req,
        H256::from(NativeCrypto.sha256(&wrong_with_empty_01))
    );

    // Block 3 empty block invariants:
    assert_eq!(b3.header.transactions_root, *EMPTY_TRIE_HASH);
    assert_eq!(b3.header.receipts_root, *EMPTY_TRIE_HASH);
    assert_eq!(b3.header.logs_bloom, Bloom::zero());
    assert_eq!(b3.header.withdrawals_root, Some(*EMPTY_TRIE_HASH));
    assert_eq!(
        b3.header.requests_hash,
        Some(yellow_paper_requests_hash(&[]))
    );

    // Block 4 (Full-block negative EIP-6110 consensus test + complete pre/post state-integrity proof!):
    // Snapshot pre-B4 live overlay head, durable head, latest block number, and sender[6] state!
    let pre_live_head = edb_store.inline_merkle_v2_head_block();
    let pre_durable_head = edb_store.inline_merkle_v2_durable_head_block();
    let pre_sender6_edb = edb_store
        .get_account_info(3, senders[6].address)
        .await
        .unwrap_or_else(|e| panic!("pre sender6 edb: {e}"));
    let pre_sender6_rocks = serial_mpt_store
        .get_account_info(3, senders[6].address)
        .await
        .unwrap_or_else(|e| panic!("pre sender6 serial_mpt: {e}"));
    assert!(
        pre_sender6_edb.is_some() && pre_sender6_edb == pre_sender6_rocks,
        "pre-B4 sender6 snapshot must be present and equal on both backends!"
    );

    builder_bc
        .add_block(b3.clone())
        .unwrap_or_else(|e| panic!("builder add b3: {e}"));
    apply_fork_choice_with_deep_reorg(&builder_bc, b3.hash(), b2.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("builder FCU b3: {e}"));
    let (mut bad_dep_abi, _) = build_canonical_deposit_abi(9);
    bad_dep_abi[0] = 0x01; // Upper byte of 32-byte `pubkey_offset` corrupted!
    let bad_tx = senders[6].sign_eip1559(
        chain_id,
        0,
        deposit_addr,
        U256::zero(),
        bad_dep_abi,
        250_000,
    );
    let mut bad_blk = create_payload(
        &make_payload_args(
            b3.hash(),
            1_790_000_048,
            FEE_RECIPIENT,
            H256::repeat_byte(0x87),
            Some(H256::repeat_byte(0x88)),
            vec![],
        ),
        &builder_store,
        Bytes::new(),
    )
    .unwrap_or_else(|e| panic!("b4 create_payload: {e}"));
    bad_blk.header.transactions_root =
        yellow_paper_ordered_trie_root(&[yellow_paper_encode_tx(&bad_tx)]);
    bad_blk.body.transactions = vec![bad_tx];
    let bad_hash = bad_blk.hash();

    let edb_err = edb_bc
        .add_block_pipeline(decode_fresh_block(&bad_blk), None)
        .expect_err("EthrexDB v6 MUST reject malformed EIP-6110 deposit log!");
    assert!(
        matches!(
            &edb_err,
            ChainError::InvalidBlock(InvalidBlockError::InvalidTransaction(msg))
                if msg.contains("Invalid deposit request layout")
        ),
        "EthrexDB v6 rejected B4 for wrong reason (expected Invalid deposit request layout): {edb_err:?}"
    );
    let serial_mpt_err = serial_mpt_bc
        .add_block(decode_fresh_block(&bad_blk))
        .expect_err("in-memory MPT MUST reject malformed EIP-6110 deposit log!");
    assert!(
        matches!(
            &serial_mpt_err,
            ChainError::InvalidBlock(InvalidBlockError::InvalidTransaction(msg))
                if msg.contains("Invalid deposit request layout")
        ),
        "in-memory MPT rejected B4 for wrong reason (expected Invalid deposit request layout): {serial_mpt_err:?}"
    );

    // Exhaustive post-rejection state-integrity proof on BOTH EthrexDB v6 AND in-memory MPT:
    // FlatStateCache tip, live overlay head, durable head, canonical indices 3 & 4, absent header/body/receipts,
    // and sender[6] unchanged!
    edb_bc.flat_state_cache().settle();
    assert_eq!(
        edb_bc.flat_state_cache().tip(),
        Some(b3.hash()),
        "rejected B4 corrupted EthrexDB FlatStateCache tip!"
    );
    assert_eq!(
        edb_store.inline_merkle_v2_head_block(),
        pre_live_head,
        "rejected B4 mutated EthrexDB live overlay head!"
    );
    assert_eq!(
        edb_store.inline_merkle_v2_durable_head_block(),
        pre_durable_head,
        "rejected B4 mutated EthrexDB durable head!"
    );
    assert_eq!(
        edb_store
            .verify_inline_merkle_v2()
            .unwrap_or_else(|e| panic!("post-reject verify: {e}")),
        Some(b3.header.state_root)
    );
    for (store_label, store) in [("ethrexdb", &edb_store), ("memory", &serial_mpt_store)] {
        assert_eq!(
            store
                .get_latest_block_number()
                .unwrap_or_else(|e| panic!("{store_label} latest num: {e}")),
            3
        );
        assert_eq!(
            store
                .get_canonical_block_hash_sync(3)
                .unwrap_or_else(|e| panic!("{store_label} canon[3]: {e}")),
            Some(b3.hash())
        );
        assert_eq!(
            store
                .get_canonical_block_hash_sync(4)
                .unwrap_or_else(|e| panic!("{store_label} canon[4]: {e}")),
            None
        );
        assert_eq!(
            store
                .get_block_header_by_hash(bad_hash)
                .unwrap_or_else(|e| panic!("{store_label} bad hdr: {e}")),
            None,
            "rejected B4 header must NOT be persisted in {store_label}!"
        );
        assert!(
            !store
                .has_block_body_sync(bad_hash)
                .unwrap_or_else(|e| panic!("{store_label} bad body: {e}")),
            "rejected B4 body must NOT be persisted in {store_label}!"
        );
        assert!(
            store
                .get_receipts_for_block(&bad_hash)
                .await
                .unwrap_or_else(|e| panic!("{store_label} bad receipts: {e}"))
                .is_empty(),
            "rejected B4 receipts must NOT be persisted in {store_label}!"
        );
    }
    assert_eq!(
        edb_store
            .get_account_info(3, senders[6].address)
            .await
            .unwrap_or_else(|e| panic!("post sender6 edb: {e}")),
        pre_sender6_edb
    );
    assert_eq!(
        serial_mpt_store
            .get_account_info(3, senders[6].address)
            .await
            .unwrap_or_else(|e| panic!("post sender6 serial_mpt: {e}")),
        pre_sender6_rocks
    );

    // Continued usability proof: import a VALID empty B4 sibling on BOTH backends after rejecting bad_blk!
    let b4_valid_tpl = create_payload(
        &make_payload_args(
            b3.hash(),
            1_790_000_048,
            FEE_RECIPIENT,
            H256::repeat_byte(0x89),
            Some(H256::repeat_byte(0x8a)),
            vec![],
        ),
        &builder_store,
        Bytes::new(),
    )
    .unwrap_or_else(|e| panic!("b4 valid create_payload: {e}"));
    let b4_valid = builder_bc
        .build_payload_with_transactions(b4_valid_tpl, vec![])
        .unwrap_or_else(|e| panic!("b4 valid build: {e}"))
        .payload;
    edb_bc
        .add_block_pipeline(decode_fresh_block(&b4_valid), None)
        .unwrap_or_else(|e| panic!("valid B4 sibling edb failed after B4 rejection: {e}"));
    apply_fork_choice_with_deep_reorg(&edb_bc, b4_valid.hash(), b3.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("valid B4 sibling edb FCU: {e}"));
    edb_bc.flat_state_cache().settle();
    serial_mpt_bc
        .add_block(decode_fresh_block(&b4_valid))
        .unwrap_or_else(|e| panic!("valid B4 sibling serial_mpt failed after B4 rejection: {e}"));
    apply_fork_choice_with_deep_reorg(&serial_mpt_bc, b4_valid.hash(), b3.hash(), genesis_hash)
        .await
        .unwrap_or_else(|e| panic!("valid B4 sibling serial_mpt FCU: {e}"));
    edb_store
        .checkpoint_inline_merkle_v2_through(b4_valid.hash())
        .unwrap_or_else(|e| panic!("valid B4 sibling ckpt: {e}"));
    assert_eq!(
        edb_store
            .verify_inline_merkle_v2()
            .unwrap_or_else(|e| panic!("valid B4 sibling verify: {e}")),
        Some(b4_valid.header.state_root)
    );
    assert_eq!(
        edb_store
            .get_latest_block_number()
            .unwrap_or_else(|e| panic!("edb height 4: {e}")),
        4
    );
    assert_eq!(
        serial_mpt_store
            .get_latest_block_number()
            .unwrap_or_else(|e| panic!("serial_mpt height 4: {e}")),
        4
    );
}
