//! End-to-end ZK-soundness and consensus regression tests for `stateless::run`: builds full,
//! self-contained valid Amsterdam (`0x1501`) and BPO2 (`0x1401`) blocks that validate to
//! `successful_validation == true` (`output[32] == 1`), then applies single-field adversarial
//! mutations across header chains, `BLOCKHASH` witnesses, MPT pre-state / bytecode witnesses,
//! post-execution commitments, system contracts, and EIP-6110 deposit logs to prove every attack
//! fails closed (`output[32] == 0` or `SENTINEL`) at the expected stage with zero panics.

mod common;

use common::{STATE_ROOT, TestHeader, chain, int, uint256_le};
use crypto::{Crypto, HostCrypto};
use evm::execution::BlockEnv;
use evm::fork::{Amsterdam, Bpo2};
use evm::state::State;
use evm::transaction::{decode_transaction, recover_sender};
use primitives::{Address, B256, U256, rlp};
use ssz::SENTINEL;
use ssz::encode::Input;
use stateless::{
    AMSTERDAM_SCHEMA_ID, BPO2_SCHEMA_ID, Schema, Stage, block, execution, header, requests,
};
use trie::{BlockDiff, EMPTY_TRIE_ROOT, WitnessIndex, WitnessState};

const CHAIN_ID: u64 = 1;
const BLOCK_NUMBER: u64 = 300;
const GAS_LIMIT: u64 = 30_000_000;
const BASE_FEE: u64 = 7;
const TARGET_CONTRACT: Address = Address([0x42; 20]);
const WITHDRAWAL_RECIPIENT: Address = Address([0x77; 20]);
const ZERO_WITHDRAWAL_ABSENT: Address = Address([0x88; 20]);

/// A pre-state account to place in the test's witness MPT.
#[derive(Clone)]
struct PreAccount {
    address: Address,
    nonce: u64,
    balance: U256,
    code: Vec<u8>,
    storage: Vec<(B256, U256)>,
}

fn rlp_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    rlp::write_bytes(&mut out, bytes);
    out
}

fn rlp_u64(value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    rlp::write_u64(&mut out, value);
    out
}

fn rlp_u256(value: &U256) -> Vec<u8> {
    let mut out = Vec::new();
    rlp::write_u256(&mut out, value);
    out
}

fn rlp_list(items: &[Vec<u8>]) -> Vec<u8> {
    let payload: usize = items.iter().map(Vec::len).sum();
    let mut out = Vec::new();
    rlp::write_list_header(&mut out, payload);
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

fn compact_nibbles(nibbles: &[u8], leaf: bool) -> Vec<u8> {
    let flag = if leaf { 2u8 } else { 0u8 };
    let mut out = Vec::new();
    let rest = if nibbles.len() % 2 == 1 {
        out.push(16 * (flag + 1) + nibbles[0]);
        &nibbles[1..]
    } else {
        out.push(16 * flag);
        nibbles
    };
    for pair in rest.as_chunks::<2>().0 {
        out.push(16 * pair[0] + pair[1]);
    }
    out
}

fn to_nibbles(key: &B256) -> [u8; 64] {
    let mut out = [0u8; 64];
    for (i, byte) in key.0.iter().enumerate() {
        out[2 * i] = byte >> 4;
        out[2 * i + 1] = byte & 0x0f;
    }
    out
}

/// Builds a canonical secured MPT from `(secured_key, rlp_value)` pairs and collects every
/// hashed node (32+ bytes, plus the root) into `nodes`.
fn build_mpt(entries: Vec<(B256, Vec<u8>)>, nodes: &mut Vec<Vec<u8>>) -> B256 {
    if entries.is_empty() {
        return EMPTY_TRIE_ROOT;
    }
    let mut items: Vec<([u8; 64], Vec<u8>)> = entries
        .into_iter()
        .map(|(k, v)| (to_nibbles(&k), v))
        .collect();
    items.sort_by_key(|a| a.0);

    fn build_node(
        items: &[([u8; 64], Vec<u8>)],
        depth: usize,
        nodes: &mut Vec<Vec<u8>>,
        is_root: bool,
    ) -> Vec<u8> {
        let encoded = if items.len() == 1 {
            let path = compact_nibbles(&items[0].0[depth..], true);
            rlp_list(&[rlp_bytes(&path), rlp_bytes(&items[0].1)])
        } else {
            let mut lcp = 64 - depth;
            for pair in items.windows(2) {
                let mut shared = 0;
                while shared < lcp && pair[0].0[depth + shared] == pair[1].0[depth + shared] {
                    shared += 1;
                }
                lcp = shared;
            }
            if lcp > 0 {
                let path = compact_nibbles(&items[0].0[depth..depth + lcp], false);
                let child = build_node(items, depth + lcp, nodes, false);
                rlp_list(&[rlp_bytes(&path), child])
            } else {
                let mut slots = vec![rlp_bytes(&[]); 17];
                let mut start = 0;
                while start < items.len() {
                    let nibble = items[start].0[depth] as usize;
                    let mut end = start + 1;
                    while end < items.len() && items[end].0[depth] as usize == nibble {
                        end += 1;
                    }
                    slots[nibble] = build_node(&items[start..end], depth + 1, nodes, false);
                    start = end;
                }
                rlp_list(&slots)
            }
        };
        if is_root {
            nodes.push(encoded.clone());
            encoded
        } else if encoded.len() < 32 {
            encoded
        } else {
            let hash = HostCrypto.keccak256(&encoded);
            nodes.push(encoded);
            rlp_bytes(&hash.0)
        }
    }

    let root_rlp = build_node(&items, 0, nodes, true);
    HostCrypto.keccak256(&root_rlp)
}

/// Builds the state trie and all storage tries + code blobs for `accounts`.
fn build_pre_state(accounts: &[PreAccount]) -> (B256, Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut state_nodes = Vec::new();
    let mut codes = Vec::new();
    let mut state_entries = Vec::with_capacity(accounts.len());
    for acc in accounts {
        let storage_entries: Vec<(B256, Vec<u8>)> = acc
            .storage
            .iter()
            .filter(|(_, v)| !v.is_zero())
            .map(|(slot, val)| (HostCrypto.keccak256(&slot.0), rlp_u256(val)))
            .collect();
        let storage_root = build_mpt(storage_entries, &mut state_nodes);
        let code_hash = HostCrypto.keccak256(&acc.code);
        if !acc.code.is_empty() {
            codes.push(acc.code.clone());
        }
        let account_rlp = rlp_list(&[
            rlp_u64(acc.nonce),
            rlp_u256(&acc.balance),
            rlp_bytes(&storage_root.0),
            rlp_bytes(&code_hash.0),
        ]);
        state_entries.push((HostCrypto.keccak256(&acc.address.0), account_rlp));
    }
    let root = build_mpt(state_entries, &mut state_nodes);
    (root, state_nodes, codes)
}

/// Builds an EIP-1559 (type 2) transaction calling `to` with deterministic valid signature
/// `(y_parity = 0, r = 1, s = 1)` and returns `(raw_tx, recovered_sender)`.
fn signed_eip1559_tx(
    chain_id: u64,
    nonce: u64,
    gas_limit: u64,
    to: Address,
    data: &[u8],
) -> (Vec<u8>, Address) {
    let body = rlp_list(&[
        rlp_u64(chain_id),
        rlp_u64(nonce),
        rlp_u64(1),             // max_priority_fee_per_gas
        rlp_u64(BASE_FEE + 10), // max_fee_per_gas
        rlp_u64(gas_limit),
        rlp_bytes(&to.0),
        rlp_u64(0), // value
        rlp_bytes(data),
        rlp_list(&[]), // access_list
        rlp_u64(0),    // y_parity
        rlp_u64(1),    // r
        rlp_u64(1),    // s
    ]);
    let mut raw = Vec::with_capacity(1 + body.len());
    raw.push(0x02);
    raw.extend_from_slice(&body);
    let tx = decode_transaction(&raw).expect("valid EIP-1559 tx");
    let sender = recover_sender(&tx, &HostCrypto).expect("valid signature recovers sender");
    (raw, sender)
}

fn withdrawal(index: u64, validator: u64, address: Address, amount_gwei: u64) -> [u8; 44] {
    let mut out = [0u8; 44];
    out[0..8].copy_from_slice(&index.to_le_bytes());
    out[8..16].copy_from_slice(&validator.to_le_bytes());
    out[16..36].copy_from_slice(&address.0);
    out[36..44].copy_from_slice(&amount_gwei.to_le_bytes());
    out
}

/// Bytecode that:
/// 1. Reads `BLOCKHASH(BLOCK_NUMBER - 256)` (age 256) and stores it in slot 0.
/// 2. Reads `BLOCKHASH(BLOCK_NUMBER - 1)` (age 1) and stores it in slot 1.
/// 3. Emits a `LOG1` with topic `0xaa..aa` and 32 bytes of data so `logs_bloom` is non-zero.
fn blockhash_and_log_contract() -> Vec<u8> {
    let oldest = (BLOCK_NUMBER - 256) as u16;
    let parent = (BLOCK_NUMBER - 1) as u16;
    let mut code = Vec::new();
    // PUSH2 oldest; BLOCKHASH; PUSH0; SSTORE
    code.push(0x61);
    code.extend_from_slice(&oldest.to_be_bytes());
    code.extend_from_slice(&[0x40, 0x5f, 0x55]);
    // PUSH2 parent; BLOCKHASH; PUSH1 1; SSTORE
    code.push(0x61);
    code.extend_from_slice(&parent.to_be_bytes());
    code.extend_from_slice(&[0x40, 0x60, 0x01, 0x55]);
    // PUSH32 0xaa..aa; PUSH1 32; PUSH0; LOG1; STOP
    code.push(0x7f);
    code.extend_from_slice(&[0xaa; 32]);
    code.extend_from_slice(&[0x60, 0x20, 0x5f, 0xa1, 0x00]);
    code
}

/// Encodes a valid 576-byte EIP-6110 `DepositEvent(bytes,bytes,bytes,bytes,bytes)` payload
/// along with the expected 192-byte extracted deposit request.
fn deposit_event_data(seed: u8) -> (Vec<u8>, [u8; 192]) {
    let mut data = vec![0u8; 576];
    let fields: [(usize, usize); 5] = [(160, 48), (256, 32), (320, 8), (384, 96), (512, 8)];
    for (i, (offset, _)) in fields.iter().enumerate() {
        data[32 * i + 24..32 * i + 32].copy_from_slice(&(*offset as u64).to_be_bytes());
    }
    let mut expected = [0u8; 192];
    let mut cursor = 0;
    for (idx, (offset, size)) in fields.into_iter().enumerate() {
        data[offset + 24..offset + 32].copy_from_slice(&(size as u64).to_be_bytes());
        for j in 0..size {
            let byte = seed.wrapping_add((idx * 17 + j) as u8);
            data[offset + 32 + j] = byte;
            expected[cursor + j] = byte;
        }
        cursor += size;
    }
    (data, expected)
}

/// Bytecode that copies calldata into memory and emits `LOG1` with `DEPOSIT_EVENT_SIGNATURE_HASH`.
fn emit_deposit_log_contract() -> Vec<u8> {
    let mut code = Vec::new();
    // CALLDATASIZE PUSH0 PUSH0 CALLDATACOPY
    code.extend_from_slice(&[0x36, 0x5f, 0x5f, 0x37]);
    // PUSH32 DEPOSIT_EVENT_SIGNATURE_HASH; CALLDATASIZE; PUSH0; LOG1; STOP
    code.push(0x7f);
    code.extend_from_slice(&requests::DEPOSIT_EVENT_SIGNATURE_HASH.0);
    code.extend_from_slice(&[0x36, 0x5f, 0xa1, 0x00]);
    code
}

fn system_contracts<S: Schema>() -> Vec<PreAccount> {
    let mut addrs = vec![
        execution::BEACON_ROOTS_ADDRESS,
        execution::HISTORY_STORAGE_ADDRESS,
        execution::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
        execution::CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
    ];
    if S::BUILDER_REQUESTS {
        addrs.push(execution::BUILDER_DEPOSIT_CONTRACT_ADDRESS);
        addrs.push(execution::BUILDER_EXIT_CONTRACT_ADDRESS);
    }
    addrs
        .into_iter()
        .map(|address| PreAccount {
            address,
            nonce: 1,
            balance: U256::ZERO,
            code: vec![0x00], // STOP: non-empty code that succeeds with empty output
            storage: Vec::new(),
        })
        .collect()
}

fn seal<S: Schema>(values: &mut Input) {
    let body = values.body();
    let decoded = ssz::decode_stateless_input_as(&body, S::PAYLOAD).expect("SSZ decodes");
    let header_rlp = block::rebuild_header(&decoded.new_payload_request, &HostCrypto)
        .expect("payload implies header");
    values.payload.block_hash = HostCrypto.keccak256(&header_rlp).0;
}

fn encode_with_schema<S: Schema>(values: &Input) -> Vec<u8> {
    let schema = S::ID.to_be_bytes();
    [&schema[..], &values.body()].concat()
}

fn run_input<S: Schema>(values: &Input) -> ([u8; 43], Stage) {
    stateless::run_with_stage(&encode_with_schema::<S>(values), &HostCrypto)
}

/// Builds a complete, self-contained valid block under schema `S` (`Amsterdam` or `Bpo2`) with a
/// 256-header ancestor chain, pre-state witness, executed transaction(s), withdrawals, and sealed
/// commitments, and verifies `stateless::run_with_stage` accepts it (`output[32] == 1`).
fn build_valid_block<S: Schema>(
    extra_accounts: Vec<PreAccount>,
    transactions: Vec<Vec<u8>>,
    deposits: Vec<[u8; 192]>,
    ancestor_count: usize,
) -> Input {
    let mut accounts = system_contracts::<S>();
    accounts.extend(extra_accounts);
    let (pre_state_root, state_nodes, codes) = build_pre_state(&accounts);

    let first_num = BLOCK_NUMBER - ancestor_count as u64;
    let mut header_templates = Vec::with_capacity(ancestor_count);
    for i in 0..ancestor_count {
        let num = first_num + i as u64;
        let mut h = if S::ID == AMSTERDAM_SCHEMA_ID {
            TestHeader::amsterdam()
        } else {
            TestHeader::bpo5()
        };
        h = h
            .set(common::NUMBER, int(num as u128))
            .set(common::GAS_LIMIT, int(GAS_LIMIT as u128))
            .set(common::GAS_USED, int((GAS_LIMIT / 2) as u128))
            .set(common::TIMESTAMP, int((1000 + i * 12) as u128))
            .set(common::BASE_FEE_PER_GAS, int(BASE_FEE as u128));
        if i + 1 == ancestor_count {
            h = h.set(STATE_ROOT, pre_state_root.0.to_vec());
        }
        header_templates.push(h);
    }
    let headers = chain(header_templates);
    let parent_hash = HostCrypto.keccak256(headers.last().unwrap());

    let mut values = Input::empty(S::PAYLOAD);
    values.chain_id = CHAIN_ID;
    values.headers = headers;
    values.state = state_nodes;
    values.codes = codes;
    values.requests.deposits = deposits;
    values.payload.parent_hash = parent_hash.0;
    values.payload.fee_recipient = [0x11; 20];
    values.payload.block_number = BLOCK_NUMBER;
    values.payload.gas_limit = GAS_LIMIT;
    values.payload.timestamp = 1000 + (ancestor_count as u64) * 12;
    values.payload.base_fee_per_gas = uint256_le(BASE_FEE as u128);
    values.payload.transactions = transactions;
    values.payload.withdrawals = vec![
        withdrawal(0, 1, WITHDRAWAL_RECIPIENT, 10),
        // Zero-amount withdrawal to an absent account (EIP-4895 + EIP-161).
        withdrawal(1, 2, ZERO_WITHDRAWAL_ABSENT, 0),
    ];

    // Execute once to compute the true post-execution commitments, then seal block_hash.
    let body = values.body();
    let decoded = ssz::decode_stateless_input_as(&body, S::PAYLOAD).expect("SSZ decodes");
    let chain = header::validate_headers(&decoded.witness.headers, &HostCrypto).expect("headers");
    let presize = S::presize(&decoded.new_payload_request.execution_payload);
    let index = WitnessIndex::build_within(
        decoded.witness.state.iter(),
        decoded.witness.codes.iter(),
        presize.witness,
        &HostCrypto,
    );
    let pre_state = WitnessState::with_capacity(
        index,
        chain.parent.state_root,
        presize.accounts,
        presize.slots,
    );
    let env = BlockEnv {
        chain_id: U256::from_u64(CHAIN_ID),
        coinbase: decoded.new_payload_request.execution_payload.fee_recipient,
        number: BLOCK_NUMBER,
        timestamp: values.payload.timestamp,
        prev_randao: B256::ZERO,
        gas_limit: GAS_LIMIT,
        base_fee_per_gas: U256::from_u64(BASE_FEE),
        excess_blob_gas: 0,
        blob_base_fee: evm::gas::blob_base_fee::<S>(0),
        slot_number: 0,
        block_hashes: &chain.block_hashes,
    };
    let mut state = State::new(pre_state, presize.accounts, presize.slots);
    let output = execution::apply_body::<S, _, _>(
        &mut state,
        &env,
        &decoded.new_payload_request,
        CHAIN_ID,
        &HostCrypto,
    )
    .expect("baseline execution succeeds");
    let post_root = state.post_state_root(&HostCrypto).expect("post_state_root");

    values.payload.gas_used = output.gas.execution_gas_used.max(output.gas.state_gas_used);
    values.payload.state_root = post_root.0;
    values.payload.receipts_root = output.receipts_root.expect("receipts root").0;
    values.payload.logs_bloom = output.bloom;
    values.payload.blob_gas_used = output.gas.blob_gas_used;
    if S::BLOCK_ACCESS_LIST {
        values.payload.block_access_list = output.block_access_list;
    }
    seal::<S>(&mut values);

    // Sanity check: baseline must validate to true (`output[32] == 1`) with matching output fields.
    let (out, stage) = run_input::<S>(&values);
    assert_eq!(stage, Stage::Bal, "valid baseline must pass all stages");
    assert_eq!(
        out[32], 1,
        "valid baseline must set successful_validation=1"
    );
    assert_eq!(out[33..41], CHAIN_ID.to_le_bytes());
    assert_eq!(out[41..43], S::ID.to_le_bytes());
    values
}

fn default_valid_block<S: Schema>() -> Input {
    let (raw_tx, sender) = signed_eip1559_tx(CHAIN_ID, 0, 1_000_000, TARGET_CONTRACT, &[]);
    let accounts = vec![
        PreAccount {
            address: sender,
            nonce: 0,
            balance: U256::from_u64(1_000_000_000_000_000),
            code: Vec::new(),
            storage: Vec::new(),
        },
        PreAccount {
            address: TARGET_CONTRACT,
            nonce: 1,
            balance: U256::ZERO,
            code: blockhash_and_log_contract(),
            storage: Vec::new(),
        },
    ];
    build_valid_block::<S>(accounts, vec![raw_tx], Vec::new(), 256)
}

fn assert_default_block_semantics<S: Schema>(baseline: &Input) {
    assert_ne!(
        baseline.payload.logs_bloom, [0u8; 256],
        "LOG1 must populate logs_bloom"
    );
    let expected_oldest = U256::from_be_bytes(&HostCrypto.keccak256(&baseline.headers[0]).0);
    let expected_parent =
        U256::from_be_bytes(&HostCrypto.keccak256(baseline.headers.last().unwrap()).0);
    assert_ne!(expected_oldest, U256::ZERO);
    assert_ne!(expected_parent, U256::ZERO);
    assert_ne!(expected_oldest, expected_parent);

    let mut target_slots = Vec::new();
    let mut withdrawal_balance = None;
    let mut zero_withdrawal_account = Some(None);
    let (out, stage) =
        stateless::run_with_diff(&encode_with_schema::<S>(baseline), &HostCrypto, |diff| {
            target_slots = diff.slots(&TARGET_CONTRACT).collect();
            for (addr, acc) in diff.accounts() {
                if addr == WITHDRAWAL_RECIPIENT {
                    withdrawal_balance = acc.map(|a| a.balance);
                }
                if addr == ZERO_WITHDRAWAL_ABSENT {
                    zero_withdrawal_account = Some(acc);
                }
            }
        });
    assert_eq!(stage, Stage::Bal);
    assert_eq!(out[32], 1);
    let slot0 = B256::ZERO;
    let mut slot1_bytes = [0u8; 32];
    slot1_bytes[31] = 1;
    let slot1 = B256(slot1_bytes);
    assert!(
        target_slots.contains(&(slot0, expected_oldest)),
        "slot 0 must hold age-256 ancestor hash"
    );
    assert!(
        target_slots.contains(&(slot1, expected_parent)),
        "slot 1 must hold parent block hash"
    );
    assert_eq!(
        withdrawal_balance,
        Some(U256::from_u64(10 * 1_000_000_000)),
        "non-zero withdrawal must credit recipient"
    );
    // EIP-4895 + EIP-161: zero-amount withdrawal to an absent account must not create an account.
    assert_eq!(zero_withdrawal_account, Some(None));
}

#[test]
fn amsterdam_end_to_end_valid_block_and_commitment_tampering() {
    let baseline = default_valid_block::<Amsterdam>();
    assert_default_block_semantics::<Amsterdam>(&baseline);
    assert!(!baseline.payload.block_access_list.is_empty());

    let tamper = |mutate: &dyn Fn(&mut Input), reseal: bool| -> ([u8; 43], Stage) {
        let mut v = baseline.clone();
        mutate(&mut v);
        if reseal {
            seal::<Amsterdam>(&mut v);
        }
        let (out, stage) = run_input::<Amsterdam>(&v);
        assert_ne!(out, SENTINEL);
        assert_eq!(out[32], 0, "tampered block must never validate true");
        assert_eq!(out[41..43], AMSTERDAM_SCHEMA_ID.to_le_bytes());
        (out, stage)
    };

    // Resealed post-execution commitment tampering: every check in `check_outputs` is enforced.
    assert_eq!(tamper(&|v| v.payload.gas_used += 1, true).1, Stage::GasUsed);
    assert_eq!(tamper(&|v| v.payload.gas_used -= 1, true).1, Stage::GasUsed);
    assert_eq!(
        tamper(&|v| v.payload.state_root[0] ^= 1, true).1,
        Stage::StateRoot
    );
    assert_eq!(
        tamper(&|v| v.payload.receipts_root[31] ^= 1, true).1,
        Stage::ReceiptsRoot
    );
    assert_eq!(
        tamper(&|v| v.payload.logs_bloom[0] ^= 1, true).1,
        Stage::Bloom
    );
    assert_eq!(
        tamper(&|v| v.payload.blob_gas_used = 131_072, true).1,
        Stage::BlobGasUsed
    );
    assert_eq!(
        tamper(&|v| v.requests.withdrawals.push([0x55; 76]), true).1,
        Stage::RequestsHash
    );
    assert_eq!(
        tamper(
            &|v| {
                let last = v.payload.block_access_list.len() - 1;
                v.payload.block_access_list[last] ^= 0x01;
            },
            true
        )
        .1,
        Stage::Bal
    );

    // Unsealed transactions/withdrawals mutation fails at BlockHash.
    assert_eq!(
        tamper(
            &|v| {
                v.payload.withdrawals.pop();
            },
            false
        )
        .1,
        Stage::BlockHash
    );
    assert_eq!(
        tamper(&|v| v.payload.transactions.clear(), false).1,
        Stage::BlockHash
    );

    // Cross-schema confusion (Amsterdam body under BPO2 schema id) returns SENTINEL.
    let swapped = [&BPO2_SCHEMA_ID.to_be_bytes()[..], &baseline.body()].concat();
    assert_eq!(
        stateless::run_with_stage(&swapped, &HostCrypto),
        (SENTINEL, Stage::Decode)
    );
}

#[test]
fn bpo2_end_to_end_valid_block_commitment_tampering_and_fork_isolation() {
    let baseline = default_valid_block::<Bpo2>();
    assert_default_block_semantics::<Bpo2>(&baseline);

    let tamper = |mutate: &dyn Fn(&mut Input), reseal: bool| -> Stage {
        let mut v = baseline.clone();
        mutate(&mut v);
        if reseal {
            seal::<Bpo2>(&mut v);
        }
        let (out, stage) = run_input::<Bpo2>(&v);
        assert_ne!(out, SENTINEL);
        assert_eq!(out[32], 0, "tampered BPO2 block must never validate true");
        assert_eq!(out[41..43], BPO2_SCHEMA_ID.to_le_bytes());
        stage
    };

    assert_eq!(tamper(&|v| v.payload.gas_used += 1, true), Stage::GasUsed);
    assert_eq!(
        tamper(&|v| v.payload.state_root[15] ^= 0x80, true),
        Stage::StateRoot
    );
    assert_eq!(
        tamper(&|v| v.payload.receipts_root[0] ^= 1, true),
        Stage::ReceiptsRoot
    );
    assert_eq!(
        tamper(&|v| v.payload.logs_bloom[255] ^= 1, true),
        Stage::Bloom
    );
    assert_eq!(
        tamper(&|v| v.payload.blob_gas_used = 131_072, true),
        Stage::BlobGasUsed
    );
    assert_eq!(
        tamper(&|v| v.requests.consolidations.push([0x11; 116]), true),
        Stage::RequestsHash
    );

    // Fork isolation: SLOTNUM (0x4b) followed by SSTORE(0, 1) succeeds in Amsterdam (writes slot 0),
    // but halts with InvalidOpcode in BPO2 (tx fails, burns gas_limit, does not write slot 0).
    let slotnum_code = vec![0x4b, 0x50, 0x60, 0x01, 0x5f, 0x55, 0x00];
    let (tx, sender) = signed_eip1559_tx(CHAIN_ID, 0, 500_000, TARGET_CONTRACT, &[]);
    let accounts = vec![
        PreAccount {
            address: sender,
            nonce: 0,
            balance: U256::from_u64(1_000_000_000_000_000),
            code: Vec::new(),
            storage: Vec::new(),
        },
        PreAccount {
            address: TARGET_CONTRACT,
            nonce: 1,
            balance: U256::ZERO,
            code: slotnum_code,
            storage: Vec::new(),
        },
    ];
    let amsterdam = build_valid_block::<Amsterdam>(accounts.clone(), vec![tx.clone()], vec![], 2);
    let bpo2 = build_valid_block::<Bpo2>(accounts, vec![tx], vec![], 2);
    // In BPO2, SLOTNUM raises InvalidOpcode, consumes the full tx gas limit (500_000), and never
    // writes slot 0; in Amsterdam, it succeeds, uses < 500_000 gas, and writes slot 0 = 1.
    assert_eq!(bpo2.payload.gas_used, 500_000);
    assert!(amsterdam.payload.gas_used < 500_000);
    let mut amsterdam_slots = Vec::new();
    let (out, stage) = stateless::run_with_diff(
        &encode_with_schema::<Amsterdam>(&amsterdam),
        &HostCrypto,
        |diff| {
            amsterdam_slots = diff.slots(&TARGET_CONTRACT).collect();
        },
    );
    assert_eq!((out[32], stage), (1, Stage::Bal));
    assert_eq!(amsterdam_slots, vec![(B256::ZERO, U256::ONE)]);

    let mut bpo2_slots = Vec::new();
    let (out, stage) =
        stateless::run_with_diff(&encode_with_schema::<Bpo2>(&bpo2), &HostCrypto, |diff| {
            bpo2_slots = diff.slots(&TARGET_CONTRACT).collect();
        });
    assert_eq!((out[32], stage), (1, Stage::Bal));
    assert!(bpo2_slots.is_empty());
}

#[test]
fn header_chain_and_blockhash_witness_soundness() {
    let baseline = default_valid_block::<Amsterdam>();

    // 1. Dropping the oldest ancestor header (255 left instead of 256): TARGET_CONTRACT executes
    //    BLOCKHASH(BLOCK_NUMBER - 256), which must fail closed with UnknownAncestor (Stage::Execution).
    let mut dropped_oldest = baseline.clone();
    dropped_oldest.headers.remove(0);
    let (out, stage) = run_input::<Amsterdam>(&dropped_oldest);
    assert_eq!(out[32], 0);
    assert_eq!(stage, Stage::Execution);

    // 2. Keeping only the parent header (1 header) also fails closed.
    let mut only_parent = baseline.clone();
    only_parent.headers = vec![baseline.headers.last().unwrap().clone()];
    let (out, stage) = run_input::<Amsterdam>(&only_parent);
    assert_eq!(out[32], 0);
    assert_eq!(stage, Stage::Execution);

    // 3. Swapping two middle ancestor headers breaks parent-hash continuity (Stage::Headers).
    let mut swapped = baseline.clone();
    swapped.headers.swap(10, 11);
    let (out, stage) = run_input::<Amsterdam>(&swapped);
    assert_eq!(out[32], 0);
    assert_eq!(stage, Stage::Headers);

    // 4. Duplicating the parent header breaks parent-hash continuity (Stage::Headers).
    let mut duplicated = baseline.clone();
    let last = duplicated.headers.last().unwrap().clone();
    duplicated.headers.pop();
    duplicated.headers.pop();
    duplicated.headers.push(last.clone());
    duplicated.headers.push(last);
    let (out, stage) = run_input::<Amsterdam>(&duplicated);
    assert_eq!(out[32], 0);
    assert_eq!(stage, Stage::Headers);

    // 5. Forging an alternative valid parent header (different hash from payload.parent_hash)
    //    fails at Stage::ParentHash.
    let mut forged_parent = baseline.clone();
    let alt = TestHeader::amsterdam()
        .set(common::NUMBER, int((BLOCK_NUMBER - 1) as u128))
        .set(common::GAS_LIMIT, int(GAS_LIMIT as u128))
        .set(common::GAS_USED, int((GAS_LIMIT / 2) as u128))
        .set(common::TIMESTAMP, int(1000))
        .set(common::BASE_FEE_PER_GAS, int(BASE_FEE as u128))
        .set(STATE_ROOT, EMPTY_TRIE_ROOT.0.to_vec());
    forged_parent.headers = chain(vec![alt]);
    let (out, stage) = run_input::<Amsterdam>(&forged_parent);
    assert_eq!(out[32], 0);
    assert_eq!(stage, Stage::ParentHash);

    // 6. Header validation rules on a resealed valid block.
    for (name, mutate) in [
        (
            "wrong block_number",
            (|v: &mut Input| v.payload.block_number += 1) as fn(&mut Input),
        ),
        ("non-increasing timestamp", |v: &mut Input| {
            v.payload.timestamp -= 12
        }),
        ("wrong base_fee_per_gas", |v: &mut Input| {
            v.payload.base_fee_per_gas = uint256_le((BASE_FEE + 1) as u128)
        }),
        ("wrong excess_blob_gas", |v: &mut Input| {
            v.payload.excess_blob_gas = 1
        }),
        ("gas_limit at upper bound", |v: &mut Input| {
            v.payload.gas_limit = GAS_LIMIT + GAS_LIMIT / 1024
        }),
    ] {
        let mut v = baseline.clone();
        mutate(&mut v);
        seal::<Amsterdam>(&mut v);
        let (out, stage) = run_input::<Amsterdam>(&v);
        assert_eq!(out[32], 0, "{name}");
        assert_eq!(stage, Stage::HeaderValidation, "{name}");
    }
}

#[test]
fn mpt_witness_and_code_authentication_soundness() {
    let baseline = default_valid_block::<Amsterdam>();

    // 1. Removing the state root node fails at Stage::StateRootLookup.
    let mut missing_root = baseline.clone();
    missing_root.state.pop();
    let (out, stage) = run_input::<Amsterdam>(&missing_root);
    assert_eq!(out[32], 0);
    assert_eq!(stage, Stage::StateRootLookup);

    // 2. Removing a non-root witness leaf on a read path fails closed at Stage::Execution
    //    (Placeholder encountered during account lookup).
    let mut missing_leaf = baseline.clone();
    assert!(missing_leaf.state.len() >= 2);
    missing_leaf.state.remove(0);
    let (out, stage) = run_input::<Amsterdam>(&missing_leaf);
    assert_eq!(out[32], 0);
    assert_eq!(stage, Stage::Execution);

    // 3. Non-canonical RLP witness root node: start from a valid 64-nibble secured root leaf
    //    (proven to decode cleanly), then mutate ONLY the 1-byte value encoding from canonical
    //    `0x05` to non-canonical `0x81 0x05` and verify `Stage::TrieDecode` rejects it.
    let mut path64 = vec![0x20];
    path64.extend([0xaa; 32]);
    let canonical_leaf = rlp_list(&[rlp_bytes(&path64), vec![0x05]]);
    let canonical_root = HostCrypto.keccak256(&canonical_leaf);
    let canonical_index = WitnessIndex::build(
        [canonical_leaf.as_slice()].into_iter(),
        core::iter::empty(),
        &HostCrypto,
    );
    assert!(
        WitnessState::new(canonical_index, canonical_root)
            .decode_state_trie()
            .is_ok(),
        "canonical 64-nibble secured root leaf must decode"
    );
    let non_canonical_leaf = rlp_list(&[rlp_bytes(&path64), vec![0x81, 0x05]]);
    let bad_root = HostCrypto.keccak256(&non_canonical_leaf);
    let mut non_canon_input = baseline.clone();
    let bad_parent = TestHeader::amsterdam()
        .set(common::NUMBER, int((BLOCK_NUMBER - 1) as u128))
        .set(common::GAS_LIMIT, int(GAS_LIMIT as u128))
        .set(common::GAS_USED, int((GAS_LIMIT / 2) as u128))
        .set(common::TIMESTAMP, int(1000))
        .set(common::BASE_FEE_PER_GAS, int(BASE_FEE as u128))
        .set(STATE_ROOT, bad_root.0.to_vec());
    non_canon_input.headers = chain(vec![bad_parent]);
    non_canon_input.payload.parent_hash = HostCrypto
        .keccak256(non_canon_input.headers.last().unwrap())
        .0;
    non_canon_input.state = vec![non_canonical_leaf];
    seal::<Amsterdam>(&mut non_canon_input);
    let (out, stage) = run_input::<Amsterdam>(&non_canon_input);
    assert_eq!(out[32], 0);
    assert_eq!(stage, Stage::TrieDecode);

    // 4. Removing TARGET_CONTRACT's bytecode from witness.codes fails closed at Stage::Execution.
    let target_code = blockhash_and_log_contract();
    let mut missing_code = baseline.clone();
    let before_len = missing_code.codes.len();
    missing_code.codes.retain(|c| c != &target_code);
    assert_eq!(missing_code.codes.len(), before_len - 1);
    let (out, stage) = run_input::<Amsterdam>(&missing_code);
    assert_eq!(out[32], 0);
    assert_eq!(stage, Stage::Execution);

    // 5. Mutating 1 byte of TARGET_CONTRACT's bytecode in witness.codes breaks code_hash binding.
    let mut tampered_code = baseline.clone();
    let pos = tampered_code
        .codes
        .iter()
        .position(|c| c == &target_code)
        .expect("target code present");
    tampered_code.codes[pos][0] ^= 0x01;
    let (out, stage) = run_input::<Amsterdam>(&tampered_code);
    assert_eq!(out[32], 0);
    assert_eq!(stage, Stage::Execution);
}

#[test]
fn system_contract_and_eip6110_deposit_soundness() {
    // 1. Valid EIP-6110 DepositEvent emitted by DEPOSIT_CONTRACT_ADDRESS validates end-to-end.
    let (deposit_data, expected_deposit) = deposit_event_data(0x2a);
    let (tx, sender) = signed_eip1559_tx(
        CHAIN_ID,
        0,
        200_000,
        requests::DEPOSIT_CONTRACT_ADDRESS,
        &deposit_data,
    );
    let accounts = vec![
        PreAccount {
            address: sender,
            nonce: 0,
            balance: U256::from_u64(1_000_000_000_000_000),
            code: Vec::new(),
            storage: Vec::new(),
        },
        PreAccount {
            address: requests::DEPOSIT_CONTRACT_ADDRESS,
            nonce: 1,
            balance: U256::ZERO,
            code: emit_deposit_log_contract(),
            storage: Vec::new(),
        },
    ];
    let valid_deposit_block =
        build_valid_block::<Amsterdam>(accounts.clone(), vec![tx], vec![expected_deposit], 2);

    // Flipping 1 bit in the payload's deposit request (resealed) fails at Stage::RequestsHash.
    let mut bad_deposit_req = valid_deposit_block.clone();
    bad_deposit_req.requests.deposits[0][0] ^= 0x01;
    seal::<Amsterdam>(&mut bad_deposit_req);
    let (out, stage) = run_input::<Amsterdam>(&bad_deposit_req);
    assert_eq!(out[32], 0);
    assert_eq!(stage, Stage::RequestsHash);

    // 2. Malformed EIP-6110 DepositEvent: flip ONLY byte 0 of the valid deposit_data from 0x00 to
    //    0x01 (non-zero upper byte in ABI offset word 0, low 8 bytes still 160), using the exact
    //    same 2-header layout as the valid control above; must fail closed at Stage::Execution.
    let mut malformed_data = deposit_data;
    malformed_data[0] = 0x01;
    let (bad_tx, bad_sender) = signed_eip1559_tx(
        CHAIN_ID,
        0,
        200_000,
        requests::DEPOSIT_CONTRACT_ADDRESS,
        &malformed_data,
    );
    let mut bad_accounts = system_contracts::<Amsterdam>();
    bad_accounts.push(PreAccount {
        address: bad_sender,
        nonce: 0,
        balance: U256::from_u64(1_000_000_000_000_000),
        code: Vec::new(),
        storage: Vec::new(),
    });
    bad_accounts.push(PreAccount {
        address: requests::DEPOSIT_CONTRACT_ADDRESS,
        nonce: 1,
        balance: U256::ZERO,
        code: emit_deposit_log_contract(),
        storage: Vec::new(),
    });
    let (root, state_nodes, codes) = build_pre_state(&bad_accounts);
    let mut bad_block = valid_deposit_block.clone();
    let bad_headers = chain(vec![
        TestHeader::amsterdam()
            .set(common::NUMBER, int((BLOCK_NUMBER - 2) as u128))
            .set(common::GAS_LIMIT, int(GAS_LIMIT as u128))
            .set(common::GAS_USED, int((GAS_LIMIT / 2) as u128))
            .set(common::TIMESTAMP, int(1000))
            .set(common::BASE_FEE_PER_GAS, int(BASE_FEE as u128)),
        TestHeader::amsterdam()
            .set(common::NUMBER, int((BLOCK_NUMBER - 1) as u128))
            .set(common::GAS_LIMIT, int(GAS_LIMIT as u128))
            .set(common::GAS_USED, int((GAS_LIMIT / 2) as u128))
            .set(common::TIMESTAMP, int(1012))
            .set(common::BASE_FEE_PER_GAS, int(BASE_FEE as u128))
            .set(STATE_ROOT, root.0.to_vec()),
    ]);
    bad_block.payload.parent_hash = HostCrypto.keccak256(bad_headers.last().unwrap()).0;
    bad_block.headers = bad_headers;
    bad_block.payload.transactions = vec![bad_tx];
    bad_block.state = state_nodes;
    bad_block.codes = codes;
    seal::<Amsterdam>(&mut bad_block);
    let (out, stage) = run_input::<Amsterdam>(&bad_block);
    assert_eq!(out[32], 0);
    assert_eq!(stage, Stage::Execution);

    // 3. Missing or reverting checked request system contract (EIP-7002 / EIP-7251): start from a
    //    verified valid empty-tx baseline (`output[32] == 1`) and mutate ONLY the targeted system
    //    contract in pre-state (rebuilding only pre-state root, parent header, and block hash).
    let empty_tx_baseline = build_valid_block::<Amsterdam>(Vec::new(), Vec::new(), Vec::new(), 2);
    for (name, break_contract) in [
        (
            "empty EIP-7002 contract",
            (|accs: &mut Vec<PreAccount>| {
                accs.retain(|a| a.address != execution::WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS);
            }) as fn(&mut Vec<PreAccount>),
        ),
        (
            "reverting EIP-7251 contract",
            |accs: &mut Vec<PreAccount>| {
                let entry = accs
                    .iter_mut()
                    .find(|a| a.address == execution::CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS)
                    .unwrap();
                entry.code = vec![0x5f, 0x5f, 0xfd]; // PUSH0 PUSH0 REVERT
            },
        ),
    ] {
        let mut sys = system_contracts::<Amsterdam>();
        break_contract(&mut sys);
        let (root, state_nodes, codes) = build_pre_state(&sys);
        let mut v = empty_tx_baseline.clone();
        let headers = chain(vec![
            TestHeader::amsterdam()
                .set(common::NUMBER, int((BLOCK_NUMBER - 2) as u128))
                .set(common::GAS_LIMIT, int(GAS_LIMIT as u128))
                .set(common::GAS_USED, int((GAS_LIMIT / 2) as u128))
                .set(common::TIMESTAMP, int(1000))
                .set(common::BASE_FEE_PER_GAS, int(BASE_FEE as u128)),
            TestHeader::amsterdam()
                .set(common::NUMBER, int((BLOCK_NUMBER - 1) as u128))
                .set(common::GAS_LIMIT, int(GAS_LIMIT as u128))
                .set(common::GAS_USED, int((GAS_LIMIT / 2) as u128))
                .set(common::TIMESTAMP, int(1012))
                .set(common::BASE_FEE_PER_GAS, int(BASE_FEE as u128))
                .set(STATE_ROOT, root.0.to_vec()),
        ]);
        v.payload.parent_hash = HostCrypto.keccak256(headers.last().unwrap()).0;
        v.headers = headers;
        v.state = state_nodes;
        v.codes = codes;
        seal::<Amsterdam>(&mut v);
        let (out, stage) = run_input::<Amsterdam>(&v);
        assert_eq!(out[32], 0, "{name}");
        assert_eq!(stage, Stage::Execution, "{name}");
    }
}
