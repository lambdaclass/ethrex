#![forbid(unsafe_code)]

//! Production equivalence oracle: Optimized Pipeline (`add_block_pipeline` /
//! `add_block_pipeline_bal` + in-block warmer + streaming merkleizer +
//! `FlatStateCache` under the active interpreter build) ≡ Cold Naive Serial
//! (`add_block`), across multi-tx blocks `N` and `N+1` and live 1-block /
//! multi-block / RocksDB reorgs.
//!
//! Note: `Blockchain::default_with_store` keeps mempool prewarming disabled,
//! and the deterministic corpus exercises small-block execution below
//! the 32-slot storage-sharding promotion threshold (mempool prewarm handoff,
//! threshold-crossing sharding stress, and separate TCO vs non-TCO release
//! binary comparisons are tracked under `P0.B1`).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::flat_state_cache::FlatStateCacheBudget;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_common::types::block_access_list::BlockAccessList;
use ethrex_common::types::{
    AccountInfo, AccountState, Block, BlockBody, BlockHeader, DEFAULT_BUILDER_GAS_CEIL,
    EIP1559Transaction, ELASTICITY_MULTIPLIER, Fork, Genesis, GenesisAccount, Receipt, Transaction,
    TxKind, compute_receipts_root_and_logs_bloom, compute_transactions_root,
};
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::api::tables::{BODIES, HEADERS};
use ethrex_storage::{EngineType, Store};
use ethrex_trie::Trie;
use secp256k1::{Message, SECP256K1, SecretKey};

pub const STORAGE_RW_ADDR: Address = Address::repeat_byte(0x11);
pub const NESTED_CALLER_ADDR: Address = Address::repeat_byte(0x22);
pub const TRANSIENT_BOX_ADDR: Address = Address::repeat_byte(0x33);
pub const CREATE_DESTRUCT_ADDR: Address = Address::repeat_byte(0x44);
pub const PREEXISTING_DESTRUCT_ADDR: Address = Address::repeat_byte(0x55);
pub const SWEEP_BENEFICIARY: Address = Address::repeat_byte(0x66);
pub const FEE_RECIPIENT: Address = Address::repeat_byte(0xfe);

/// Derive the deterministic Ethereum `CREATE` address for `(sender, nonce)`.
pub fn derive_create_address(sender: Address, nonce: u64) -> Address {
    let mut rlp_buf = Vec::with_capacity(32);
    (sender, nonce).encode(&mut rlp_buf);
    let hash = ethrex_common::utils::keccak(&rlp_buf);
    Address::from_slice(&hash.as_bytes()[12..])
}

/// Deterministic test signer derived from a fixed 32-byte seed.
#[derive(Clone)]
pub struct TestAccount {
    pub secret_key: SecretKey,
    pub address: Address,
}

impl TestAccount {
    pub fn from_seed_byte(seed: u8) -> Self {
        let mut raw = [0u8; 32];
        raw[31] = seed;
        raw[0] = 0x42;
        let secret_key =
            SecretKey::from_slice(&raw).unwrap_or_else(|e| panic!("valid fixed test key: {e}"));
        let pubkey = secret_key.public_key(SECP256K1).serialize_uncompressed();
        let hash = ethrex_common::utils::keccak(&pubkey[1..]);
        let address = Address::from_slice(&hash.as_bytes()[12..]);
        Self {
            secret_key,
            address,
        }
    }

    pub fn sign_eip1559(
        &self,
        chain_id: u64,
        nonce: u64,
        to: Address,
        value: U256,
        data: Vec<u8>,
        gas_limit: u64,
    ) -> Transaction {
        let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: U256::from(2_000_000_000u64),
            max_fee_per_gas: U256::from(100_000_000_000u64),
            gas_limit,
            to: TxKind::Call(to),
            value,
            data: Bytes::from(data),
            access_list: Vec::new(),
            ..Default::default()
        });
        let (payload, _) = tx
            .signing_payload()
            .unwrap_or_else(|e| panic!("signing_payload error: {e}"))
            .unwrap_or_else(|| panic!("EIP-1559 tx must have signing payload"));
        let digest = ethrex_common::utils::keccak(&payload).0;
        let msg = Message::from_digest(digest);
        let (rec_id, sig) = SECP256K1
            .sign_ecdsa_recoverable(&msg, &self.secret_key)
            .serialize_compact();
        if let Transaction::EIP1559Transaction(inner) = &mut tx {
            inner.signature_r = U256::from_big_endian(&sig[..32]);
            inner.signature_s = U256::from_big_endian(&sig[32..]);
            inner.signature_y_parity = U256::from(u8::from(i32::from(rec_id) != 0));
        }
        tx
    }
}

/// Minimal label-resolving EVM assembler so contract bytecode has zero manual jump offsets.
struct EvmAsm {
    code: Vec<u8>,
    patches: Vec<(usize, &'static str)>,
    labels: BTreeMap<&'static str, usize>,
}

impl EvmAsm {
    fn new() -> Self {
        Self {
            code: Vec::new(),
            patches: Vec::new(),
            labels: BTreeMap::new(),
        }
    }

    fn op(&mut self, byte: u8) -> &mut Self {
        self.code.push(byte);
        self
    }

    fn push1(&mut self, v: u8) -> &mut Self {
        self.code.push(0x60);
        self.code.push(v);
        self
    }

    fn push3(&mut self, v: u32) -> &mut Self {
        self.code.push(0x62);
        let b = v.to_be_bytes();
        self.code.extend_from_slice(&b[1..4]);
        self
    }

    fn push22(&mut self, bytes: &[u8; 22]) -> &mut Self {
        self.code.push(0x75); // PUSH22
        self.code.extend_from_slice(bytes);
        self
    }

    fn push_label(&mut self, label: &'static str) -> &mut Self {
        self.code.push(0x61); // PUSH2
        let patch_at = self.code.len();
        self.code.extend_from_slice(&[0x00, 0x00]);
        self.patches.push((patch_at, label));
        self
    }

    fn label(&mut self, name: &'static str) -> &mut Self {
        let pc = self.code.len();
        self.labels.insert(name, pc);
        self.code.push(0x5B); // JUMPDEST
        self
    }

    fn finish(mut self) -> Bytes {
        for (pos, name) in self.patches {
            let target = *self
                .labels
                .get(name)
                .unwrap_or_else(|| panic!("undefined EVM label `{name}`"));
            let target_u16 =
                u16::try_from(target).unwrap_or_else(|e| panic!("EVM label offset overflow: {e}"));
            let bytes = target_u16.to_be_bytes();
            self.code[pos] = bytes[0];
            self.code[pos + 1] = bytes[1];
        }
        Bytes::from(self.code)
    }
}

/// Contract A (`STORAGE_RW`):
/// - calldata[0..32]  = op (0 = SSTORE + LOG1, 1 = SLOAD + ADD + SSTORE, 2 = SSTORE + REVERT)
/// - calldata[32..64] = slot
/// - calldata[64..96] = value
pub fn storage_rw_code() -> Bytes {
    let mut a = EvmAsm::new();
    a.push1(0x00).op(0x35); // [op]
    a.op(0x80).op(0x15).push_label("write").op(0x57);
    a.op(0x80).push1(0x01).op(0x14).push_label("add").op(0x57);
    // default (op == 2): SSTORE(slot, val) then REVERT(0, 0)
    a.op(0x50);
    a.push1(0x40).op(0x35);
    a.push1(0x20).op(0x35);
    a.op(0x55);
    a.push1(0x00).push1(0x00).op(0xFD);

    // write: mem[0..32] = val; SSTORE(slot, val); LOG1(0, 32, slot); STOP
    a.label("write").op(0x50);
    a.push1(0x40).op(0x35).push1(0x00).op(0x52);
    a.push1(0x40).op(0x35).push1(0x20).op(0x35).op(0x55);
    a.push1(0x20).op(0x35).push1(0x20).push1(0x00).op(0xA1);
    a.op(0x00);

    // add: SSTORE(slot, SLOAD(slot) + val); STOP
    a.label("add").op(0x50);
    a.push1(0x40).op(0x35);
    a.push1(0x20).op(0x35).op(0x54);
    a.op(0x01);
    a.push1(0x20).op(0x35).op(0x55);
    a.op(0x00);
    a.finish()
}

/// Contract B (`NESTED_CALLER`):
/// - Increments storage[0]
/// - Copies calldata[32..128] and CALLs address(calldata[0..32]) with 500,000 gas
/// - Stores CALL success flag (0 or 1) in storage[1]
pub fn nested_caller_code() -> Bytes {
    let mut a = EvmAsm::new();
    a.push1(0x00)
        .op(0x54)
        .push1(0x01)
        .op(0x01)
        .push1(0x00)
        .op(0x55);
    a.push1(0x60).push1(0x20).push1(0x00).op(0x37);
    a.push1(0x00)
        .push1(0x00)
        .push1(0x60)
        .push1(0x00)
        .push1(0x00)
        .push1(0x00)
        .op(0x35)
        .push3(500_000)
        .op(0xF1);
    a.push1(0x01).op(0x55);
    a.op(0x00);
    a.finish()
}

/// Contract C (`TRANSIENT_BOX`, EIP-1153):
/// - storage[0] = TLOAD(0) (must be 0 at tx entry — verifies cross-tx reset)
/// - TSTORE(0, calldata[0..32])
/// - storage[1] = TLOAD(0) (must equal calldata[0..32])
pub fn transient_box_code() -> Bytes {
    let mut a = EvmAsm::new();
    a.push1(0x00).op(0x5C).push1(0x00).op(0x55);
    a.push1(0x00).op(0x35).push1(0x00).op(0x5D);
    a.push1(0x00).op(0x5C).push1(0x01).op(0x55);
    a.op(0x00);
    a.finish()
}

/// 22-byte bytecode: `PUSH20 SWEEP_BENEFICIARY; SELFDESTRUCT`.
pub fn sweep_selfdestruct_bytecode() -> [u8; 22] {
    let mut code = [0u8; 22];
    code[0] = 0x73; // PUSH20
    code[1..21].copy_from_slice(SWEEP_BENEFICIARY.as_bytes());
    code[21] = 0xFF; // SELFDESTRUCT
    code
}

/// Contract D (`CREATE_AND_SELFDESTRUCT`, EIP-6780 same-tx create + destroy):
/// - Deploys initcode `PUSH20 SWEEP_BENEFICIARY; SELFDESTRUCT` (22 bytes) forwarding msg.value
/// - Records created contract address in storage[0]
pub fn create_and_selfdestruct_code() -> Bytes {
    let initcode = sweep_selfdestruct_bytecode();
    let mut a = EvmAsm::new();
    // PUSH22 initcode; PUSH1 0; MSTORE -> places 22 bytes at mem[10..32]
    a.push22(&initcode).push1(0x00).op(0x52);
    a.push1(22) // size = 22
        .push1(10) // offset = 10
        .op(0x34) // CALLVALUE
        .op(0xF0); // CREATE -> [addr]
    a.push1(0x00).op(0x55); // storage[0] = addr
    a.op(0x00); // STOP
    a.finish()
}

/// Contract E (`PREEXISTING_DESTRUCT`, EIP-6780 pre-existing contract):
/// - `PUSH20 SWEEP_BENEFICIARY; SELFDESTRUCT`: sweeps pre-existing 1,000 wei to
///   `SWEEP_BENEFICIARY` while preserving its code under EIP-6780.
pub fn preexisting_destruct_code() -> Bytes {
    Bytes::copy_from_slice(&sweep_selfdestruct_bytecode())
}

pub fn encode_storage_rw_call(op: u64, slot: u64, val: u64) -> Vec<u8> {
    let mut out = vec![0u8; 96];
    out[0..32].copy_from_slice(&U256::from(op).to_big_endian());
    out[32..64].copy_from_slice(&U256::from(slot).to_big_endian());
    out[64..96].copy_from_slice(&U256::from(val).to_big_endian());
    out
}

pub fn encode_nested_call(target: Address, inner_calldata: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; 32 + inner_calldata.len()];
    out[12..32].copy_from_slice(target.as_bytes());
    out[32..].copy_from_slice(inner_calldata);
    out
}

pub fn encode_u256(val: u64) -> Vec<u8> {
    U256::from(val).to_big_endian().to_vec()
}

/// Load a repository genesis fixture and inject our deterministic test accounts and contracts.
pub fn build_test_genesis(fixture_rel_path: &str, accounts: &[TestAccount]) -> Genesis {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or_else(|| panic!("expected soundness/parallel_equiv under repo root"));
    let genesis_path = repo_root.join(fixture_rel_path);
    let mut genesis = Genesis::try_from(genesis_path.as_path())
        .unwrap_or_else(|e| panic!("failed to load genesis {}: {e}", genesis_path.display()));

    let rich_balance = U256::from(1_000_000_000_000_000_000_000u128);
    for acc in accounts {
        genesis.alloc.insert(
            acc.address,
            GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: rich_balance,
                nonce: 0,
            },
        );
    }

    genesis.alloc.insert(
        STORAGE_RW_ADDR,
        GenesisAccount {
            code: storage_rw_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis.alloc.insert(
        NESTED_CALLER_ADDR,
        GenesisAccount {
            code: nested_caller_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis.alloc.insert(
        TRANSIENT_BOX_ADDR,
        GenesisAccount {
            code: transient_box_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis.alloc.insert(
        CREATE_DESTRUCT_ADDR,
        GenesisAccount {
            code: create_and_selfdestruct_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis.alloc.insert(
        PREEXISTING_DESTRUCT_ADDR,
        GenesisAccount {
            code: preexisting_destruct_code(),
            storage: BTreeMap::new(),
            balance: U256::from(1_000u64),
            nonce: 1,
        },
    );

    genesis
}

/// Construct deterministic signed Block N and Block N+1 payloads exercising:
/// value transfers, coinbase fees, cross-tx SSTORE/SLOAD conflicts, top-level
/// revert, nested CALL success & nested CALL revert rollback, EIP-1153
/// TSTORE/TLOAD cross-tx isolation, EIP-6780 same-tx CREATE+SELFDESTRUCT and
/// pre-existing SELFDESTRUCT, plus Block N+1 reads/mutations of Block N state.
pub async fn build_two_block_corpus(
    genesis: Genesis,
    accounts: &[TestAccount; 3],
    slot_numbers: (Option<u64>, Option<u64>),
) -> (
    (Block, Option<BlockAccessList>),
    (Block, Option<BlockAccessList>),
) {
    let mut store = Store::new("builder.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("failed to create builder store: {e}"));
    store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("failed to init builder genesis: {e}"));
    let chain_id = store.get_chain_config().chain_id;
    let blockchain = Blockchain::default_with_store(store.clone());
    let genesis_header = store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis header: {e}"))
        .unwrap_or_else(|| panic!("genesis header missing"));

    let [s0, s1, s2] = accounts;

    // --- Block N (10 transactions) ---
    let block_n_txs = vec![
        s0.sign_eip1559(
            chain_id,
            0,
            s1.address,
            U256::from(1_000_000u64),
            vec![],
            50_000,
        ),
        s0.sign_eip1559(
            chain_id,
            1,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 7, 0x11),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 7, 0x22),
            500_000,
        ),
        s2.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(2, 7, 0xdead),
            500_000,
        ),
        s0.sign_eip1559(
            chain_id,
            2,
            NESTED_CALLER_ADDR,
            U256::zero(),
            encode_nested_call(STORAGE_RW_ADDR, &encode_storage_rw_call(0, 8, 0x55)),
            1_000_000,
        ),
        s1.sign_eip1559(
            chain_id,
            1,
            NESTED_CALLER_ADDR,
            U256::zero(),
            encode_nested_call(STORAGE_RW_ADDR, &encode_storage_rw_call(2, 8, 0x99)),
            1_000_000,
        ),
        s2.sign_eip1559(
            chain_id,
            1,
            TRANSIENT_BOX_ADDR,
            U256::zero(),
            encode_u256(0xaaaa),
            500_000,
        ),
        s0.sign_eip1559(
            chain_id,
            3,
            TRANSIENT_BOX_ADDR,
            U256::zero(),
            encode_u256(0xbbbb),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            2,
            CREATE_DESTRUCT_ADDR,
            U256::from(500u64),
            vec![],
            1_000_000,
        ),
        s2.sign_eip1559(
            chain_id,
            2,
            PREEXISTING_DESTRUCT_ADDR,
            U256::zero(),
            vec![],
            500_000,
        ),
    ];

    let args_n = BuildPayloadArgs {
        parent: genesis_header.hash(),
        timestamp: genesis_header.timestamp + 12,
        fee_recipient: FEE_RECIPIENT,
        random: H256::repeat_byte(0x01),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::repeat_byte(0x11)),
        slot_number: slot_numbers.0,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let template_n = create_payload(&args_n, &store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload N failed: {e}"));
    let built_n = blockchain
        .build_payload_with_transactions(template_n, block_n_txs)
        .unwrap_or_else(|e| panic!("build_payload_with_transactions N failed: {e}"));
    let block_n = built_n.payload;
    let bal_n = built_n.block_access_list;

    blockchain
        .add_block(block_n.clone())
        .unwrap_or_else(|e| panic!("builder add_block N failed: {e}"));

    // --- Block N+1 (reads & mutates state written by Block N!) ---
    let block_n1_txs = vec![
        s0.sign_eip1559(
            chain_id,
            4,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(1, 7, 0x10),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            3,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 8, 0x00),
            500_000,
        ),
        s2.sign_eip1559(
            chain_id,
            3,
            NESTED_CALLER_ADDR,
            U256::zero(),
            encode_nested_call(STORAGE_RW_ADDR, &encode_storage_rw_call(1, 7, 0x01)),
            1_000_000,
        ),
        s0.sign_eip1559(
            chain_id,
            5,
            TRANSIENT_BOX_ADDR,
            U256::zero(),
            encode_u256(0xcccc),
            500_000,
        ),
        s1.sign_eip1559(
            chain_id,
            4,
            s2.address,
            U256::from(2_000_000u64),
            vec![],
            100_000,
        ),
    ];

    let args_n1 = BuildPayloadArgs {
        parent: block_n.hash(),
        timestamp: block_n.header.timestamp + 12,
        fee_recipient: FEE_RECIPIENT,
        random: H256::repeat_byte(0x02),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::repeat_byte(0x22)),
        slot_number: slot_numbers.1,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let template_n1 = create_payload(&args_n1, &store, Bytes::new())
        .unwrap_or_else(|e| panic!("create_payload N+1 failed: {e}"));
    let built_n1 = blockchain
        .build_payload_with_transactions(template_n1, block_n1_txs)
        .unwrap_or_else(|e| panic!("build_payload_with_transactions N+1 failed: {e}"));

    (
        (block_n, bal_n),
        (built_n1.payload, built_n1.block_access_list),
    )
}

/// One enumerated account leaf and all of its storage trie leaves `(hashed_slot, value)`.
pub type StateLeafEntry = (H256, AccountState, Vec<(H256, U256)>);

/// Core leaf-by-leaf MPT reconstruction helper that takes ONLY enumerated
/// `(hashed_address, account_state, storage_leaves)` entries (never receiving an
/// expected `state_root` argument, so circular hash reuse is structurally impossible).
///
/// Rebuilds every account's storage trie from scratch, checks it against
/// `account_state.storage_root`, and rebuilds the full state trie from scratch.
pub fn reconstruct_state_root_from_leaves<I>(entries: I) -> Result<(H256, usize, usize), String>
where
    I: IntoIterator<Item = StateLeafEntry>,
{
    let mut fresh_state_trie = Trie::new_temp();
    let mut account_count = 0usize;
    let mut storage_slot_count = 0usize;

    for (hashed_address, account_state, storage_leaves) in entries {
        account_count += 1;
        let mut fresh_storage_trie = Trie::new_temp();
        for (hashed_slot, val) in storage_leaves {
            storage_slot_count += 1;
            fresh_storage_trie
                .insert(hashed_slot.as_bytes().to_vec(), val.encode_to_vec())
                .map_err(|e| format!("insert reconstructed storage leaf: {e}"))?;
        }
        let recomputed_storage_root = fresh_storage_trie.hash_no_commit(&NativeCrypto);
        if recomputed_storage_root != account_state.storage_root {
            return Err(format!(
                "INDEPENDENT MPT MISMATCH: reconstructed storage root ({recomputed_storage_root:#x}) for hashed_account {hashed_address:#x} != persisted storage_root ({:#x})",
                account_state.storage_root
            ));
        }
        let reconstructed_acct = AccountState {
            nonce: account_state.nonce,
            balance: account_state.balance,
            storage_root: recomputed_storage_root,
            code_hash: account_state.code_hash,
        };
        fresh_state_trie
            .insert(
                hashed_address.as_bytes().to_vec(),
                reconstructed_acct.encode_to_vec(),
            )
            .map_err(|e| format!("insert reconstructed account leaf: {e}"))?;
    }

    if account_count == 0 {
        return Err("reconstructed state trie must contain at least one account leaf".to_string());
    }
    let recomputed_state_root = fresh_state_trie.hash_no_commit(&NativeCrypto);
    Ok((recomputed_state_root, account_count, storage_slot_count))
}

/// Enumerate every `(hashed_address, account_state, storage_leaves)` from `store`
/// at `state_root` so both `independently_reconstruct_state_root` and negative
/// leaf-corruption tests exercise the exact same reconstruction pipeline.
pub fn collect_state_leaves(store: &Store, state_root: H256) -> Vec<StateLeafEntry> {
    let mut entries = Vec::new();
    for (hashed_address, account_state) in store
        .iter_accounts(state_root)
        .unwrap_or_else(|e| panic!("iter_accounts({state_root:#x}) failed: {e}"))
    {
        let mut storage_leaves = Vec::new();
        if let Some(slot_iter) = store
            .iter_storage(state_root, hashed_address)
            .unwrap_or_else(|e| panic!("iter_storage({hashed_address:#x}) failed: {e}"))
        {
            for (hashed_slot, val) in slot_iter {
                storage_leaves.push((hashed_slot, val));
            }
        }
        entries.push((hashed_address, account_state, storage_leaves));
    }
    entries
}

/// Independently walk EVERY account leaf AND every account's storage trie
/// leaves from `store`, rebuild brand-new in-memory `Trie::new_temp()` storage
/// tries and state trie from scratch via `reconstruct_state_root_from_leaves`
/// (NEVER reusing cached `NodeRef::Hash`!), and return
/// `(reconstructed_state_root, account_leaf_count, storage_leaf_count)`.
pub fn independently_reconstruct_state_root(
    store: &Store,
    state_root: H256,
) -> (H256, usize, usize) {
    let entries = collect_state_leaves(store, state_root);
    reconstruct_state_root_from_leaves(entries).unwrap_or_else(|e| {
        panic!("independent MPT reconstruction failed for {state_root:#x}: {e}")
    })
}

/// Independent post-block snapshot derived STRICTLY from what `store` persisted:
/// - full persisted header structural equality against expected `header`,
/// - full leaf-by-leaf reconstructed MPT `state_root` (account & storage tries),
/// - recomputed `transactions_root`, `receipts_root`, and `logs_bloom`,
/// - decoded & strict-order-validated `BlockAccessList` (compared WITHOUT canonical re-sorting!),
/// - watched account & storage reads.
#[derive(Debug, PartialEq)]
pub struct PostBlockSnapshot {
    pub persisted_state_root: H256,
    pub trie_account_leaf_count: usize,
    pub trie_storage_leaf_count: usize,
    pub computed_receipts_root: H256,
    pub computed_logs_bloom: ethrex_common::Bloom,
    pub cumulative_receipt_gas: u64,
    pub persisted_bal: Option<BlockAccessList>,
    pub receipts: Vec<Receipt>,
    pub accounts: BTreeMap<Address, Option<AccountInfo>>,
    pub storage: BTreeMap<(Address, H256), Option<U256>>,
}

/// Capture independent commitments, raw backend-persisted header & body fidelity
/// (bypassing `latest_block_header`, `block_data_buffer`, and `recent_headers` caches!),
/// full leaf-reconstructed MPT root, receipts, optional persisted BAL (order-validated
/// without canonicalizing re-encode), and post-block account/storage reads from `store`.
pub fn snapshot_post_block(
    store: &Store,
    block: &Block,
    watched_accounts: &[Address],
    watched_slots: &[(Address, u64)],
) -> PostBlockSnapshot {
    snapshot_with_key_source(store, block, watched_accounts, watched_slots, store)
}

/// The serial oracle supplies only the key set. Read every value from the tested
/// backend and rebuild the root, so extra or missing leaves change the result.
pub fn snapshot_with_key_source(
    store: &Store,
    block: &Block,
    watched_accounts: &[Address],
    watched_slots: &[(Address, u64)],
    keys: &Store,
) -> PostBlockSnapshot {
    let header = &block.header;
    let block_hash = header.hash();
    let hash_key = block_hash.encode_to_vec();

    // Direct backend reads bypass in-memory header/buffer/recent_headers caches!
    let raw_header = store
        .read(HEADERS, hash_key.clone())
        .unwrap_or_else(|e| panic!("backend read HEADERS {block_hash:#x}: {e}"))
        .unwrap_or_else(|| panic!("backend HEADERS row missing for {block_hash:#x}"));
    assert_eq!(
        ethrex_common::utils::keccak(&raw_header),
        block_hash,
        "raw backend HEADERS RLP hash disagreed with expected block hash for block {}",
        header.number
    );
    let stored_header = BlockHeader::decode(&raw_header)
        .unwrap_or_else(|e| panic!("decode backend header {block_hash:#x}: {e}"));
    assert_eq!(
        stored_header, *header,
        "backend-persisted BlockHeader diverged structurally from expected header for block {}",
        header.number
    );

    let raw_body = store
        .read(BODIES, hash_key)
        .unwrap_or_else(|e| panic!("backend read BODIES {block_hash:#x}: {e}"))
        .unwrap_or_else(|| panic!("backend BODIES row missing for {block_hash:#x}"));
    let stored_body = BlockBody::decode(&raw_body)
        .unwrap_or_else(|e| panic!("decode backend body {block_hash:#x}: {e}"));
    assert_eq!(
        stored_body, block.body,
        "backend-persisted BlockBody (incl. withdrawals/ommers) diverged from expected body for block {}",
        header.number
    );
    let computed_txs_root = compute_transactions_root(&stored_body.transactions, &NativeCrypto);
    assert_eq!(
        computed_txs_root, stored_header.transactions_root,
        "recomputed transactions_root disagreed with stored header for block {}",
        header.number
    );

    // Independently walk EVERY account and storage leaf from the store and rebuild
    // fresh in-memory MPTs from scratch directly via `reconstruct_state_root_from_leaves`
    // (ZERO circular NodeRef::Hash reuse and ZERO intermediate wrapper indirection!).
    let mut leaves = collect_state_leaves(keys, stored_header.state_root);
    if store.is_inline_merkle_v2() {
        let reader = store
            .open_inline_merkle_v2_proof_reader(stored_header.state_root)
            .expect("open proof reader")
            .expect("native proofs unavailable");
        for (address, account, slots) in &mut leaves {
            let hashes: Vec<_> = slots.iter().map(|s| s.0).collect();
            let proof = reader
                .prove_hashed(*address, &hashes)
                .expect("read account and slot proof");
            *account = proof.account.expect("missing reference account");
            *slots = proof
                .storage_proofs
                .into_iter()
                .map(|(k, v, _)| (k, v))
                .collect();
        }
    }
    let (persisted_state_root, trie_account_leaf_count, trie_storage_leaf_count) =
        reconstruct_state_root_from_leaves(leaves).unwrap_or_else(|e| {
            panic!(
                "independent MPT reconstruction failed for block {}: {e}",
                header.number
            )
        });
    assert_eq!(
        persisted_state_root, stored_header.state_root,
        "leaf-reconstructed MPT root disagreed with stored header state_root for block {}",
        header.number
    );

    // Independently recompute receipts_root, logs_bloom, and cumulative gas from stored receipts!
    let receipts = store
        .get_receipts_for_block_sync(&block_hash)
        .unwrap_or_else(|e| panic!("read receipts for {block_hash:#x}: {e}"));
    assert_eq!(
        receipts.len(),
        stored_body.transactions.len(),
        "stored receipt count disagreed with stored body tx count for block {}",
        header.number
    );
    let (computed_receipts_root, computed_logs_bloom) =
        compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto);
    assert_eq!(
        computed_receipts_root, stored_header.receipts_root,
        "recomputed receipts_root disagreed with stored header for block {}",
        header.number
    );
    assert_eq!(
        computed_logs_bloom, stored_header.logs_bloom,
        "recomputed logs_bloom disagreed with stored header for block {}",
        header.number
    );
    let cumulative_receipt_gas = receipts.last().map_or(0, |r| r.cumulative_gas_used);

    // Read back persisted BAL strictly from this store and validate strict ordering
    // BEFORE any canonicalizing `encode_to_vec()`!
    let persisted_bal = store
        .get_block_access_list(block_hash)
        .unwrap_or_else(|e| panic!("read stored BAL for {block_hash:#x}: {e}"));
    if let Some(ref bal) = persisted_bal {
        bal.validate_ordering().unwrap_or_else(|e| {
            panic!(
                "persisted BAL for block {} ({block_hash:#x}) violated strict EIP-7928 ordering: {e}",
                header.number
            )
        });
    }

    let mut accounts = BTreeMap::new();
    for &addr in watched_accounts {
        let info = store
            .get_account_info_by_hash(block_hash, addr)
            .unwrap_or_else(|e| panic!("read account {addr:#x}: {e}"));
        accounts.insert(addr, info);
    }
    let mut storage = BTreeMap::new();
    for &(addr, slot_u64) in watched_slots {
        let slot_key = H256::from_low_u64_be(slot_u64);
        let val = store
            .get_storage_at_root(persisted_state_root, addr, slot_key)
            .unwrap_or_else(|e| panic!("read storage {addr:#x}[{slot_u64}]: {e}"));
        storage.insert((addr, slot_key), val);
    }

    PostBlockSnapshot {
        persisted_state_root,
        trie_account_leaf_count,
        trie_storage_leaf_count,
        computed_receipts_root,
        computed_logs_bloom,
        cumulative_receipt_gas,
        persisted_bal,
        receipts,
        accounts,
        storage,
    }
}

/// Separate BAL verification bundle for Amsterdam blocks: keeps supplied,
/// serial-generated, and optimized-persisted BAL bytes strictly distinct!
#[derive(Debug, PartialEq, Eq)]
pub struct BalEquivalenceCheck {
    pub supplied_rlp: Vec<u8>,
    pub serial_generated_rlp: Vec<u8>,
    pub optimized_persisted_rlp: Vec<u8>,
}

/// Run the identical two-block corpus (`N` and `N+1`) through:
/// (1) Cold naive serial execution (`Blockchain::add_block`), AND
/// (2) Optimized production pipeline (`Blockchain::add_block_pipeline` or
///     `Blockchain::add_block_pipeline_bal` with `FlatStateCache`),
/// preserving overlapping async import of `N -> N+1` and THEN awaiting
/// `Store::wait_for_persistence_idle()` on BOTH stores before capturing durable
/// post-flush snapshots!
pub async fn run_serial_vs_optimized_pair(
    genesis: Genesis,
    accounts: &[TestAccount; 3],
    block_n: &(Block, Option<BlockAccessList>),
    block_n1: &(Block, Option<BlockAccessList>),
    use_parallel_bal: bool,
) -> (
    (PostBlockSnapshot, PostBlockSnapshot),
    (PostBlockSnapshot, PostBlockSnapshot),
) {
    let created_child_addr = derive_create_address(CREATE_DESTRUCT_ADDR, 1);
    let watched_accounts = [
        accounts[0].address,
        accounts[1].address,
        accounts[2].address,
        FEE_RECIPIENT,
        SWEEP_BENEFICIARY,
        STORAGE_RW_ADDR,
        NESTED_CALLER_ADDR,
        TRANSIENT_BOX_ADDR,
        CREATE_DESTRUCT_ADDR,
        PREEXISTING_DESTRUCT_ADDR,
        created_child_addr,
    ];
    let watched_slots = [
        (STORAGE_RW_ADDR, 7),
        (STORAGE_RW_ADDR, 8),
        (NESTED_CALLER_ADDR, 0),
        (NESTED_CALLER_ADDR, 1),
        (TRANSIENT_BOX_ADDR, 0),
        (TRANSIENT_BOX_ADDR, 1),
        (CREATE_DESTRUCT_ADDR, 0),
    ];

    // --- Path A: Cold Naive Serial Oracle (`Blockchain::add_block`) ---
    let mut serial_store = Store::new("serial.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create serial store: {e}"));
    serial_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("init serial genesis: {e}"));
    let expected_fork = if use_parallel_bal {
        Fork::Amsterdam
    } else {
        Fork::Prague
    };
    assert_eq!(
        serial_store
            .get_chain_config()
            .fork(block_n.0.header.timestamp),
        expected_fork,
        "Block N active fork mismatch"
    );
    assert_eq!(
        serial_store
            .get_chain_config()
            .fork(block_n1.0.header.timestamp),
        expected_fork,
        "Block N+1 active fork mismatch"
    );

    let serial_chain = Blockchain::default_with_store(serial_store.clone());

    serial_chain
        .add_block(block_n.0.clone())
        .unwrap_or_else(|e| panic!("serial add_block N failed: {e}"));
    serial_chain
        .add_block(block_n1.0.clone())
        .unwrap_or_else(|e| panic!("serial add_block N+1 failed: {e}"));
    // Explicitly drain async persistence worker & surface any deferred flush error!
    serial_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("serial store persistence failed: {e}"));

    let serial_snap_n =
        snapshot_post_block(&serial_store, &block_n.0, &watched_accounts, &watched_slots);
    let serial_snap_n1 = snapshot_post_block(
        &serial_store,
        &block_n1.0,
        &watched_accounts,
        &watched_slots,
    );

    // --- Path B: Optimized Production Pipeline (+ In-Block Warmer + Streaming Merkle + FlatStateCache) ---
    let mut opt_store = Store::new("optimized.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create optimized store: {e}"));
    opt_store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("init optimized genesis: {e}"));
    let mut opt_chain = Blockchain::default_with_store(opt_store.clone()).with_flat_state_cache(
        FlatStateCacheBudget {
            slot_bytes: 8 << 20,
            account_bytes: 8 << 20,
        },
    );
    if use_parallel_bal {
        opt_chain.options.bal_parallel_exec_enabled = true;
        opt_chain.options.bal_parallel_trie_enabled = true;
    }

    // Import Block N AND Block N+1 back-to-back WITHOUT intermediate store reads or
    // cache settling so overlapping async persistence & PendingTrieRoots coordination
    // are genuinely exercised across Block N -> Block N+1!
    if use_parallel_bal {
        let fallback_bal_n = opt_chain
            .add_block_pipeline_bal(block_n.0.clone(), block_n.1.clone().map(Arc::new))
            .unwrap_or_else(|e| panic!("optimized add_block_pipeline_bal N failed: {e}"));
        assert!(
            fallback_bal_n.is_none(),
            "Amsterdam Block N silently fell back to sequential execution (returned Some(bal))!"
        );
        let fallback_bal_n1 = opt_chain
            .add_block_pipeline_bal(block_n1.0.clone(), block_n1.1.clone().map(Arc::new))
            .unwrap_or_else(|e| panic!("optimized add_block_pipeline_bal N+1 failed: {e}"));
        assert!(
            fallback_bal_n1.is_none(),
            "Amsterdam Block N+1 silently fell back to sequential execution (returned Some(bal))!"
        );
    } else {
        opt_chain
            .add_block_pipeline(block_n.0.clone(), None)
            .unwrap_or_else(|e| panic!("optimized add_block_pipeline N failed: {e}"));
        opt_chain
            .add_block_pipeline(block_n1.0.clone(), None)
            .unwrap_or_else(|e| panic!("optimized add_block_pipeline N+1 failed: {e}"));
    }
    opt_chain.flat_state_cache().settle();

    // Explicitly await persistence idle barrier BEFORE post-persistence verification!
    opt_store
        .wait_for_persistence_idle()
        .await
        .unwrap_or_else(|e| panic!("optimized store persistence failed: {e}"));

    let (opt_accts_n1, _) =
        assert_flat_cache_matches_store_non_vacuously(&opt_chain, &opt_store, &block_n1.0.header);
    if !use_parallel_bal {
        assert!(
            !opt_accts_n1.is_empty(),
            "Prague FlatStateCache must have resident accounts at Block N+1"
        );
    }

    let opt_snap_n = snapshot_post_block(&opt_store, &block_n.0, &watched_accounts, &watched_slots);
    let opt_snap_n1 =
        snapshot_post_block(&opt_store, &block_n1.0, &watched_accounts, &watched_slots);

    if use_parallel_bal {
        // Keep generated, supplied, and persisted BAL observations strictly separate,
        // validate EIP-7928 ordering BEFORE any encoding, and compare decoded structs
        // directly (preserving decoded account/slot order without canonical re-sorting!).
        for (label, blk, opt_snap) in [
            ("Block N", block_n, &opt_snap_n),
            ("Block N+1", block_n1, &opt_snap_n1),
        ] {
            let supplied_bal = blk
                .1
                .as_ref()
                .unwrap_or_else(|| panic!("Amsterdam {label} missing supplied BAL"));
            supplied_bal
                .validate_ordering()
                .unwrap_or_else(|e| panic!("supplied BAL ordering invalid on {label}: {e}"));
            let serial_generated_bal = serial_chain
                .generate_bal_for_block(&blk.0)
                .unwrap_or_else(|e| panic!("serial generate_bal_for_block {label} failed: {e}"))
                .unwrap_or_else(|| panic!("serial Amsterdam {label} must generate a BAL"));
            serial_generated_bal
                .validate_ordering()
                .unwrap_or_else(|e| {
                    panic!("serial-generated BAL ordering invalid on {label}: {e}")
                });
            let optimized_persisted_bal = opt_snap
                .persisted_bal
                .as_ref()
                .unwrap_or_else(|| panic!("optimized store missing persisted BAL for {label}"));
            optimized_persisted_bal
                .validate_ordering()
                .unwrap_or_else(|e| {
                    panic!("optimized-persisted BAL ordering invalid on {label}: {e}")
                });

            assert_eq!(
                serial_generated_bal, *supplied_bal,
                "serial-generated BAL diverged from builder-supplied BAL on {label}"
            );
            assert_eq!(
                *optimized_persisted_bal, serial_generated_bal,
                "optimized-persisted BAL diverged from serial-generated BAL on {label}"
            );
            assert_eq!(
                Some(ethrex_common::utils::keccak(
                    optimized_persisted_bal.encode_to_vec()
                )),
                blk.0.header.block_access_list_hash,
                "persisted BAL RLP hash mismatch on {label}"
            );
        }
    }

    ((serial_snap_n, opt_snap_n), (serial_snap_n1, opt_snap_n1))
}

/// Non-vacuous `FlatStateCache` coherence check: asserts tip == `header.hash()`,
/// requires at least one resident storage slot (cannot pass vacuously on an
/// empty cache; callers additionally assert non-empty resident accounts when
/// the path populates full account records), and verifies EVERY resident
/// account and slot agrees bit-for-bit with the authoritative state at
/// `header.state_root` in `store`.
/// Returns `(resident_accounts, resident_slots)` so callers can assert specific
/// branch entries are resident before/after a reorg.
pub fn assert_flat_cache_matches_store_non_vacuously(
    blockchain: &Blockchain,
    store: &Store,
    header: &BlockHeader,
) -> (
    BTreeMap<Address, ethrex_common::types::AccountState>,
    BTreeMap<(Address, H256), U256>,
) {
    let flat = blockchain.flat_state_cache();
    flat.settle();
    let mut cached_accounts = BTreeMap::new();
    let mut cached_slots = BTreeMap::new();
    let tip = flat.for_each_entry(
        |address, state| {
            cached_accounts.insert(address, state);
        },
        |address, key, value| {
            cached_slots.insert((address, key), value);
        },
    );
    assert_eq!(
        tip,
        Some(header.hash()),
        "FlatStateCache tip must match imported block {} ({:#x})",
        header.number,
        header.hash()
    );
    assert!(
        !cached_slots.is_empty(),
        "FlatStateCache check would be vacuous: expected resident storage slots at block {} (got {} accounts, {} slots)",
        header.number,
        cached_accounts.len(),
        cached_slots.len()
    );
    for (&address, &cached_state) in &cached_accounts {
        let stored_state = store
            .get_account_state_by_root(header.state_root, address)
            .unwrap_or_else(|e| panic!("read account state {address:#x}: {e}"))
            .unwrap_or_default();
        assert_eq!(
            cached_state, stored_state,
            "FlatStateCache account mismatch vs Store for {address:#x} at block {}",
            header.number
        );
    }
    for (&(address, key), &cached_val) in &cached_slots {
        let stored_val = store
            .get_storage_at_root(header.state_root, address, key)
            .unwrap_or_else(|e| panic!("read storage {address:#x}[{key:#x}]: {e}"))
            .unwrap_or_default();
        assert_eq!(
            cached_val, stored_val,
            "FlatStateCache slot mismatch vs Store for {address:#x}[{key:#x}] at block {}",
            header.number
        );
    }
    (cached_accounts, cached_slots)
}

/// Build a linear chain of blocks starting from `genesis` using an isolated builder store.
pub async fn build_branch_blocks(
    genesis: Genesis,
    branch_tag: u8,
    block_txs: Vec<Vec<Transaction>>,
) -> Vec<Block> {
    let mut store = Store::new("branch_builder.db", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("create branch builder store: {e}"));
    store
        .add_initial_state(genesis)
        .await
        .unwrap_or_else(|e| panic!("init branch builder genesis: {e}"));
    let blockchain = Blockchain::default_with_store(store.clone());
    let mut parent = store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis header: {e}"))
        .unwrap_or_else(|| panic!("genesis header missing"));

    let mut blocks = Vec::with_capacity(block_txs.len());
    for (idx, txs) in block_txs.into_iter().enumerate() {
        let step = u8::try_from(idx + 1).unwrap_or(255);
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 12,
            fee_recipient: FEE_RECIPIENT,
            random: H256::repeat_byte(branch_tag.wrapping_mul(16).wrapping_add(step)),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::repeat_byte(
                branch_tag.wrapping_mul(31).wrapping_add(step),
            )),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let template = create_payload(&args, &store, Bytes::new())
            .unwrap_or_else(|e| panic!("create_payload branch {branch_tag} step {step}: {e}"));
        let built = blockchain
            .build_payload_with_transactions(template, txs)
            .unwrap_or_else(|e| {
                panic!("build_payload_with_transactions branch {branch_tag} step {step}: {e}")
            });
        let block = built.payload;
        blockchain
            .add_block(block.clone())
            .unwrap_or_else(|e| panic!("branch builder add_block step {step}: {e}"));
        parent = block.header.clone();
        blocks.push(block);
    }
    blocks
}
