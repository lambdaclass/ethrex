#![forbid(unsafe_code)]

//! Deterministic real-Ethereum block DAG generator, isolated naive-serial `ethrex`
//! reference oracle, and an independent pure-Rust storage transition model.
//!
//! - Uses real `ethrex_blockchain::Blockchain`, `ethrex_storage::Store`, signed
//!   EIP-1559 transactions, and LEVM smart contracts (`STORAGE_RW_ADDR`,
//!   `NESTED_CALLER_ADDR`, `TRANSIENT_BOX_ADDR`) to construct arbitrarily deep
//!   forks (1..=16 blocks) and 5 classes of cryptographically mutated invalid blocks.
//! - Independently models every contract storage transition in a pure-Rust `BTreeMap`
//!   (without invoking LEVM) and cross-checks every generated block's storage slots
//!   against it, in addition to full leaf-by-leaf MPT reconstruction.
//! - Constructs real snap-sync Merkle-Patricia range proofs (and corrupted variants)
//!   verified through production `ethrex_trie::verify_range`.

use std::collections::BTreeMap;

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::{ChainError, InvalidBlockError, MempoolError};
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_common::types::{
    AccountInfo, Block, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis,
    InvalidBlockBodyError, InvalidBlockHeaderError, Transaction,
    compute_receipts_root_and_logs_bloom,
};
use ethrex_common::{Address, Bloom, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_soundness_parallel_equiv::{
    FEE_RECIPIENT, NESTED_CALLER_ADDR, STORAGE_RW_ADDR, TRANSIENT_BOX_ADDR, TestAccount,
    build_test_genesis, collect_state_leaves, encode_nested_call, encode_storage_rw_call,
    encode_u256, independently_reconstruct_state_root,
};
use ethrex_storage::{EngineType, Store};
use ethrex_trie::{Trie, verify_range};
use secp256k1::{SECP256K1, SecretKey};

use crate::rng::VoprRng;

/// Distinct classes of invalid block mutations delivered by the Chaos CL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum InvalidMutation {
    CorruptStateRoot,
    CorruptReceiptsRoot,
    CorruptLogsBloom,
    CorruptTransactionsRoot,
    ExcessGasUsed,
}

impl InvalidMutation {
    pub const ALL: [Self; 5] = [
        Self::CorruptStateRoot,
        Self::CorruptReceiptsRoot,
        Self::CorruptLogsBloom,
        Self::CorruptTransactionsRoot,
        Self::ExcessGasUsed,
    ];

    /// Returns `true` iff `err` is the exact expected protocol validation error for
    /// this mutation class (never accepting unrelated DB/parent/body/header errors!).
    pub fn matches_expected_error(self, err: &ChainError) -> bool {
        matches!(
            (self, err),
            (
                Self::CorruptStateRoot,
                ChainError::InvalidBlock(InvalidBlockError::StateRootMismatch),
            ) | (
                Self::CorruptReceiptsRoot,
                ChainError::InvalidBlock(InvalidBlockError::ReceiptsRootMismatch),
            ) | (
                Self::CorruptLogsBloom,
                ChainError::InvalidBlock(InvalidBlockError::LogsBloomMismatch),
            ) | (
                Self::CorruptTransactionsRoot,
                ChainError::InvalidBlock(InvalidBlockError::InvalidBody(
                    InvalidBlockBodyError::TransactionsRootNotMatch,
                )),
            ) | (
                Self::ExcessGasUsed,
                ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(
                    InvalidBlockHeaderError::GasUsedGreaterThanGasLimit,
                )),
            )
        )
    }
}

/// Real snap-sync Merkle-Patricia account range proof verified via `ethrex_trie::verify_range`.
#[derive(Debug, Clone)]
pub struct AccountRangeProof {
    pub root: H256,
    pub left_bound: H256,
    pub keys: Vec<H256>,
    pub values: Vec<Vec<u8>>,
    pub proof_nodes: Vec<Vec<u8>>,
}

/// High-level semantic intent of each generated transaction, fed independently to our
/// pure-Rust `IndependentSlotModel` (which does NOT use LEVM!).
#[derive(Debug, Clone, Copy)]
enum CorpusOp {
    StorageSet { slot: u64, val: u64 },
    StorageAdd { slot: u64, delta: u64 },
    NestedStorageSet { slot: u64, val: u64 },
    TransientMirror { val: u64 },
    EthTransfer,
    RevertingCall,
}

/// Pure-Rust independent contract storage transition model (zero shared EVM code!).
///
/// Mirrors the exact semantics of `STORAGE_RW_ADDR`, `NESTED_CALLER_ADDR`, and
/// `TRANSIENT_BOX_ADDR` across the restricted VOPR transaction corpus.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndependentSlotModel {
    slots: BTreeMap<(Address, H256), Option<U256>>,
}

impl IndependentSlotModel {
    fn from_initial(
        watched_slots: &[(Address, H256)],
        initial: &BTreeMap<(Address, H256), Option<U256>>,
    ) -> Self {
        let mut slots = BTreeMap::new();
        for &k in watched_slots {
            slots.insert(k, initial.get(&k).copied().flatten());
        }
        Self { slots }
    }

    fn apply_op(&mut self, op: CorpusOp) {
        match op {
            CorpusOp::StorageSet { slot, val } => {
                let key = (STORAGE_RW_ADDR, H256::from_low_u64_be(slot));
                let v = if val == 0 {
                    None
                } else {
                    Some(U256::from(val))
                };
                self.slots.insert(key, v);
            }
            CorpusOp::StorageAdd { slot, delta } => {
                let key = (STORAGE_RW_ADDR, H256::from_low_u64_be(slot));
                let cur = self
                    .slots
                    .get(&key)
                    .copied()
                    .flatten()
                    .unwrap_or(U256::zero());
                let next = cur.overflowing_add(U256::from(delta)).0;
                let v = if next.is_zero() { None } else { Some(next) };
                self.slots.insert(key, v);
            }
            CorpusOp::NestedStorageSet { slot, val } => {
                // NESTED_CALLER_ADDR forwards CALL to STORAGE_RW_ADDR and increments
                // NESTED_CALLER_ADDR slot 0 on every call.
                let target_key = (STORAGE_RW_ADDR, H256::from_low_u64_be(slot));
                let v = if val == 0 {
                    None
                } else {
                    Some(U256::from(val))
                };
                self.slots.insert(target_key, v);

                let count_key = (NESTED_CALLER_ADDR, H256::from_low_u64_be(0));
                let cur = self
                    .slots
                    .get(&count_key)
                    .copied()
                    .flatten()
                    .unwrap_or(U256::zero());
                self.slots
                    .insert(count_key, Some(cur.overflowing_add(U256::one()).0));
                // NESTED_CALLER_ADDR records the subcall success flag (1) in slot 1.
                self.slots.insert(
                    (NESTED_CALLER_ADDR, H256::from_low_u64_be(1)),
                    Some(U256::one()),
                );
            }
            CorpusOp::TransientMirror { val } => {
                // TRANSIENT_BOX_ADDR stores `val` via TSTORE(0, val), reads TLOAD(0),
                // and mirrors it persistently into SSTORE(1, val); persistent slot 0 stays None.
                let slot1 = (TRANSIENT_BOX_ADDR, H256::from_low_u64_be(1));
                let v = if val == 0 {
                    None
                } else {
                    Some(U256::from(val))
                };
                self.slots.insert(slot1, v);
            }
            CorpusOp::EthTransfer | CorpusOp::RevertingCall => {
                // Neither mutates any contract storage slot (reverts roll back all SSTORE).
            }
        }
    }

    pub fn slots(&self) -> &BTreeMap<(Address, H256), Option<U256>> {
        &self.slots
    }
}

/// Ground-truth snapshot of one valid block stored in a pure `BTreeMap`.
///
/// Produced by the isolated naive-serial `ethrex` reference store (never exposed to
/// reorgs, partitions, crashes, or invalid blocks) and independently cross-checked
/// against [`IndependentSlotModel`] and full leaf-by-leaf MPT reconstruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OracleBlockRecord {
    pub hash: H256,
    pub parent_hash: H256,
    pub number: u64,
    pub timestamp: u64,
    pub state_root: H256,
    pub receipts_root: H256,
    pub logs_bloom: Bloom,
    pub gas_used: u64,
    pub accounts: BTreeMap<Address, Option<AccountInfo>>,
    pub storage: BTreeMap<(Address, H256), Option<U256>>,
    pub block: Block,
}

/// Pure `BTreeMap`-backed reference oracle for every valid block in the DAG.
///
/// Strictly separated from honest nodes' P2P sync path (nodes never pull blocks
/// from this oracle; it is consulted ONLY by the Chaos CL for DAG ancestry and by
/// the Continuous Invariant Checker!).
#[derive(Debug, Clone)]
pub struct ReferenceOracle {
    pub genesis_hash: H256,
    pub watched_accounts: Vec<Address>,
    pub watched_slots: Vec<(Address, H256)>,
    pub blocks: BTreeMap<H256, OracleBlockRecord>,
    /// Current CL canonical chain: height -> block hash.
    pub canonical: BTreeMap<u64, H256>,
    /// Non-canonical orphaned/stale branch tips (used by Byzantine peers for stale-pivot attacks!).
    pub stale_tips: Vec<H256>,
}

impl ReferenceOracle {
    pub fn canonical_tip_hash(&self) -> H256 {
        self.canonical
            .values()
            .next_back()
            .copied()
            .unwrap_or(self.genesis_hash)
    }

    pub fn canonical_tip_height(&self) -> u64 {
        self.canonical.keys().next_back().copied().unwrap_or(0)
    }

    pub fn canonical_tip_record(&self) -> Option<&OracleBlockRecord> {
        self.blocks.get(&self.canonical_tip_hash())
    }

    /// Switches the oracle's canonical map to the chain ending at `new_tip`,
    /// recording the displaced tip (if any) as a stale fork tip for Byzantine attacks.
    pub fn set_canonical_tip(&mut self, new_tip: H256) {
        let old_tip = self.canonical_tip_hash();
        let mut chain = Vec::new();
        let mut cur = new_tip;
        while cur != self.genesis_hash {
            let Some(rec) = self.blocks.get(&cur) else {
                break;
            };
            chain.push((rec.number, rec.hash));
            cur = rec.parent_hash;
        }
        let mut new_canon = BTreeMap::new();
        new_canon.insert(0, self.genesis_hash);
        for (num, hash) in chain {
            new_canon.insert(num, hash);
        }
        if old_tip != self.genesis_hash
            && old_tip != new_tip
            && !new_canon.values().any(|h| *h == old_tip)
            && !self.stale_tips.contains(&old_tip)
        {
            self.stale_tips.push(old_tip);
        }
        self.canonical = new_canon;
    }
}

/// Derives a unique deterministic secp256k1 `TestAccount` from `(seed, account_index)`
/// using domain-separated Keccak-256 so distinct indices NEVER collide for any seed
/// (regression-tested on `SEED=0x2440`).
fn derive_unique_signer(seed: u64, account_index: u64) -> TestAccount {
    let mut salt = 0u64;
    loop {
        let mut input = [0u8; 32];
        input[..8].copy_from_slice(&seed.to_be_bytes());
        input[8..16].copy_from_slice(b"vopr-key");
        input[16..24].copy_from_slice(&account_index.to_be_bytes());
        input[24..32].copy_from_slice(&salt.to_be_bytes());
        let raw = ethrex_common::utils::keccak(input).0;
        if let Ok(secret_key) = SecretKey::from_slice(&raw) {
            let pubkey = secret_key.public_key(SECP256K1).serialize_uncompressed();
            let hash = ethrex_common::utils::keccak(&pubkey[1..]);
            let address = Address::from_slice(&hash.as_bytes()[12..]);
            return TestAccount {
                secret_key,
                address,
            };
        }
        salt = salt.wrapping_add(1);
    }
}

/// Deterministic real-EVM block DAG builder backed by an isolated naive-serial `Store`
/// plus per-block [`IndependentSlotModel`] verification.
pub struct ChainDagBuilder {
    pub genesis: Genesis,
    pub accounts: [TestAccount; 3],
    pub watched_accounts: Vec<Address>,
    pub watched_slots: Vec<(Address, H256)>,
    ref_store: Store,
    ref_chain: Blockchain,
    nonces_at: BTreeMap<H256, [u64; 3]>,
    slot_models_at: BTreeMap<H256, IndependentSlotModel>,
    fork_salt: u64,
}

impl ChainDagBuilder {
    pub async fn new(seed: u64) -> Result<(Self, ReferenceOracle), String> {
        let accounts = [
            derive_unique_signer(seed, 0),
            derive_unique_signer(seed, 1),
            derive_unique_signer(seed, 2),
        ];
        if accounts[0].address == accounts[1].address
            || accounts[0].address == accounts[2].address
            || accounts[1].address == accounts[2].address
        {
            return Err("derived duplicate signer address".to_string());
        }

        let genesis = build_test_genesis("fixtures/genesis/execution-api.json", &accounts);
        let watched_accounts = vec![
            accounts[0].address,
            accounts[1].address,
            accounts[2].address,
            FEE_RECIPIENT,
            STORAGE_RW_ADDR,
            NESTED_CALLER_ADDR,
            TRANSIENT_BOX_ADDR,
        ];
        let watched_slots = vec![
            (STORAGE_RW_ADDR, H256::from_low_u64_be(7)),
            (STORAGE_RW_ADDR, H256::from_low_u64_be(8)),
            (NESTED_CALLER_ADDR, H256::from_low_u64_be(0)),
            (NESTED_CALLER_ADDR, H256::from_low_u64_be(1)),
            (TRANSIENT_BOX_ADDR, H256::from_low_u64_be(0)),
            (TRANSIENT_BOX_ADDR, H256::from_low_u64_be(1)),
        ];

        let mut ref_store = Store::new("vopr_ref_oracle.db", EngineType::InMemory)
            .map_err(|e| format!("create ref store: {e}"))?;
        ref_store
            .add_initial_state(genesis.clone())
            .await
            .map_err(|e| format!("init ref genesis: {e}"))?;
        let genesis_header = ref_store
            .get_block_header(0)
            .map_err(|e| format!("read ref genesis header: {e}"))?
            .ok_or_else(|| "ref genesis header missing".to_string())?;
        let genesis_hash = genesis_header.hash();
        let ref_chain = Blockchain::default_with_store(ref_store.clone());

        let genesis_accounts = read_watched_accounts(&ref_store, genesis_hash, &watched_accounts)?;
        let genesis_storage =
            read_watched_storage(&ref_store, genesis_header.state_root, &watched_slots)?;
        let genesis_block = ref_store
            .get_block_by_number(0)
            .await
            .map_err(|e| format!("read genesis block: {e}"))?
            .ok_or_else(|| "genesis block missing".to_string())?;

        let genesis_slot_model =
            IndependentSlotModel::from_initial(&watched_slots, &genesis_storage);

        let genesis_rec = OracleBlockRecord {
            hash: genesis_hash,
            parent_hash: genesis_header.parent_hash,
            number: 0,
            timestamp: genesis_header.timestamp,
            state_root: genesis_header.state_root,
            receipts_root: genesis_header.receipts_root,
            logs_bloom: genesis_header.logs_bloom,
            gas_used: genesis_header.gas_used,
            accounts: genesis_accounts,
            storage: genesis_storage,
            block: genesis_block,
        };

        let mut blocks = BTreeMap::new();
        blocks.insert(genesis_hash, genesis_rec);
        let mut canonical = BTreeMap::new();
        canonical.insert(0, genesis_hash);

        let mut nonces_at = BTreeMap::new();
        nonces_at.insert(genesis_hash, [0, 0, 0]);
        let mut slot_models_at = BTreeMap::new();
        slot_models_at.insert(genesis_hash, genesis_slot_model);

        let oracle = ReferenceOracle {
            genesis_hash,
            watched_accounts: watched_accounts.clone(),
            watched_slots: watched_slots.clone(),
            blocks,
            canonical,
            stale_tips: Vec::new(),
        };

        Ok((
            Self {
                genesis,
                accounts,
                watched_accounts,
                watched_slots,
                ref_store,
                ref_chain,
                nonces_at,
                slot_models_at,
                fork_salt: 1,
            },
            oracle,
        ))
    }

    /// Builds a real valid Ethereum block extending `parent_hash`, executes it on the
    /// isolated naive-serial reference `Store`, independently cross-checks its storage
    /// slots against [`IndependentSlotModel`] (zero shared EVM code!), independently
    /// rebuilds its MPT root leaf-by-leaf, and records it in `oracle`.
    pub async fn build_child_block(
        &mut self,
        parent_hash: H256,
        slot_skip_seconds: u64,
        rng: &mut VoprRng,
        oracle: &mut ReferenceOracle,
    ) -> Result<Block, String> {
        let parent_rec = oracle
            .blocks
            .get(&parent_hash)
            .ok_or_else(|| format!("unknown parent hash {parent_hash:#x}"))?
            .clone();
        let mut nonces = self
            .nonces_at
            .get(&parent_hash)
            .copied()
            .ok_or_else(|| format!("missing nonce map for {parent_hash:#x}"))?;
        let mut slot_model = self
            .slot_models_at
            .get(&parent_hash)
            .cloned()
            .ok_or_else(|| format!("missing slot model for {parent_hash:#x}"))?;

        let chain_id = self.genesis.config.chain_id;
        let tx_count = rng.gen_inclusive_usize(1, 3);
        let mut txs: Vec<Transaction> = Vec::with_capacity(tx_count);

        for _ in 0..tx_count {
            let sender_idx = rng.gen_inclusive_usize(0, 2);
            let nonce = nonces[sender_idx];
            nonces[sender_idx] += 1;
            let sender = &self.accounts[sender_idx];
            let kind = rng.gen_inclusive(0, 4);
            let (tx, op) = match kind {
                0 => {
                    let op_code = rng.gen_inclusive(0, 1);
                    let slot = rng.gen_inclusive(7, 8);
                    let val = rng.gen_inclusive(1, 0xfff);
                    let tx = sender.sign_eip1559(
                        chain_id,
                        nonce,
                        STORAGE_RW_ADDR,
                        U256::zero(),
                        encode_storage_rw_call(op_code, slot, val),
                        500_000,
                    );
                    let op = if op_code == 0 {
                        CorpusOp::StorageSet { slot, val }
                    } else {
                        CorpusOp::StorageAdd { slot, delta: val }
                    };
                    (tx, op)
                }
                1 => {
                    let slot = rng.gen_inclusive(7, 8);
                    let val = rng.gen_inclusive(1, 0x7fff);
                    let tx = sender.sign_eip1559(
                        chain_id,
                        nonce,
                        NESTED_CALLER_ADDR,
                        U256::zero(),
                        encode_nested_call(STORAGE_RW_ADDR, &encode_storage_rw_call(0, slot, val)),
                        1_000_000,
                    );
                    (tx, CorpusOp::NestedStorageSet { slot, val })
                }
                2 => {
                    let val = rng.gen_inclusive(1, 0xffff);
                    let tx = sender.sign_eip1559(
                        chain_id,
                        nonce,
                        TRANSIENT_BOX_ADDR,
                        U256::zero(),
                        encode_u256(val),
                        500_000,
                    );
                    (tx, CorpusOp::TransientMirror { val })
                }
                3 => {
                    let recipient_idx = (sender_idx + 1) % 3;
                    let value = U256::from(rng.gen_inclusive(1_000, 50_000));
                    let tx = sender.sign_eip1559(
                        chain_id,
                        nonce,
                        self.accounts[recipient_idx].address,
                        value,
                        Vec::new(),
                        100_000,
                    );
                    (tx, CorpusOp::EthTransfer)
                }
                _ => {
                    let slot = rng.gen_inclusive(7, 8);
                    let val = rng.gen_inclusive(1, 0xff);
                    let tx = sender.sign_eip1559(
                        chain_id,
                        nonce,
                        STORAGE_RW_ADDR,
                        U256::zero(),
                        encode_storage_rw_call(2, slot, val),
                        500_000,
                    );
                    (tx, CorpusOp::RevertingCall)
                }
            };
            slot_model.apply_op(op);
            txs.push(tx);
        }

        self.fork_salt = self.fork_salt.wrapping_add(1);
        let mut random_bytes = [0u8; 32];
        random_bytes[..8].copy_from_slice(&self.fork_salt.to_be_bytes());
        random_bytes[8..16].copy_from_slice(&rng.next_u64().to_be_bytes());
        let mut beacon_bytes = [0u8; 32];
        beacon_bytes[..8].copy_from_slice(&parent_rec.number.wrapping_add(1).to_be_bytes());
        beacon_bytes[24..32].copy_from_slice(&self.fork_salt.to_be_bytes());

        let args = BuildPayloadArgs {
            parent: parent_hash,
            timestamp: parent_rec.timestamp + 12 + slot_skip_seconds,
            fee_recipient: FEE_RECIPIENT,
            random: H256::from(random_bytes),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::from(beacon_bytes)),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };

        let template = create_payload(&args, &self.ref_store, Bytes::new())
            .map_err(|e| format!("create_payload on parent {parent_hash:#x}: {e}"))?;
        let built = self
            .ref_chain
            .build_payload_with_transactions(template, txs)
            .map_err(|e| format!("build_payload_with_transactions: {e}"))?;
        let block = built.payload;
        let block_hash = block.hash();

        self.ref_chain
            .add_block(block.clone())
            .map_err(|e| format!("ref_chain.add_block({block_hash:#x}): {e}"))?;
        self.ref_store
            .wait_for_persistence_idle()
            .await
            .map_err(|e| format!("ref_store wait_for_persistence_idle: {e}"))?;

        let (reconstructed_root, _, _) =
            independently_reconstruct_state_root(&self.ref_store, block.header.state_root);
        if reconstructed_root != block.header.state_root {
            return Err(format!(
                "oracle independent MPT reconstruction mismatch for block {}: {reconstructed_root:#x} != {:#x}",
                block.header.number, block.header.state_root
            ));
        }

        let receipts = self
            .ref_store
            .get_receipts_for_block_sync(&block_hash)
            .map_err(|e| format!("ref_store get_receipts: {e}"))?;
        let (computed_receipts_root, computed_bloom) =
            compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto)
                .map_err(|e| format!("oracle receipts have no root: {e}"))?;
        if computed_receipts_root != block.header.receipts_root {
            return Err(format!(
                "oracle receipts_root mismatch for block {}",
                block.header.number
            ));
        }
        if computed_bloom != block.header.logs_bloom {
            return Err(format!(
                "oracle logs_bloom mismatch for block {}",
                block.header.number
            ));
        }

        let accounts = read_watched_accounts(&self.ref_store, block_hash, &self.watched_accounts)?;
        let storage = read_watched_storage(
            &self.ref_store,
            block.header.state_root,
            &self.watched_slots,
        )?;

        // Cross-check real LEVM storage state against the independent pure-Rust
        // `IndependentSlotModel` (zero shared EVM code!).
        if &storage != slot_model.slots() {
            return Err(format!(
                "independent pure-Rust slot model diverged from ethrex execution at block {} ({block_hash:#x}):\n  ethrex={storage:?}\n  model={:?}",
                block.header.number,
                slot_model.slots()
            ));
        }

        let rec = OracleBlockRecord {
            hash: block_hash,
            parent_hash,
            number: block.header.number,
            timestamp: block.header.timestamp,
            state_root: block.header.state_root,
            receipts_root: block.header.receipts_root,
            logs_bloom: block.header.logs_bloom,
            gas_used: block.header.gas_used,
            accounts,
            storage,
            block: block.clone(),
        };

        oracle.blocks.insert(block_hash, rec);
        self.nonces_at.insert(block_hash, nonces);
        self.slot_models_at.insert(block_hash, slot_model);
        Ok(block)
    }

    /// Exercises real **Block Production Parity & Competing-Payload Isolation** directly on a
    /// live node's `Blockchain` + `Store`:
    ///
    /// 1. Admits a valid executable tx and a queued future-nonce tx into `target_chain`'s mempool,
    ///    asserts an invalid-intrinsic-gas tx is rejected at admission with exact
    ///    `MempoolError::TxIntrinsicGasCostAboveLimitError`, runs production
    ///    `target_chain.build_payload(...)`, verifies the valid tx is included while the future-nonce
    ///    tx is omitted yet retained (`Ok(Some(_))`) and the rejected tx is absent (`Ok(None)`),
    ///    and verifies serial execution parity on `ref_chain`!
    /// 2. Builds TWO distinct competing candidate blocks (`candidate_a`, `candidate_b`) off the
    ///    exact same `parent_hash` on `target_chain` via `build_payload_with_transactions`.
    /// 3. Verifies `target_store`'s canonical head was NOT mutated during candidate building.
    /// 4. Independently executes & verifies BOTH candidates on the isolated naive-serial
    ///    `ref_chain` + pure-Rust `IndependentSlotModel` + leaf-by-leaf MPT reconstruction,
    ///    proving bit-identical `build_payload ≡ sequential import` parity and zero state
    ///    leakage from `candidate_a` into `candidate_b`!
    /// 5. Records both candidates in `oracle` (registering losing `candidate_b` in
    ///    `oracle.stale_tips`) and returns `(candidate_a, candidate_b)`.
    pub async fn build_competing_payload_pair(
        &mut self,
        parent_hash: H256,
        rng: &mut VoprRng,
        oracle: &mut ReferenceOracle,
        target_chain: &Blockchain,
        target_store: &Store,
    ) -> Result<(Block, Block), String> {
        let parent_rec = oracle
            .blocks
            .get(&parent_hash)
            .ok_or_else(|| format!("competing build: unknown parent {parent_hash:#x}"))?
            .clone();
        let base_nonces = self
            .nonces_at
            .get(&parent_hash)
            .copied()
            .ok_or_else(|| format!("competing build: missing nonces for {parent_hash:#x}"))?;
        let base_slot_model = self
            .slot_models_at
            .get(&parent_hash)
            .cloned()
            .ok_or_else(|| format!("competing build: missing slot model for {parent_hash:#x}"))?;

        let pre_build_latest = target_store
            .get_latest_block_number()
            .map_err(|e| format!("pre-build get_latest_block_number: {e}"))?;

        let chain_id = self.genesis.config.chain_id;

        // 1. Mempool `build_payload` parity + invalid-tx rejection + future-nonce retention:
        //    - Valid tx MUST be admitted (`Ok`) AND MUST appear in `mp_built.payload`!
        //    - Future-nonce tx MUST be admitted (`Ok`) as queued, MUST NOT appear in
        //      `mp_built.payload`, and stays cleanly separated from executable txs.
        //    - Invalid-intrinsic-gas tx (`gas_limit = 5_000 < 21_000`) MUST be rejected at
        //      admission (`Err`) so it can never poison block production.
        //    - The actual mempool-built `mp_built.payload` MUST execute bit-identically on
        //      the isolated naive-serial `ref_chain` (MPT root + receipts + bloom parity!).
        let mempool_valid_tx = self.accounts[0].sign_eip1559(
            chain_id,
            base_nonces[0],
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 7, rng.gen_inclusive(1, 0x7ff)),
            500_000,
        );
        let mempool_future_nonce_tx = self.accounts[1].sign_eip1559(
            chain_id,
            base_nonces[1] + 99,
            self.accounts[2].address,
            U256::from(1_000u64),
            Vec::new(),
            100_000,
        );
        let mempool_invalid_gas_tx = self.accounts[2].sign_eip1559(
            chain_id,
            base_nonces[2],
            self.accounts[0].address,
            U256::from(1_000u64),
            Vec::new(),
            5_000,
        );
        let valid_tx_hash = mempool_valid_tx.hash(&NativeCrypto);
        let future_tx_hash = mempool_future_nonce_tx.hash(&NativeCrypto);
        let invalid_gas_hash = mempool_invalid_gas_tx.hash(&NativeCrypto);

        target_chain
            .add_transaction_to_pool(mempool_valid_tx.clone())
            .await
            .map_err(|e| format!("mempool rejected valid tx {valid_tx_hash:#x}: {e}"))?;
        target_chain
            .add_transaction_to_pool(mempool_future_nonce_tx.clone())
            .await
            .map_err(|e| format!("mempool rejected queued future tx {future_tx_hash:#x}: {e}"))?;
        match target_chain
            .add_transaction_to_pool(mempool_invalid_gas_tx.clone())
            .await
        {
            Err(MempoolError::TxIntrinsicGasCostAboveLimitError) => {}
            other => {
                let _ = target_chain.remove_transaction_from_pool(&valid_tx_hash);
                let _ = target_chain.remove_transaction_from_pool(&future_tx_hash);
                let _ = target_chain.remove_transaction_from_pool(&invalid_gas_hash);
                return Err(format!(
                    "mempool invalid-intrinsic-gas tx {invalid_gas_hash:#x} MUST fail with TxIntrinsicGasCostAboveLimitError, got: {other:?}"
                ));
            }
        }

        self.fork_salt = self.fork_salt.wrapping_add(1);
        let mut mp_rand = [0u8; 32];
        mp_rand[..8].copy_from_slice(&self.fork_salt.to_be_bytes());
        let mut mp_beacon = [0u8; 32];
        mp_beacon[..8].copy_from_slice(&parent_rec.number.wrapping_add(1).to_be_bytes());
        mp_beacon[24..32].copy_from_slice(&self.fork_salt.to_be_bytes());
        let mp_args = BuildPayloadArgs {
            parent: parent_hash,
            timestamp: parent_rec.timestamp + 12,
            fee_recipient: FEE_RECIPIENT,
            random: H256::from(mp_rand),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::from(mp_beacon)),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let mp_template = create_payload(&mp_args, target_store, Bytes::new())
            .map_err(|e| format!("competing mempool create_payload: {e}"))?;
        let mp_built = target_chain
            .build_payload(mp_template)
            .map_err(|e| format!("competing mempool build_payload: {e}"))?;
        // Verify mempool retention & absence semantics FAIL-CLOSED directly via `mempool`
        // BEFORE cleanup (propagating any `StoreError` instead of swallowing it!):
        // - queued future-nonce tx MUST remain queued (`Ok(Some(_))`)
        // - rejected invalid-intrinsic-gas tx MUST be strictly absent (`Ok(None)`)
        let future_lookup = target_chain.mempool.get_transaction_by_hash(future_tx_hash);
        let invalid_lookup = target_chain
            .mempool
            .get_transaction_by_hash(invalid_gas_hash);
        let _ = target_chain.remove_transaction_from_pool(&valid_tx_hash);
        let _ = target_chain.remove_transaction_from_pool(&future_tx_hash);
        match future_lookup {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(format!(
                    "queued future-nonce tx {future_tx_hash:#x} disappeared from mempool during build_payload!"
                ));
            }
            Err(e) => {
                return Err(format!(
                    "mempool lookup error checking future-nonce tx {future_tx_hash:#x}: {e}"
                ));
            }
        }
        match invalid_lookup {
            Ok(None) => {}
            Ok(Some(_)) => {
                return Err(format!(
                    "rejected invalid-intrinsic-gas tx {invalid_gas_hash:#x} leaked into mempool!"
                ));
            }
            Err(e) => {
                return Err(format!(
                    "mempool lookup error checking rejected tx {invalid_gas_hash:#x}: {e}"
                ));
            }
        }

        if !mp_built
            .payload
            .body
            .transactions
            .iter()
            .any(|t| t.hash(&NativeCrypto) == valid_tx_hash)
        {
            return Err(format!(
                "mempool build_payload omitted admitted valid tx {valid_tx_hash:#x}!"
            ));
        }
        if mp_built
            .payload
            .body
            .transactions
            .iter()
            .any(|t| t.hash(&NativeCrypto) == future_tx_hash)
        {
            return Err(
                "mempool build_payload included a non-executable future-nonce transaction!"
                    .to_string(),
            );
        }
        if mp_built
            .payload
            .body
            .transactions
            .iter()
            .any(|t| t.hash(&NativeCrypto) == invalid_gas_hash)
        {
            return Err(
                "mempool build_payload included a rejected invalid-intrinsic-gas transaction!"
                    .to_string(),
            );
        }
        // Independently execute & verify the ACTUAL mempool-built payload on isolated naive-serial
        // `ref_chain` (proving `build_payload ≡ sequential import` parity end-to-end!).
        let mp_block = mp_built.payload;
        let mp_hash = mp_block.hash();
        self.ref_chain
            .add_block(mp_block.clone())
            .map_err(|e| format!("ref_chain.add_block(mempool payload {mp_hash:#x}): {e}"))?;
        self.ref_store
            .wait_for_persistence_idle()
            .await
            .map_err(|e| format!("ref_store wait mempool payload: {e}"))?;
        let (mp_rebuilt_root, _, _) =
            independently_reconstruct_state_root(&self.ref_store, mp_block.header.state_root);
        if mp_rebuilt_root != mp_block.header.state_root {
            return Err(format!(
                "mempool build_payload MPT root mismatch: {mp_rebuilt_root:#x} != {:#x}",
                mp_block.header.state_root
            ));
        }
        let mp_receipts = self
            .ref_store
            .get_receipts_for_block_sync(&mp_hash)
            .map_err(|e| format!("ref_store receipts mempool payload: {e}"))?;
        let (mp_rr, mp_bloom) =
            compute_receipts_root_and_logs_bloom(&mp_receipts, &NativeCrypto)
                .map_err(|e| format!("mempool build_payload receipts have no root: {e}"))?;
        if mp_rr != mp_block.header.receipts_root || mp_bloom != mp_block.header.logs_bloom {
            return Err("mempool build_payload receipts/bloom parity mismatch vs ref_chain".into());
        }

        // 2. Build TWO distinct competing candidates (A and B) off the EXACT same `parent_hash`
        //    on the live `target_chain` (distinct storage writes & random/beacon salts).
        let mut built_candidates: Vec<(Block, [u64; 3], IndependentSlotModel)> =
            Vec::with_capacity(2);
        for variant in 0..2u64 {
            let mut nonces = base_nonces;
            let mut slot_model = base_slot_model.clone();
            let slot = 7 + variant;
            let val = rng.gen_inclusive(1, 0xfff) + variant * 0x1000;
            let sender_idx = variant as usize;
            let nonce = nonces[sender_idx];
            nonces[sender_idx] += 1;
            let tx = self.accounts[sender_idx].sign_eip1559(
                chain_id,
                nonce,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, slot, val),
                500_000,
            );
            slot_model.apply_op(CorpusOp::StorageSet { slot, val });

            // Second tx: nested call to guarantee multi-contract witness coverage!
            let nested_sender = (sender_idx + 1) % 3;
            let nested_nonce = nonces[nested_sender];
            nonces[nested_sender] += 1;
            let nested_val = rng.gen_inclusive(1, 0x3fff);
            let nested_tx = self.accounts[nested_sender].sign_eip1559(
                chain_id,
                nested_nonce,
                NESTED_CALLER_ADDR,
                U256::zero(),
                encode_nested_call(STORAGE_RW_ADDR, &encode_storage_rw_call(0, 8, nested_val)),
                1_000_000,
            );
            slot_model.apply_op(CorpusOp::NestedStorageSet {
                slot: 8,
                val: nested_val,
            });

            self.fork_salt = self.fork_salt.wrapping_add(1);
            let mut random_bytes = [0u8; 32];
            random_bytes[..8].copy_from_slice(&self.fork_salt.to_be_bytes());
            random_bytes[8..16].copy_from_slice(&rng.next_u64().to_be_bytes());
            let mut beacon_bytes = [0u8; 32];
            beacon_bytes[..8].copy_from_slice(&parent_rec.number.wrapping_add(1).to_be_bytes());
            beacon_bytes[24..32].copy_from_slice(&self.fork_salt.to_be_bytes());

            let args = BuildPayloadArgs {
                parent: parent_hash,
                timestamp: parent_rec.timestamp + 12 + variant * 2,
                fee_recipient: FEE_RECIPIENT,
                random: H256::from(random_bytes),
                withdrawals: Some(Vec::new()),
                beacon_root: Some(H256::from(beacon_bytes)),
                slot_number: None,
                version: 1,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
            };
            let template = create_payload(&args, target_store, Bytes::new())
                .map_err(|e| format!("competing candidate {variant} create_payload: {e}"))?;
            let built = target_chain
                .build_payload_with_transactions(template, vec![tx, nested_tx])
                .map_err(|e| format!("competing candidate {variant} build_payload: {e}"))?;
            built_candidates.push((built.payload, nonces, slot_model));
        }

        // 3. Building competing candidates MUST NOT mutate `target_store`'s canonical head!
        let post_build_latest = target_store
            .get_latest_block_number()
            .map_err(|e| format!("post-build get_latest_block_number: {e}"))?;
        if post_build_latest != pre_build_latest {
            return Err(format!(
                "competing build_payload mutated live canonical head: {pre_build_latest} -> {post_build_latest}"
            ));
        }

        let (cand_a, nonces_a, slot_model_a) = built_candidates.remove(0);
        let (cand_b, nonces_b, slot_model_b) = built_candidates.remove(0);
        if cand_a.hash() == cand_b.hash() {
            return Err("competing candidates unexpectedly hashed identically".to_string());
        }

        // 4. Cross-check BOTH competing candidates via isolated naive-serial `ref_chain` +
        //    `IndependentSlotModel` + leaf-by-leaf MPT reconstruction (zero cross-candidate leak!).
        for (idx, (block, nonces, slot_model)) in [
            (&cand_a, nonces_a, slot_model_a),
            (&cand_b, nonces_b, slot_model_b),
        ]
        .into_iter()
        .enumerate()
        {
            let block_hash = block.hash();
            self.ref_chain.add_block(block.clone()).map_err(|e| {
                format!("ref_chain.add_block(competing {idx} {block_hash:#x}): {e}")
            })?;
            self.ref_store
                .wait_for_persistence_idle()
                .await
                .map_err(|e| format!("ref_store wait competing {idx}: {e}"))?;

            let (reconstructed_root, _, _) =
                independently_reconstruct_state_root(&self.ref_store, block.header.state_root);
            if reconstructed_root != block.header.state_root {
                return Err(format!(
                    "competing candidate {idx} MPT root mismatch: {reconstructed_root:#x} != {:#x}",
                    block.header.state_root
                ));
            }
            let receipts = self
                .ref_store
                .get_receipts_for_block_sync(&block_hash)
                .map_err(|e| format!("ref_store receipts competing {idx}: {e}"))?;
            let (computed_rr, computed_bloom) =
                compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto)
                    .map_err(|e| format!("receipts have no root: {e}"))?;
            if computed_rr != block.header.receipts_root
                || computed_bloom != block.header.logs_bloom
            {
                return Err(format!(
                    "competing candidate {idx} receipts/bloom parity mismatch vs ref_chain"
                ));
            }
            let accounts =
                read_watched_accounts(&self.ref_store, block_hash, &self.watched_accounts)?;
            let storage = read_watched_storage(
                &self.ref_store,
                block.header.state_root,
                &self.watched_slots,
            )?;
            if &storage != slot_model.slots() {
                return Err(format!(
                    "competing candidate {idx} storage diverged from IndependentSlotModel (possible cross-candidate leak!):\n  ethrex={storage:?}\n  model={:?}",
                    slot_model.slots()
                ));
            }

            let rec = OracleBlockRecord {
                hash: block_hash,
                parent_hash,
                number: block.header.number,
                timestamp: block.header.timestamp,
                state_root: block.header.state_root,
                receipts_root: block.header.receipts_root,
                logs_bloom: block.header.logs_bloom,
                gas_used: block.header.gas_used,
                accounts,
                storage,
                block: block.clone(),
            };
            oracle.blocks.insert(block_hash, rec);
            self.nonces_at.insert(block_hash, nonces);
            self.slot_models_at.insert(block_hash, slot_model);
        }

        // Register losing candidate B as a real competing orphan tip!
        oracle.stale_tips.push(cand_b.hash());

        Ok((cand_a, cand_b))
    }

    /// Creates a cryptographically mutated INVALID block extending `parent_hash`
    /// without inserting it into the valid `oracle` or `ref_store`.
    pub fn build_invalid_child_block(
        &mut self,
        parent_hash: H256,
        mutation: InvalidMutation,
        rng: &mut VoprRng,
        oracle: &ReferenceOracle,
    ) -> Result<Block, String> {
        let parent_rec = oracle
            .blocks
            .get(&parent_hash)
            .ok_or_else(|| format!("unknown parent for invalid block {parent_hash:#x}"))?;
        let nonces = self
            .nonces_at
            .get(&parent_hash)
            .copied()
            .ok_or_else(|| format!("missing nonces for {parent_hash:#x}"))?;
        let chain_id = self.genesis.config.chain_id;

        let sender = &self.accounts[0];
        let tx = sender.sign_eip1559(
            chain_id,
            nonces[0],
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 7, rng.gen_inclusive(1, 0xfff)),
            500_000,
        );

        self.fork_salt = self.fork_salt.wrapping_add(1);
        let mut random_bytes = [0u8; 32];
        random_bytes[..8].copy_from_slice(&self.fork_salt.to_be_bytes());
        random_bytes[16..24].copy_from_slice(&0xbad0_0bad_u64.to_be_bytes());
        let args = BuildPayloadArgs {
            parent: parent_hash,
            timestamp: parent_rec.timestamp + 12,
            fee_recipient: FEE_RECIPIENT,
            random: H256::from(random_bytes),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::repeat_byte(0xee)),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };

        let template = create_payload(&args, &self.ref_store, Bytes::new())
            .map_err(|e| format!("create_payload for invalid block: {e}"))?;
        let mut block = self
            .ref_chain
            .build_payload_with_transactions(template, vec![tx])
            .map_err(|e| format!("build_payload for invalid block: {e}"))?
            .payload;

        match mutation {
            InvalidMutation::CorruptStateRoot => {
                block.header.state_root.0[0] ^= 0x01;
            }
            InvalidMutation::CorruptReceiptsRoot => {
                block.header.receipts_root.0[0] ^= 0x01;
            }
            InvalidMutation::CorruptLogsBloom => {
                block.header.logs_bloom.0[0] ^= 0x01;
            }
            InvalidMutation::CorruptTransactionsRoot => {
                block.header.transactions_root.0[0] ^= 0x01;
            }
            InvalidMutation::ExcessGasUsed => {
                block.header.gas_used = block.header.gas_limit.saturating_add(1);
            }
        }
        Ok(block)
    }

    /// Builds a real valid snap-sync Merkle-Patricia account range proof from `state_root`,
    /// verifies that production `ethrex_trie::verify_range` accepts the clean proof, and
    /// returns `(valid_proof, corrupted_proof)` where `corrupted_proof` has a 1-bit flip
    /// inside an edge proof node or leaf value!
    pub fn build_malformed_account_range_proof(
        &self,
        state_root: H256,
        corrupt_value: bool,
    ) -> Result<(AccountRangeProof, AccountRangeProof), String> {
        let mut leaves = collect_state_leaves(&self.ref_store, state_root);
        leaves.sort_by_key(|(k, _, _)| *k);
        if leaves.len() < 3 {
            return Err("state trie needs >= 3 leaves to build range proof".to_string());
        }

        let mut trie = Trie::new_temp();
        for (hashed_addr, acct_state, _) in &leaves {
            trie.insert(hashed_addr.as_bytes().to_vec(), acct_state.encode_to_vec())
                .map_err(|e| format!("insert range proof leaf: {e}"))?;
        }
        let rebuilt_root = trie.hash_no_commit(&NativeCrypto);
        if rebuilt_root != state_root {
            return Err(format!(
                "range proof trie root mismatch: {rebuilt_root:#x} != {state_root:#x}"
            ));
        }

        // Take a proper sub-range `[0..mid]` so non-empty edge proofs are required!
        let mid = leaves.len() / 2;
        let sub = &leaves[..mid];
        let keys: Vec<H256> = sub.iter().map(|(k, _, _)| *k).collect();
        let values: Vec<Vec<u8>> = sub.iter().map(|(_, a, _)| a.encode_to_vec()).collect();
        let left_bound = H256::zero();
        let mut proof_nodes = trie
            .get_proof(left_bound.as_bytes())
            .map_err(|e| format!("get left edge proof: {e}"))?;
        let right_key = keys
            .last()
            .copied()
            .ok_or_else(|| "empty range keys".to_string())?;
        let right_proof = trie
            .get_proof(right_key.as_bytes())
            .map_err(|e| format!("get right edge proof: {e}"))?;
        for node in right_proof {
            if !proof_nodes.contains(&node) {
                proof_nodes.push(node);
            }
        }

        // Positive control: production `ethrex_trie::verify_range` MUST accept the clean proof!
        verify_range(state_root, &left_bound, &keys, &values, &proof_nodes)
            .map_err(|e| format!("clean account range proof failed verify_range: {e}"))?;

        let valid = AccountRangeProof {
            root: state_root,
            left_bound,
            keys,
            values,
            proof_nodes,
        };

        let mut corrupted = valid.clone();
        if corrupt_value {
            if let Some(first_val) = corrupted.values.first_mut()
                && !first_val.is_empty()
            {
                let idx = first_val.len() - 1;
                first_val[idx] ^= 0x01;
            }
        } else if let Some(first_node) = corrupted.proof_nodes.first_mut()
            && !first_node.is_empty()
        {
            let idx = first_node.len() / 2;
            first_node[idx] ^= 0x01;
        }

        Ok((valid, corrupted))
    }
}

/// Reads every watched account's `AccountInfo` directly from `store` at `block_hash`.
pub fn read_watched_accounts(
    store: &Store,
    block_hash: H256,
    watched_accounts: &[Address],
) -> Result<BTreeMap<Address, Option<AccountInfo>>, String> {
    let mut out = BTreeMap::new();
    for &addr in watched_accounts {
        let info = store
            .get_account_info_by_hash(block_hash, addr)
            .map_err(|e| format!("get_account_info_by_hash({block_hash:#x}, {addr:#x}): {e}"))?;
        out.insert(addr, info);
    }
    Ok(out)
}

/// Reads every watched `(address, slot)` directly from `store` at `state_root`.
pub fn read_watched_storage(
    store: &Store,
    state_root: H256,
    watched_slots: &[(Address, H256)],
) -> Result<BTreeMap<(Address, H256), Option<U256>>, String> {
    let mut out = BTreeMap::new();
    for &(addr, slot) in watched_slots {
        let val = store
            .get_storage_at_root(state_root, addr, slot)
            .map_err(|e| {
                format!("get_storage_at_root({state_root:#x}, {addr:#x}, {slot:#x}): {e}")
            })?;
        out.insert((addr, slot), val);
    }
    Ok(out)
}
