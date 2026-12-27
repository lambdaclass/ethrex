#![forbid(unsafe_code)]

//! Engine API & Fork-Choice Adversarial Consensus Suite (`P0.C4`).
//!
//! Exercises `engine_newPayloadV3`/`V4`, `engine_forkchoiceUpdatedV3`, and
//! `engine_getPayloadV3`/`V4` end-to-end across BOTH `EngineType::InMemory` AND
//! `EngineType::EthrexDbPureRust` (Format v6), asserting exact Engine API spec
//! compliance and bit-identical consensus state (`state_root`, canonical chain,
//! receipts, `safe`/`finalized` markers, `latestValidHash`, `FlatStateCache`
//! coherence, and JSON-RPC error codes):
//!
//! 1. Multi-branch & deep reorgs (`A1->A2->A3` -> `B1->B2->B3->B4` -> back to `A3`)
//!    plus clean `EthrexDbHybrid` shutdown & cold restart equivalence.
//! 2. `INVALID` block mutations (bad `state_root`, bad `receipts_root`, bad `gas_used`,
//!    invalid tx, mismatched `block_hash`) and transitive `INVALID` ancestor propagation
//!    (`X -> X_child -> X_grandchild`) across both `newPayloadV4` and `forkchoiceUpdatedV3`.
//! 3. Invalid `ForkchoiceState` (`-38002`) & `PayloadAttributes` (`-38003`) edge cases,
//!    unknown head (`SYNCING`), finalized-ancestor reaffirmation (execution-apis PR 786),
//!    and `FCU(with attrs) -> getPayloadV4 -> newPayloadV4 -> FCU` round-trip.
//! 4. Idempotent / duplicate `newPayload` (canonical & side-branch), out-of-order orphan
//!    block (`SYNCING`) followed by missing parent + FCU catchup, and deterministic
//!    concurrent `newPayloadV4` + `forkchoiceUpdatedV3` via `ExecutorGate`.
//! 5. Cancun-only `engine_newPayloadV3` + `engine_getPayloadV3` reorg equivalence and
//!    strict `-38005 Unsupported fork` boundary checks (`V4` on Cancun, `V3` on Prague).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_common::types::requests::EncodedRequests;
use ethrex_common::types::{
    AccountInfo, Block, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis, GenesisAccount,
    Receipt, Transaction, Withdrawal, compute_receipts_root_and_logs_bloom,
    compute_transactions_root,
};
use ethrex_common::{Address, Bloom, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_rpc::RpcHandler;
use ethrex_rpc::engine::fork_choice::ForkChoiceUpdatedV3;
use ethrex_rpc::engine::payload::{
    GetPayloadV3Request, GetPayloadV4Request, NewPayloadV3Request, NewPayloadV4Request,
};
use ethrex_rpc::test_utils::{
    ExecutorGate, TestContext, context_without_p2p, default_context_with_gated_executor,
    dummy_sync_manager, is_payload_in_flight,
};
use ethrex_rpc::types::fork_choice::{ForkChoiceResponse, ForkChoiceState, PayloadAttributesV3};
use ethrex_rpc::types::payload::{
    ExecutionPayload, ExecutionPayloadResponse, PayloadStatus, PayloadValidationStatus,
};
use ethrex_rpc::utils::{RpcErr, RpcErrorMetadata};
use ethrex_soundness_backend_equiv::{CODE_FACTORY_ADDR, code_factory_code};
use ethrex_soundness_parallel_equiv::{
    STORAGE_RW_ADDR, TestAccount, assert_flat_cache_matches_store_non_vacuously,
    build_test_genesis, derive_create_address, encode_storage_rw_call,
};
use ethrex_storage::{EngineType, Store, StoreConfig};
use tempfile::TempDir;

const BRANCH_A_FEE_RECIPIENT: Address = Address::repeat_byte(0xa0);
const BRANCH_B_FEE_RECIPIENT: Address = Address::repeat_byte(0xb0);
const BRANCH_C_FEE_RECIPIENT: Address = Address::repeat_byte(0xc0);
const WITHDRAWAL_ADDR_A: Address = Address::repeat_byte(0x9a);
const WITHDRAWAL_ADDR_B: Address = Address::repeat_byte(0x9b);

#[derive(Debug, Clone, PartialEq, Eq)]
struct EngineStateSnapshot {
    head_number: u64,
    head_hash: H256,
    state_root: H256,
    transactions_root: H256,
    receipts_root: H256,
    logs_bloom: Bloom,
    gas_used: u64,
    safe_number: Option<u64>,
    finalized_number: Option<u64>,
    canonical_hashes: Vec<(u64, Option<H256>)>,
    head_receipts: Vec<Receipt>,
    accounts: BTreeMap<Address, Option<AccountInfo>>,
    storage: BTreeMap<(Address, H256), Option<U256>>,
}

struct BackendNode {
    label: &'static str,
    _dir: TempDir,
    ctx: TestContext,
    gate: Option<ExecutorGate>,
}

struct DualBackendHarness {
    serial_mpt: BackendNode,
    ethrexdb: BackendNode,
}

fn small_store_config() -> StoreConfig {
    StoreConfig {
        history_cache_size: 32 * 1024 * 1024,
        ..Default::default()
    }
}

fn build_prague_engine_genesis(accounts: &[TestAccount]) -> Genesis {
    let mut genesis = build_test_genesis("fixtures/genesis/execution-api.json", accounts);
    genesis.alloc.insert(
        CODE_FACTORY_ADDR,
        GenesisAccount {
            code: code_factory_code(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 1,
        },
    );
    genesis
}

fn build_cancun_only_genesis(accounts: &[TestAccount]) -> Genesis {
    let mut genesis = build_prague_engine_genesis(accounts);
    // Keep Cancun active from genesis while pushing Prague/Osaka/Amsterdam far into the future.
    genesis.config.cancun_time = Some(0);
    genesis.config.prague_time = Some(2_000_000_000);
    genesis.config.osaka_time = None;
    genesis.config.bpo1_time = None;
    genesis.config.bpo2_time = None;
    genesis.config.bpo3_time = None;
    genesis.config.bpo4_time = None;
    genesis.config.bpo5_time = None;
    genesis.config.amsterdam_time = None;
    genesis
}

impl BackendNode {
    async fn open(label: &'static str, engine: EngineType, genesis: &Genesis, gated: bool) -> Self {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{label}: tempdir: {e}"));
        let mut store = Store::new_with_config(dir.path(), engine, small_store_config())
            .unwrap_or_else(|e| panic!("{label}: open store: {e}"));
        store
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("{label}: add_initial_state: {e}"));
        let (ctx, gate) = if gated {
            let (c, g) = default_context_with_gated_executor(store).await;
            (c, Some(g))
        } else {
            let mut c = context_without_p2p(store);
            c.syncer = Some(Arc::new(dummy_sync_manager().await));
            (c, None)
        };
        Self {
            label,
            _dir: dir,
            ctx,
            gate,
        }
    }

    async fn new_payload_v4(
        &self,
        block: &Block,
        execution_requests: Vec<EncodedRequests>,
    ) -> Result<PayloadStatus, RpcErr> {
        let req = NewPayloadV4Request {
            payload: ExecutionPayload::from_block(block.clone(), None),
            expected_blob_versioned_hashes: vec![],
            parent_beacon_block_root: block.header.parent_beacon_block_root.unwrap_or_default(),
            execution_requests,
        };
        let value = req.handle((*self.ctx).clone()).await?;
        let status: PayloadStatus = serde_json::from_value(value)
            .unwrap_or_else(|e| panic!("{}: decode PayloadStatus: {e}", self.label));
        Ok(status)
    }

    async fn new_payload_v4_raw(
        &self,
        payload: ExecutionPayload,
        parent_beacon_block_root: H256,
        execution_requests: Vec<EncodedRequests>,
    ) -> Result<PayloadStatus, RpcErr> {
        let req = NewPayloadV4Request {
            payload,
            expected_blob_versioned_hashes: vec![],
            parent_beacon_block_root,
            execution_requests,
        };
        let value = req.handle((*self.ctx).clone()).await?;
        let status: PayloadStatus = serde_json::from_value(value)
            .unwrap_or_else(|e| panic!("{}: decode PayloadStatus: {e}", self.label));
        Ok(status)
    }

    async fn new_payload_v3(&self, block: &Block) -> Result<PayloadStatus, RpcErr> {
        let req = NewPayloadV3Request {
            payload: ExecutionPayload::from_block(block.clone(), None),
            expected_blob_versioned_hashes: vec![],
            parent_beacon_block_root: block.header.parent_beacon_block_root.unwrap_or_default(),
        };
        let value = req.handle((*self.ctx).clone()).await?;
        let status: PayloadStatus = serde_json::from_value(value)
            .unwrap_or_else(|e| panic!("{}: decode PayloadStatus: {e}", self.label));
        Ok(status)
    }

    async fn fcu_v3(
        &self,
        head: H256,
        safe: H256,
        finalized: H256,
        attrs: Option<PayloadAttributesV3>,
    ) -> Result<ForkChoiceResponse, RpcErr> {
        let req = ForkChoiceUpdatedV3 {
            fork_choice_state: ForkChoiceState {
                head_block_hash: head,
                safe_block_hash: safe,
                finalized_block_hash: finalized,
            },
            payload_attributes: attrs,
            payload_attributes_error: None,
        };
        let value = req.handle((*self.ctx).clone()).await?;
        let resp: ForkChoiceResponse = serde_json::from_value(value)
            .unwrap_or_else(|e| panic!("{}: decode ForkChoiceResponse: {e}", self.label));
        Ok(resp)
    }

    async fn get_payload_v4(&self, payload_id: u64) -> Result<ExecutionPayloadResponse, RpcErr> {
        let value = GetPayloadV4Request { payload_id }
            .handle((*self.ctx).clone())
            .await?;
        let resp: ExecutionPayloadResponse = serde_json::from_value(value)
            .unwrap_or_else(|e| panic!("{}: decode ExecutionPayloadResponse: {e}", self.label));
        Ok(resp)
    }

    async fn get_payload_v3(&self, payload_id: u64) -> Result<ExecutionPayloadResponse, RpcErr> {
        let value = GetPayloadV3Request { payload_id }
            .handle((*self.ctx).clone())
            .await?;
        let resp: ExecutionPayloadResponse = serde_json::from_value(value)
            .unwrap_or_else(|e| panic!("{}: decode ExecutionPayloadResponse: {e}", self.label));
        Ok(resp)
    }

    async fn capture_snapshot(
        &self,
        max_height_probe: u64,
        watched_accounts: &[Address],
        watched_slots: &[(Address, H256)],
    ) -> EngineStateSnapshot {
        let store = &self.ctx.storage;
        store
            .wait_for_persistence_idle()
            .await
            .unwrap_or_else(|e| panic!("{}: wait_for_persistence_idle: {e}", self.label));

        let head_number = store
            .get_latest_block_number()
            .unwrap_or_else(|e| panic!("{}: get_latest_block_number: {e}", self.label));
        let head_hash = store
            .get_canonical_block_hash_sync(head_number)
            .unwrap_or_else(|e| panic!("{}: get_canonical_block_hash_sync: {e}", self.label))
            .unwrap_or_else(|| panic!("{}: canonical hash missing at {head_number}", self.label));
        let head_header = store
            .get_block_header_by_hash(head_hash)
            .unwrap_or_else(|e| panic!("{}: get_block_header_by_hash: {e}", self.label))
            .unwrap_or_else(|| panic!("{}: header missing for {head_hash:#x}", self.label));
        let head_body = store
            .get_block_body_by_hash(head_hash)
            .await
            .unwrap_or_else(|e| panic!("{}: get_block_body_by_hash: {e}", self.label))
            .unwrap_or_else(|| panic!("{}: body missing for {head_hash:#x}", self.label));

        let computed_txs_root = compute_transactions_root(&head_body.transactions, &NativeCrypto);
        assert_eq!(
            computed_txs_root, head_header.transactions_root,
            "{}: recomputed transactions_root mismatch at height {head_number}",
            self.label
        );

        let head_receipts = store
            .get_receipts_for_block(&head_hash)
            .await
            .unwrap_or_else(|e| panic!("{}: get_receipts_for_block: {e}", self.label));
        if head_number > 0 {
            let (computed_receipts_root, computed_logs_bloom) =
                compute_receipts_root_and_logs_bloom(&head_receipts, &NativeCrypto);
            assert_eq!(
                computed_receipts_root, head_header.receipts_root,
                "{}: recomputed receipts_root mismatch at height {head_number}",
                self.label
            );
            assert_eq!(
                computed_logs_bloom, head_header.logs_bloom,
                "{}: recomputed logs_bloom mismatch at height {head_number}",
                self.label
            );
        }

        let safe_number = store
            .get_safe_block_number()
            .await
            .unwrap_or_else(|e| panic!("{}: get_safe_block_number: {e}", self.label));
        let finalized_number = store
            .get_finalized_block_number()
            .await
            .unwrap_or_else(|e| panic!("{}: get_finalized_block_number: {e}", self.label));

        let mut canonical_hashes = Vec::with_capacity((max_height_probe + 1) as usize);
        for h in 0..=max_height_probe {
            let ch = store
                .get_canonical_block_hash_sync(h)
                .unwrap_or_else(|e| panic!("{}: canonical hash at {h}: {e}", self.label));
            canonical_hashes.push((h, ch));
        }

        let mut accounts = BTreeMap::new();
        for &addr in watched_accounts {
            let info = store
                .get_account_info(head_number, addr)
                .await
                .unwrap_or_else(|e| panic!("{}: get_account_info({addr:#x}): {e}", self.label));
            accounts.insert(addr, info);
        }
        let mut storage = BTreeMap::new();
        for &(addr, slot) in watched_slots {
            let val = store
                .get_storage_at(head_number, addr, slot)
                .unwrap_or_else(|e| {
                    panic!("{}: get_storage_at({addr:#x}, {slot:#x}): {e}", self.label)
                });
            storage.insert((addr, slot), val);
        }

        // Verify FlatStateCache coherence: FlatStateCache follows the last executed branch tip
        // (`tip_hash`, which may be a valid side-branch block until a new block extends the
        // canonical head). Whenever `tip` is `Some(tip_hash)`, that block must exist in `store`
        // and EVERY resident account and storage slot must agree bit-for-bit with `tip_hash`'s
        // authoritative `state_root` (zero torn or stale cross-fork entries).
        let flat = self.ctx.blockchain.flat_state_cache();
        flat.settle();
        let mut cached_accounts = BTreeMap::new();
        let mut cached_slots = BTreeMap::new();
        let tip = flat.for_each_entry(
            |addr, state| {
                cached_accounts.insert(addr, state);
            },
            |addr, key, val| {
                cached_slots.insert((addr, key), val);
            },
        );
        if let Some(tip_hash) = tip {
            let tip_header = store
                .get_block_header_by_hash(tip_hash)
                .unwrap_or_else(|e| panic!("{}: read tip header {tip_hash:#x}: {e}", self.label))
                .unwrap_or_else(|| {
                    panic!(
                        "{}: FlatStateCache tip {tip_hash:#x} does not exist in store",
                        self.label
                    )
                });
            // On EthrexDbHybrid, the inline-Merkle v2 state tree holds the reconciled canonical
            // branch while FlatStateCache's tip may still sit on a recently executed side branch
            // until the next block extends canonical head. Whenever `tip_hash`'s state root is
            // currently readable from `store` (always true when `tip_hash == head_hash` and always
            // true on in-memory MPT within layer retention), verify EVERY resident entry bit-for-bit.
            let tip_state_available = tip_hash == head_hash
                || store
                    .has_state_root(tip_header.state_root)
                    .unwrap_or_else(|e| {
                        panic!(
                            "{}: has_state_root({:#x}) failed: {e}",
                            self.label, tip_header.state_root
                        )
                    });
            if tip_state_available {
                for (&addr, &cached_state) in &cached_accounts {
                    let stored_state = store
                        .get_account_state_by_root(tip_header.state_root, addr)
                        .unwrap_or_else(|e| panic!("{}: account state {addr:#x}: {e}", self.label))
                        .unwrap_or_default();
                    assert_eq!(
                        cached_state, stored_state,
                        "{}: FlatStateCache account mismatch for {addr:#x} at tip {tip_hash:#x}",
                        self.label
                    );
                }
                for (&(addr, key), &cached_val) in &cached_slots {
                    let stored_val = store
                        .get_storage_at_root(tip_header.state_root, addr, key)
                        .unwrap_or_else(|e| {
                            panic!("{}: storage slot {addr:#x}[{key:#x}]: {e}", self.label)
                        })
                        .unwrap_or_default();
                    assert_eq!(
                        cached_val, stored_val,
                        "{}: FlatStateCache slot mismatch for {addr:#x}[{key:#x}] at tip {tip_hash:#x}",
                        self.label
                    );
                }
            }
        } else {
            assert_eq!(
                flat.usage().0,
                0,
                "{}: FlatStateCache tip is None yet reports non-zero entry usage",
                self.label
            );
            assert!(
                cached_accounts.is_empty() && cached_slots.is_empty(),
                "{}: FlatStateCache tip is None yet contains residual entries",
                self.label
            );
        }

        EngineStateSnapshot {
            head_number,
            head_hash,
            state_root: head_header.state_root,
            transactions_root: head_header.transactions_root,
            receipts_root: head_header.receipts_root,
            logs_bloom: head_header.logs_bloom,
            gas_used: head_header.gas_used,
            safe_number,
            finalized_number,
            canonical_hashes,
            head_receipts,
            accounts,
            storage,
        }
    }
}

impl DualBackendHarness {
    async fn new(genesis: &Genesis, gated: bool) -> Self {
        let serial_mpt =
            BackendNode::open("in-memory MPT", EngineType::InMemory, genesis, gated).await;
        let ethrexdb = BackendNode::open(
            "EthrexDbHybrid",
            EngineType::EthrexDbPureRust,
            genesis,
            gated,
        )
        .await;
        assert!(
            ethrexdb.ctx.storage.is_inline_merkle_v2(),
            "EthrexDbHybrid node must run inline-Merkle v2 (Format v6)"
        );
        Self {
            serial_mpt,
            ethrexdb,
        }
    }

    async fn new_payload_v4_both(
        &self,
        block: &Block,
        execution_requests: Vec<EncodedRequests>,
    ) -> PayloadStatus {
        let r = self
            .serial_mpt
            .new_payload_v4(block, execution_requests.clone())
            .await
            .unwrap_or_else(|e| panic!("in-memory MPT new_payload_v4 unexpected RpcErr: {e:?}"));
        let e = self
            .ethrexdb
            .new_payload_v4(block, execution_requests)
            .await
            .unwrap_or_else(|e| panic!("EthrexDbHybrid new_payload_v4 unexpected RpcErr: {e:?}"));
        assert_payload_status_parity(&r, &e, "new_payload_v4");
        e
    }

    async fn new_payload_v3_both(&self, block: &Block) -> PayloadStatus {
        let r = self
            .serial_mpt
            .new_payload_v3(block)
            .await
            .unwrap_or_else(|e| panic!("in-memory MPT new_payload_v3 unexpected RpcErr: {e:?}"));
        let e = self
            .ethrexdb
            .new_payload_v3(block)
            .await
            .unwrap_or_else(|e| panic!("EthrexDbHybrid new_payload_v3 unexpected RpcErr: {e:?}"));
        assert_payload_status_parity(&r, &e, "new_payload_v3");
        e
    }

    async fn fcu_v3_both(
        &self,
        head: H256,
        safe: H256,
        finalized: H256,
        attrs: Option<PayloadAttributesV3>,
    ) -> ForkChoiceResponse {
        let attrs_clone = attrs.as_ref().map(|a| PayloadAttributesV3 {
            timestamp: a.timestamp,
            prev_randao: a.prev_randao,
            suggested_fee_recipient: a.suggested_fee_recipient,
            withdrawals: a.withdrawals.clone(),
            parent_beacon_block_root: a.parent_beacon_block_root,
        });
        let r = self
            .serial_mpt
            .fcu_v3(head, safe, finalized, attrs_clone)
            .await
            .unwrap_or_else(|e| panic!("in-memory MPT fcu_v3 unexpected RpcErr: {e:?}"));
        let e = self
            .ethrexdb
            .fcu_v3(head, safe, finalized, attrs)
            .await
            .unwrap_or_else(|e| panic!("EthrexDbHybrid fcu_v3 unexpected RpcErr: {e:?}"));
        assert_payload_status_parity(&r.payload_status, &e.payload_status, "fcu_v3");
        assert_eq!(
            r.payload_id.is_some(),
            e.payload_id.is_some(),
            "in-memory MPT vs EthrexDbHybrid payloadId presence diverged"
        );
        e
    }

    async fn assert_snapshot_parity(
        &self,
        stage: &str,
        max_height_probe: u64,
        watched_accounts: &[Address],
        watched_slots: &[(Address, H256)],
    ) -> EngineStateSnapshot {
        let r = self
            .serial_mpt
            .capture_snapshot(max_height_probe, watched_accounts, watched_slots)
            .await;
        let e = self
            .ethrexdb
            .capture_snapshot(max_height_probe, watched_accounts, watched_slots)
            .await;
        assert_eq!(
            r, e,
            "in-memory MPT vs EthrexDbHybrid EngineStateSnapshot diverged at stage '{stage}'"
        );
        e
    }
}

fn assert_payload_status_parity(serial_mpt: &PayloadStatus, ethrexdb: &PayloadStatus, op: &str) {
    assert_eq!(
        serial_mpt.status, ethrexdb.status,
        "{op}: status diverged (in-memory MPT={:?}, EthrexDbHybrid={:?})",
        serial_mpt.status, ethrexdb.status
    );
    assert_eq!(
        serial_mpt.latest_valid_hash, ethrexdb.latest_valid_hash,
        "{op}: latestValidHash diverged (in-memory MPT={:?}, EthrexDbHybrid={:?})",
        serial_mpt.latest_valid_hash, ethrexdb.latest_valid_hash
    );
    assert_eq!(
        serial_mpt.validation_error.is_some(),
        ethrexdb.validation_error.is_some(),
        "{op}: validationError presence diverged (in-memory MPT={:?}, EthrexDbHybrid={:?})",
        serial_mpt.validation_error,
        ethrexdb.validation_error
    );
}

fn assert_rpc_err_code<T: std::fmt::Debug>(
    result: Result<T, RpcErr>,
    expected_code: i32,
    label: &str,
) {
    match result {
        Err(err) => {
            let meta = RpcErrorMetadata::from(err);
            assert_eq!(
                meta.code, expected_code,
                "{label}: expected JSON-RPC error code {expected_code}, got {} ({})",
                meta.code, meta.message
            );
        }
        Ok(val) => panic!("{label}: expected JSON-RPC error code {expected_code}, got Ok({val:?})"),
    }
}

fn slot_key(slot: u64) -> H256 {
    H256::from_low_u64_be(slot)
}

/// Builds a linear chain of valid blocks from `genesis` (optionally extending an existing
/// prefix of blocks `prefix`) using an isolated in-memory builder store.
async fn build_chain_blocks(
    genesis: &Genesis,
    prefix: &[Block],
    branch_tag: u8,
    fee_recipient: Address,
    withdrawal_addr: Address,
    txs_per_block: Vec<Vec<Transaction>>,
) -> Vec<Block> {
    let mut store = Store::new("", EngineType::InMemory)
        .unwrap_or_else(|e| panic!("in-memory builder store: {e}"));
    store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("builder add_initial_state: {e}"));
    let bc = Blockchain::default_with_store(store.clone());

    let mut parent = store
        .get_block_header(0)
        .unwrap_or_else(|e| panic!("read genesis header: {e}"))
        .unwrap_or_else(|| panic!("genesis header missing"));

    for pre in prefix {
        bc.add_block_pipeline(pre.clone(), None)
            .unwrap_or_else(|e| panic!("builder apply prefix block {}: {e}", pre.header.number));
        store
            .forkchoice_update(
                vec![(pre.header.number, pre.hash())],
                pre.header.number,
                pre.hash(),
                None,
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("builder fcu prefix: {e}"));
        parent = pre.header.clone();
    }

    let mut built = Vec::with_capacity(txs_per_block.len());
    for (idx, txs) in txs_per_block.into_iter().enumerate() {
        let step = u8::try_from(idx + 1).unwrap_or(255);
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 12,
            fee_recipient,
            random: H256::repeat_byte(branch_tag.wrapping_mul(17).wrapping_add(step)),
            withdrawals: Some(vec![Withdrawal {
                index: u64::from(branch_tag) * 100 + idx as u64,
                validator_index: u64::from(branch_tag),
                address: withdrawal_addr,
                amount: 1_000_000 + idx as u64,
            }]),
            beacon_root: Some(H256::repeat_byte(
                0x80u8
                    .wrapping_add(branch_tag.wrapping_mul(11))
                    .wrapping_add(step),
            )),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let tpl = create_payload(&args, &store, Bytes::new())
            .unwrap_or_else(|e| panic!("create_payload step {step}: {e}"));
        let block = bc
            .build_payload_with_transactions(tpl, txs)
            .unwrap_or_else(|e| panic!("build_payload_with_transactions step {step}: {e}"))
            .payload;
        bc.add_block_pipeline(block.clone(), None)
            .unwrap_or_else(|e| panic!("builder add_block_pipeline step {step}: {e}"));
        store
            .forkchoice_update(
                vec![(block.header.number, block.hash())],
                block.header.number,
                block.hash(),
                None,
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("builder fcu step {step}: {e}"));
        parent = block.header.clone();
        built.push(block);
    }
    built
}

fn recompute_block_hash(block: &mut Block) {
    block.header.hash = Default::default();
    let _ = block.hash();
}

/// 1. Multi-branch & deep reorgs (`A1->A2->A3` -> `B1->B2->B3->B4` -> back to `A3`)
///    across BOTH `in-memory MPT` and `EthrexDbHybrid` v6, verifying canonical hashes,
///    receipt lookups, `state_root`, `FlatStateCache` coherence (zero stale slots/accounts
///    from reverted forks), `safe`/`finalized` markers, and clean cold-restart parity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0c4_multi_branch_and_deep_reorg_memory_vs_ethrexdb_equivalence() {
    let s0 = TestAccount::from_seed_byte(1);
    let s1 = TestAccount::from_seed_byte(2);
    let accounts = [s0.clone(), s1.clone()];
    let genesis = build_prague_engine_genesis(&accounts);
    let chain_id = genesis.config.chain_id;
    let deployed_on_a = derive_create_address(CODE_FACTORY_ADDR, 1);

    // Branch A: A1 -> A2 -> A3 (writes slots 1, 2, 3 and deploys a contract via CODE_FACTORY_ADDR on A2).
    let branch_a = build_chain_blocks(
        &genesis,
        &[],
        1,
        BRANCH_A_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_A,
        vec![
            vec![s0.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 1, 0xaa01),
                500_000,
            )],
            vec![
                s0.sign_eip1559(
                    chain_id,
                    1,
                    STORAGE_RW_ADDR,
                    U256::zero(),
                    encode_storage_rw_call(0, 2, 0xaa02),
                    500_000,
                ),
                s1.sign_eip1559(
                    chain_id,
                    0,
                    CODE_FACTORY_ADDR,
                    U256::zero(),
                    vec![0u8; 32],
                    1_000_000,
                ),
            ],
            vec![s0.sign_eip1559(
                chain_id,
                2,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 3, 0xaa03),
                500_000,
            )],
        ],
    )
    .await;

    // Branch B: B1 -> B2 -> B3 -> B4 from genesis (writes slots 1=0xbb01, 4=0xbb04; NEVER writes slot 2 or 3,
    // NEVER deploys `deployed_on_a`).
    let branch_b = build_chain_blocks(
        &genesis,
        &[],
        2,
        BRANCH_B_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_B,
        vec![
            vec![s0.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 1, 0xbb01),
                500_000,
            )],
            vec![s1.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 4, 0xbb02),
                500_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                1,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 4, 0xbb03),
                500_000,
            )],
            vec![s1.sign_eip1559(
                chain_id,
                1,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 4, 0xbb04),
                500_000,
            )],
        ],
    )
    .await;

    let watched_accounts = vec![
        s0.address,
        s1.address,
        STORAGE_RW_ADDR,
        CODE_FACTORY_ADDR,
        deployed_on_a,
        BRANCH_A_FEE_RECIPIENT,
        BRANCH_B_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_A,
        WITHDRAWAL_ADDR_B,
    ];
    let watched_slots = vec![
        (STORAGE_RW_ADDR, slot_key(1)),
        (STORAGE_RW_ADDR, slot_key(2)),
        (STORAGE_RW_ADDR, slot_key(3)),
        (STORAGE_RW_ADDR, slot_key(4)),
    ];

    let harness = DualBackendHarness::new(&genesis, false).await;

    // 1) Import and canonicalize Branch A (A1 -> A2 -> A3) with safe=A2, finalized=A1.
    for block in &branch_a {
        let status = harness.new_payload_v4_both(block, vec![]).await;
        assert_eq!(status.status, PayloadValidationStatus::Valid);
        assert_eq!(status.latest_valid_hash, Some(block.hash()));
    }
    let fcu_a3 = harness
        .fcu_v3_both(
            branch_a[2].hash(),
            branch_a[1].hash(),
            branch_a[0].hash(),
            None,
        )
        .await;
    assert_eq!(fcu_a3.payload_status.status, PayloadValidationStatus::Valid);
    assert_eq!(
        fcu_a3.payload_status.latest_valid_hash,
        Some(branch_a[2].hash())
    );
    let snap_a3 = harness
        .assert_snapshot_parity("canonical A3", 4, &watched_accounts, &watched_slots)
        .await;
    assert_eq!(snap_a3.head_number, 3);
    assert_eq!(snap_a3.head_hash, branch_a[2].hash());
    assert_eq!(snap_a3.safe_number, Some(2));
    assert_eq!(snap_a3.finalized_number, Some(1));
    assert_eq!(
        snap_a3.storage.get(&(STORAGE_RW_ADDR, slot_key(1))),
        Some(&Some(U256::from(0xaa01u64)))
    );
    assert_eq!(
        snap_a3.storage.get(&(STORAGE_RW_ADDR, slot_key(2))),
        Some(&Some(U256::from(0xaa02u64)))
    );
    assert_eq!(
        snap_a3.storage.get(&(STORAGE_RW_ADDR, slot_key(3))),
        Some(&Some(U256::from(0xaa03u64)))
    );
    assert_eq!(
        snap_a3.storage.get(&(STORAGE_RW_ADDR, slot_key(4))),
        Some(&None)
    );
    assert!(
        snap_a3
            .accounts
            .get(&deployed_on_a)
            .and_then(|o| o.as_ref())
            .is_some(),
        "contract deployed on A2 must exist at canonical A3"
    );

    // 2) Submit competing Branch B (B1 -> B2 -> B3 -> B4) as side-chain payloads, then reorg!
    for block in &branch_b {
        let status = harness.new_payload_v4_both(block, vec![]).await;
        assert_eq!(status.status, PayloadValidationStatus::Valid);
        assert_eq!(status.latest_valid_hash, Some(block.hash()));
    }
    let fcu_b4 = harness
        .fcu_v3_both(
            branch_b[3].hash(),
            branch_b[1].hash(),
            branch_b[0].hash(),
            None,
        )
        .await;
    assert_eq!(fcu_b4.payload_status.status, PayloadValidationStatus::Valid);
    assert_eq!(
        fcu_b4.payload_status.latest_valid_hash,
        Some(branch_b[3].hash())
    );
    let snap_b4 = harness
        .assert_snapshot_parity("reorg A3 -> B4", 4, &watched_accounts, &watched_slots)
        .await;
    assert_eq!(snap_b4.head_number, 4);
    assert_eq!(snap_b4.head_hash, branch_b[3].hash());
    assert_eq!(snap_b4.safe_number, Some(2));
    assert_eq!(snap_b4.finalized_number, Some(1));
    assert_eq!(snap_b4.canonical_hashes[1].1, Some(branch_b[0].hash()));
    assert_eq!(snap_b4.canonical_hashes[2].1, Some(branch_b[1].hash()));
    assert_eq!(snap_b4.canonical_hashes[3].1, Some(branch_b[2].hash()));
    assert_eq!(snap_b4.canonical_hashes[4].1, Some(branch_b[3].hash()));
    // Zero stale Branch A slots or deployed contract may survive reorg onto Branch B!
    assert_eq!(
        snap_b4.storage.get(&(STORAGE_RW_ADDR, slot_key(1))),
        Some(&Some(U256::from(0xbb01u64)))
    );
    assert_eq!(
        snap_b4.storage.get(&(STORAGE_RW_ADDR, slot_key(2))),
        Some(&None),
        "reverted Branch A slot(2) leaked into Branch B state"
    );
    assert_eq!(
        snap_b4.storage.get(&(STORAGE_RW_ADDR, slot_key(3))),
        Some(&None),
        "reverted Branch A slot(3) leaked into Branch B state"
    );
    assert_eq!(
        snap_b4.storage.get(&(STORAGE_RW_ADDR, slot_key(4))),
        Some(&Some(U256::from(0xbb04u64)))
    );
    assert_eq!(
        snap_b4.accounts.get(&deployed_on_a),
        Some(&None),
        "reverted Branch A deployed contract leaked into Branch B state"
    );

    // 3) Deep reorg BACK to Branch A (A3, truncating height 4 -> 3)!
    let fcu_back_a3 = harness
        .fcu_v3_both(
            branch_a[2].hash(),
            branch_a[1].hash(),
            branch_a[0].hash(),
            None,
        )
        .await;
    assert_eq!(
        fcu_back_a3.payload_status.status,
        PayloadValidationStatus::Valid
    );
    assert_eq!(
        fcu_back_a3.payload_status.latest_valid_hash,
        Some(branch_a[2].hash())
    );
    let snap_back_a3 = harness
        .assert_snapshot_parity(
            "reorg B4 -> back to A3",
            4,
            &watched_accounts,
            &watched_slots,
        )
        .await;
    assert_eq!(
        snap_back_a3, snap_a3,
        "reorging back to A3 must restore bit-identical state, receipts, markers, and canonical hashes"
    );
    assert_eq!(
        snap_back_a3.canonical_hashes[4].1, None,
        "height 4 canonical hash must be cleared after truncating B4 -> A3"
    );

    // 4) Execute a fresh follow-up block A4 on top of the restored A3 branch to prove
    //    FlatStateCache unwinds B4..B1 cleanly, follows A4 with zero stale Branch B slots,
    //    and both backends agree bit-for-bit after double reorg + extension!
    let ext_a4 = build_chain_blocks(
        &genesis,
        &branch_a,
        14,
        BRANCH_A_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_A,
        vec![vec![s0.sign_eip1559(
            chain_id,
            3,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 1, 0xaa04),
            500_000,
        )]],
    )
    .await;
    let a4 = &ext_a4[0];
    let st_a4 = harness.new_payload_v4_both(a4, vec![]).await;
    assert_eq!(st_a4.status, PayloadValidationStatus::Valid);
    assert_eq!(st_a4.latest_valid_hash, Some(a4.hash()));
    let fcu_a4 = harness
        .fcu_v3_both(a4.hash(), branch_a[2].hash(), branch_a[0].hash(), None)
        .await;
    assert_eq!(fcu_a4.payload_status.status, PayloadValidationStatus::Valid);
    let snap_a4 = harness
        .assert_snapshot_parity(
            "extension A4 after double reorg",
            4,
            &watched_accounts,
            &watched_slots,
        )
        .await;
    assert_eq!(snap_a4.head_number, 4);
    assert_eq!(snap_a4.head_hash, a4.hash());
    assert_eq!(
        snap_a4.storage.get(&(STORAGE_RW_ADDR, slot_key(1))),
        Some(&Some(U256::from(0xaa04u64)))
    );
    assert_eq!(
        snap_a4.storage.get(&(STORAGE_RW_ADDR, slot_key(4))),
        Some(&None),
        "Branch B slot(4) must stay absent after extending restored Branch A with A4"
    );
    assert!(
        harness
            .ethrexdb
            .ctx
            .blockchain
            .flat_state_cache()
            .is_enabled(),
        "EthrexDbHybrid must have FlatStateCache enabled"
    );
    // Wait boundedly for deferred post-valid `FlatStateCache` application on `block_executor`
    // before asserting non-vacuous tip and slot coherence.
    let fsc_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let flat = harness.ethrexdb.ctx.blockchain.flat_state_cache();
        flat.settle();
        if flat.tip() == Some(a4.hash()) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < fsc_deadline,
            "EthrexDbHybrid FlatStateCache tip did not converge to A4 ({:#x}) in time (got {:?})",
            a4.hash(),
            flat.tip()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (_, resident_slots) = assert_flat_cache_matches_store_non_vacuously(
        &harness.ethrexdb.ctx.blockchain,
        &harness.ethrexdb.ctx.storage,
        &a4.header,
    );
    assert_eq!(
        resident_slots.get(&(STORAGE_RW_ADDR, slot_key(1))),
        Some(&U256::from(0xaa04u64))
    );
    assert_ne!(
        resident_slots.get(&(STORAGE_RW_ADDR, slot_key(4))),
        Some(&U256::from(0xbb04u64)),
        "FlatStateCache must not retain reverted Branch B slot(4) after extending A4"
    );

    // 5) Clean EthrexDbHybrid shutdown + cold reopen must preserve exact post-reorg A4 state.
    let edb_path = harness.ethrexdb._dir.path().to_path_buf();
    let edb_store = harness.ethrexdb.ctx.storage.clone();
    edb_store
        .checkpoint_inline_merkle_v2_through(a4.hash())
        .expect("seal canonical head before reopen");
    edb_store
        .shutdown()
        .await
        .unwrap_or_else(|e| panic!("EthrexDbHybrid shutdown failed: {e}"));
    drop(edb_store);
    let DualBackendHarness {
        serial_mpt,
        ethrexdb,
    } = harness;
    let edb_dir_keep = ethrexdb._dir;
    let weak_bc = Arc::downgrade(&ethrexdb.ctx.blockchain);
    drop(ethrexdb.ctx);
    // Wait boundedly for any background FCU pool-maintenance closure holding `Arc<Blockchain>`
    // (and thus a `Store` clone) to exit so in-memory MPT releases its sidecar `LOCK` cleanly.
    let release_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while weak_bc.strong_count() > 0 {
        assert!(
            tokio::time::Instant::now() < release_deadline,
            "EthrexDbHybrid Blockchain/Store owners did not release before cold reopen"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let mut reopened_store = Store::new_with_config(
        &edb_path,
        EngineType::EthrexDbPureRust,
        small_store_config(),
    )
    .unwrap_or_else(|e| panic!("EthrexDbHybrid cold reopen failed: {e}"));
    reopened_store
        .add_initial_state(genesis.clone())
        .await
        .unwrap_or_else(|e| panic!("EthrexDbHybrid reopened add_initial_state failed: {e}"));
    let mut reopened_ctx = context_without_p2p(reopened_store);
    reopened_ctx.syncer = Some(Arc::new(dummy_sync_manager().await));
    let reopened_node = BackendNode {
        label: "EthrexDbHybrid(reopened)",
        _dir: edb_dir_keep,
        ctx: reopened_ctx,
        gate: None,
    };
    let snap_reopened = reopened_node
        .capture_snapshot(4, &watched_accounts, &watched_slots)
        .await;
    assert_eq!(
        snap_reopened, snap_a4,
        "EthrexDbHybrid cold restart after double reorg + A4 diverged from reference snapshot"
    );
    drop(serial_mpt);
}

/// 2. `INVALID` block & transitive `INVALID` ancestor propagation across BOTH backends:
///    bad `state_root`, bad `receipts_root`, bad `gas_used`, invalid tx, mismatched
///    claimed `block_hash`, plus `X -> X_child -> X_grandchild` across `newPayloadV4` and
///    `forkchoiceUpdatedV3` without ever moving canonical head.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0c4_invalid_block_and_invalid_ancestor_propagation_matrix() {
    let s0 = TestAccount::from_seed_byte(11);
    let s1 = TestAccount::from_seed_byte(12);
    let accounts = [s0.clone(), s1.clone()];
    let genesis = build_prague_engine_genesis(&accounts);
    let chain_id = genesis.config.chain_id;

    let valid_chain = build_chain_blocks(
        &genesis,
        &[],
        3,
        BRANCH_A_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_A,
        vec![
            vec![s0.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 1, 0x1111),
                500_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                1,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 2, 0x2222),
                500_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                2,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 3, 0x3333),
                500_000,
            )],
        ],
    )
    .await;

    let a1 = &valid_chain[0];
    let a2 = &valid_chain[1];
    let valid_a3 = &valid_chain[2];

    let watched_accounts = vec![s0.address, s1.address, STORAGE_RW_ADDR];
    let watched_slots = vec![
        (STORAGE_RW_ADDR, slot_key(1)),
        (STORAGE_RW_ADDR, slot_key(2)),
        (STORAGE_RW_ADDR, slot_key(3)),
    ];

    let harness = DualBackendHarness::new(&genesis, false).await;

    // Canonicalize G -> A1 -> A2.
    for block in [a1, a2] {
        let st = harness.new_payload_v4_both(block, vec![]).await;
        assert_eq!(st.status, PayloadValidationStatus::Valid);
        assert_eq!(st.latest_valid_hash, Some(block.hash()));
    }
    let fcu_a2 = harness
        .fcu_v3_both(a2.hash(), a2.hash(), a1.hash(), None)
        .await;
    assert_eq!(fcu_a2.payload_status.status, PayloadValidationStatus::Valid);
    let baseline = harness
        .assert_snapshot_parity("baseline A2", 4, &watched_accounts, &watched_slots)
        .await;

    // Build 4 distinct invalid children of A2, each with a genuinely recomputed `block_hash`:
    let mut bad_state_root = valid_a3.clone();
    bad_state_root.header.state_root.0[0] ^= 0x01;
    recompute_block_hash(&mut bad_state_root);

    let mut bad_receipts_root = valid_a3.clone();
    bad_receipts_root.header.receipts_root.0[0] ^= 0x02;
    recompute_block_hash(&mut bad_receipts_root);

    let mut bad_gas_used = valid_a3.clone();
    bad_gas_used.header.gas_used = bad_gas_used.header.gas_used.saturating_add(21_000);
    recompute_block_hash(&mut bad_gas_used);

    // Invalid tx: ONLY change the nonce (2 -> 99) while keeping the exact same calldata (`0x3333`)
    // and consistent transactions_root & block_hash, so rejection is strictly due to nonce mismatch.
    let mut bad_tx_block = valid_a3.clone();
    let bad_tx = s0.sign_eip1559(
        chain_id,
        99,
        STORAGE_RW_ADDR,
        U256::zero(),
        encode_storage_rw_call(0, 3, 0x3333),
        500_000,
    );
    bad_tx_block.body.transactions = vec![bad_tx];
    bad_tx_block.header.transactions_root =
        compute_transactions_root(&bad_tx_block.body.transactions, &NativeCrypto);
    recompute_block_hash(&mut bad_tx_block);

    let invalid_cases: [(&str, Block); 4] = [
        ("bad_state_root", bad_state_root),
        ("bad_receipts_root", bad_receipts_root),
        ("bad_gas_used", bad_gas_used),
        ("invalid_tx_nonce_gap", bad_tx_block),
    ];

    for (idx, (label, invalid_x)) in invalid_cases.into_iter().enumerate() {
        let x_hash = invalid_x.hash();
        assert_ne!(x_hash, valid_a3.hash());

        // 1) Submit invalid block X -> INVALID with latestValidHash == A2.
        let st_x = harness.new_payload_v4_both(&invalid_x, vec![]).await;
        assert_eq!(
            st_x.status,
            PayloadValidationStatus::Invalid,
            "{label}: expected INVALID for X"
        );
        assert_eq!(
            st_x.latest_valid_hash,
            Some(a2.hash()),
            "{label}: expected latestValidHash == parent A2 for X"
        );
        assert!(st_x.validation_error.is_some());
        if label == "invalid_tx_nonce_gap" {
            let err_msg = st_x.validation_error.as_deref().unwrap_or("");
            assert!(
                err_msg.to_ascii_lowercase().contains("nonce"),
                "invalid_tx_nonce_gap must fail specifically on nonce validation, got: {err_msg:?}"
            );
        }

        // 2) Duplicate submission of X returns cached INVALID + latestValidHash == A2.
        let st_x_dup = harness.new_payload_v4_both(&invalid_x, vec![]).await;
        assert_eq!(st_x_dup.status, PayloadValidationStatus::Invalid);
        assert_eq!(st_x_dup.latest_valid_hash, Some(a2.hash()));

        // 3) Child X_child referencing X as parent -> INVALID + latestValidHash == A2.
        let mut x_child = valid_a3.clone();
        x_child.header.number = invalid_x.header.number + 1;
        x_child.header.parent_hash = x_hash;
        x_child.header.timestamp = invalid_x.header.timestamp + 12;
        x_child.header.prev_randao = H256::repeat_byte(0x40 + idx as u8);
        x_child.body.transactions.clear();
        x_child.header.transactions_root =
            compute_transactions_root(&x_child.body.transactions, &NativeCrypto);
        recompute_block_hash(&mut x_child);
        let x_child_hash = x_child.hash();

        let st_child = harness.new_payload_v4_both(&x_child, vec![]).await;
        assert_eq!(
            st_child.status,
            PayloadValidationStatus::Invalid,
            "{label}: expected INVALID for X_child"
        );
        assert_eq!(
            st_child.latest_valid_hash,
            Some(a2.hash()),
            "{label}: expected latestValidHash == A2 propagated to X_child"
        );

        // 4) Grandchild X_grandchild referencing X_child -> transitive INVALID + latestValidHash == A2.
        let mut x_grandchild = x_child.clone();
        x_grandchild.header.number = x_child.header.number + 1;
        x_grandchild.header.parent_hash = x_child_hash;
        x_grandchild.header.timestamp = x_child.header.timestamp + 12;
        x_grandchild.header.prev_randao = H256::repeat_byte(0x50 + idx as u8);
        recompute_block_hash(&mut x_grandchild);
        let x_grandchild_hash = x_grandchild.hash();

        let st_grand = harness.new_payload_v4_both(&x_grandchild, vec![]).await;
        assert_eq!(
            st_grand.status,
            PayloadValidationStatus::Invalid,
            "{label}: expected INVALID for X_grandchild"
        );
        assert_eq!(
            st_grand.latest_valid_hash,
            Some(a2.hash()),
            "{label}: expected latestValidHash == A2 propagated to X_grandchild"
        );

        // 5) forkchoiceUpdatedV3 pointing to X, X_child, or X_grandchild MUST return INVALID
        //    with latestValidHash == A2 and NEVER move canonical head!
        for (target_label, target_hash) in [
            ("X", x_hash),
            ("X_child", x_child_hash),
            ("X_grandchild", x_grandchild_hash),
        ] {
            let fcu_inv = harness
                .fcu_v3_both(target_hash, a2.hash(), a1.hash(), None)
                .await;
            assert_eq!(
                fcu_inv.payload_status.status,
                PayloadValidationStatus::Invalid,
                "{label}/{target_label}: FCU must return INVALID"
            );
            assert_eq!(
                fcu_inv.payload_status.latest_valid_hash,
                Some(a2.hash()),
                "{label}/{target_label}: FCU latestValidHash must be A2"
            );
            assert_eq!(fcu_inv.payload_id, None);
        }

        // Canonical state must remain completely untouched after every invalid probe.
        let after = harness
            .assert_snapshot_parity(label, 4, &watched_accounts, &watched_slots)
            .await;
        assert_eq!(after, baseline);
    }

    // 6) Claimed block_hash mismatch in ExecutionPayload -> INVALID with latestValidHash: None.
    let mut bad_hash_payload = ExecutionPayload::from_block(valid_a3.clone(), None);
    bad_hash_payload.block_hash.0[0] ^= 0xff;
    let beacon = valid_a3.header.parent_beacon_block_root.unwrap_or_default();
    let r_bad_hash = harness
        .serial_mpt
        .new_payload_v4_raw(bad_hash_payload.clone(), beacon, vec![])
        .await
        .unwrap_or_else(|e| panic!("in-memory MPT bad block_hash unexpected RpcErr: {e:?}"));
    let e_bad_hash = harness
        .ethrexdb
        .new_payload_v4_raw(bad_hash_payload, beacon, vec![])
        .await
        .unwrap_or_else(|e| panic!("EthrexDbHybrid bad block_hash unexpected RpcErr: {e:?}"));
    assert_payload_status_parity(&r_bad_hash, &e_bad_hash, "bad_block_hash");
    assert_eq!(e_bad_hash.status, PayloadValidationStatus::Invalid);
    assert_eq!(
        e_bad_hash.latest_valid_hash, None,
        "claimed blockHash mismatch must return latestValidHash == null per Engine API spec"
    );

    // 6b) Out-of-order invalid ancestor propagation: submit `orphan_child` referencing an
    //     unseen invalid block `late_invalid` (must return SYNCING), then submit `late_invalid`
    //     (must return INVALID with latestValidHash == A2), then re-submit `orphan_child` and
    //     FCU(`orphan_child`) (both must now return INVALID with latestValidHash == A2).
    let mut late_invalid = valid_a3.clone();
    late_invalid.header.state_root.0[31] ^= 0x80;
    recompute_block_hash(&mut late_invalid);
    let mut orphan_child = valid_a3.clone();
    orphan_child.header.number = late_invalid.header.number + 1;
    orphan_child.header.parent_hash = late_invalid.hash();
    orphan_child.header.timestamp = late_invalid.header.timestamp + 12;
    orphan_child.header.prev_randao = H256::repeat_byte(0x66);
    orphan_child.body.transactions.clear();
    orphan_child.header.transactions_root =
        compute_transactions_root(&orphan_child.body.transactions, &NativeCrypto);
    recompute_block_hash(&mut orphan_child);

    let st_orphan_first = harness.new_payload_v4_both(&orphan_child, vec![]).await;
    assert_eq!(st_orphan_first.status, PayloadValidationStatus::Syncing);
    assert_eq!(st_orphan_first.latest_valid_hash, None);

    let st_late_inv = harness.new_payload_v4_both(&late_invalid, vec![]).await;
    assert_eq!(st_late_inv.status, PayloadValidationStatus::Invalid);
    assert_eq!(st_late_inv.latest_valid_hash, Some(a2.hash()));

    let st_orphan_after = harness.new_payload_v4_both(&orphan_child, vec![]).await;
    assert_eq!(st_orphan_after.status, PayloadValidationStatus::Invalid);
    assert_eq!(st_orphan_after.latest_valid_hash, Some(a2.hash()));

    let fcu_orphan_after = harness
        .fcu_v3_both(orphan_child.hash(), a2.hash(), a1.hash(), None)
        .await;
    assert_eq!(
        fcu_orphan_after.payload_status.status,
        PayloadValidationStatus::Invalid
    );
    assert_eq!(
        fcu_orphan_after.payload_status.latest_valid_hash,
        Some(a2.hash())
    );

    // 6c) Direct FCU parent-invalid propagation WITHOUT prior `newPayloadV4(descendant)`:
    //     store `direct_fcu_child`'s header directly in both stores (no invalidity entry of its
    //     own yet) referencing `late_invalid`, then verify `forkchoiceUpdatedV3` independently
    //     detects the invalid parent, returns INVALID + latestValidHash == A2, and records it.
    let mut direct_fcu_child = valid_a3.clone();
    direct_fcu_child.header.number = late_invalid.header.number + 1;
    direct_fcu_child.header.parent_hash = late_invalid.hash();
    direct_fcu_child.header.timestamp = late_invalid.header.timestamp + 12;
    direct_fcu_child.header.prev_randao = H256::repeat_byte(0x67);
    direct_fcu_child.body.transactions.clear();
    direct_fcu_child.header.transactions_root =
        compute_transactions_root(&direct_fcu_child.body.transactions, &NativeCrypto);
    recompute_block_hash(&mut direct_fcu_child);
    for node in [&harness.serial_mpt, &harness.ethrexdb] {
        node.ctx
            .storage
            .add_block_headers(vec![direct_fcu_child.header.clone()])
            .await
            .unwrap_or_else(|e| panic!("{}: add_block_headers direct_fcu_child: {e}", node.label));
        assert_eq!(
            node.ctx
                .storage
                .get_latest_valid_ancestor(direct_fcu_child.hash())
                .await
                .unwrap_or_else(|e| panic!("{}: get_latest_valid_ancestor: {e}", node.label)),
            None,
            "{}: direct_fcu_child must not be pre-marked invalid before FCU",
            node.label
        );
    }
    let fcu_direct_child = harness
        .fcu_v3_both(direct_fcu_child.hash(), a2.hash(), a1.hash(), None)
        .await;
    assert_eq!(
        fcu_direct_child.payload_status.status,
        PayloadValidationStatus::Invalid
    );
    assert_eq!(
        fcu_direct_child.payload_status.latest_valid_hash,
        Some(a2.hash())
    );

    // 7) Valid A3 still succeeds cleanly on top of A2 after all invalid probes!
    let st_valid_a3 = harness.new_payload_v4_both(valid_a3, vec![]).await;
    assert_eq!(st_valid_a3.status, PayloadValidationStatus::Valid);
    assert_eq!(st_valid_a3.latest_valid_hash, Some(valid_a3.hash()));
    let fcu_a3 = harness
        .fcu_v3_both(valid_a3.hash(), a2.hash(), a1.hash(), None)
        .await;
    assert_eq!(fcu_a3.payload_status.status, PayloadValidationStatus::Valid);
    let final_snap = harness
        .assert_snapshot_parity(
            "valid A3 after invalids",
            4,
            &watched_accounts,
            &watched_slots,
        )
        .await;
    assert_eq!(final_snap.head_number, 3);
    assert_eq!(final_snap.head_hash, valid_a3.hash());
}

/// 3. Invalid `ForkchoiceState` (`-38002`) & `PayloadAttributes` (`-38003`) edge cases,
///    unknown head (`SYNCING`), finalized-ancestor reaffirmation (PR 786), and full
///    `FCU(with attrs) -> getPayloadV4 -> newPayloadV4 -> FCU` block-building round-trip
///    across BOTH `in-memory MPT` and `EthrexDbHybrid`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0c4_invalid_forkchoice_state_and_payload_attributes_matrix() {
    let s0 = TestAccount::from_seed_byte(21);
    let accounts = [s0.clone()];
    let genesis = build_prague_engine_genesis(&accounts);
    let chain_id = genesis.config.chain_id;

    let branch_a = build_chain_blocks(
        &genesis,
        &[],
        5,
        BRANCH_A_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_A,
        vec![
            vec![s0.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 1, 0x0a01),
                500_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                1,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 2, 0x0a02),
                500_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                2,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 3, 0x0a03),
                500_000,
            )],
        ],
    )
    .await;

    let branch_b = build_chain_blocks(
        &genesis,
        &[],
        6,
        BRANCH_B_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_B,
        vec![
            vec![s0.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 1, 0x0b01),
                500_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                1,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 2, 0x0b02),
                500_000,
            )],
        ],
    )
    .await;

    let a1 = &branch_a[0];
    let a2 = &branch_a[1];
    let a3 = &branch_a[2];
    let b1 = &branch_b[0];
    let b2 = &branch_b[1];
    let unknown_hash = H256::repeat_byte(0xef);

    let watched_accounts = vec![
        s0.address,
        STORAGE_RW_ADDR,
        BRANCH_A_FEE_RECIPIENT,
        BRANCH_C_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_A,
    ];
    let watched_slots = vec![
        (STORAGE_RW_ADDR, slot_key(1)),
        (STORAGE_RW_ADDR, slot_key(2)),
        (STORAGE_RW_ADDR, slot_key(3)),
    ];

    let harness = DualBackendHarness::new(&genesis, false).await;

    // Import Branch A and side-branch B, then canonicalize A3 with safe=A2, finalized=A2.
    for block in branch_a.iter().chain(branch_b.iter()) {
        let st = harness.new_payload_v4_both(block, vec![]).await;
        assert_eq!(st.status, PayloadValidationStatus::Valid);
    }
    let fcu_init = harness
        .fcu_v3_both(a3.hash(), a2.hash(), a2.hash(), None)
        .await;
    assert_eq!(
        fcu_init.payload_status.status,
        PayloadValidationStatus::Valid
    );
    let baseline = harness
        .assert_snapshot_parity("baseline A3", 4, &watched_accounts, &watched_slots)
        .await;

    // 1) Invalid ForkchoiceState cases (-38002 InvalidForkChoiceState) on BOTH backends:
    let invalid_fcu_cases: [(&str, H256, H256, H256); 6] = [
        ("safe_off_branch", a3.hash(), b2.hash(), a1.hash()),
        ("finalized_off_branch", a3.hash(), a2.hash(), b1.hash()),
        ("finalized_ahead_of_safe", a3.hash(), a1.hash(), a2.hash()),
        ("safe_ahead_of_head", a2.hash(), a3.hash(), a1.hash()),
        (
            "safe_unknown_with_known_head",
            a3.hash(),
            unknown_hash,
            H256::zero(),
        ),
        (
            "finalized_unknown_with_zero_safe",
            a3.hash(),
            H256::zero(),
            unknown_hash,
        ),
    ];
    for (label, head, safe, finalized) in invalid_fcu_cases {
        let r = harness.serial_mpt.fcu_v3(head, safe, finalized, None).await;
        let e = harness.ethrexdb.fcu_v3(head, safe, finalized, None).await;
        assert_rpc_err_code(r, -38002, &format!("{label} (in-memory MPT)"));
        assert_rpc_err_code(e, -38002, &format!("{label} (EthrexDbHybrid)"));
    }

    // 2) Zero head hash -> INVALID with latestValidHash: None.
    let fcu_zero = harness
        .fcu_v3_both(H256::zero(), H256::zero(), H256::zero(), None)
        .await;
    assert_eq!(
        fcu_zero.payload_status.status,
        PayloadValidationStatus::Invalid
    );
    assert_eq!(fcu_zero.payload_status.latest_valid_hash, None);

    // 3) Unknown head -> SYNCING, latestValidHash: None, payloadId: None.
    let fcu_unknown = harness
        .fcu_v3_both(unknown_hash, a2.hash(), a1.hash(), None)
        .await;
    assert_eq!(
        fcu_unknown.payload_status.status,
        PayloadValidationStatus::Syncing
    );
    assert_eq!(fcu_unknown.payload_status.latest_valid_hash, None);
    assert_eq!(fcu_unknown.payload_id, None);

    // 4) Finalized canonical ancestor reaffirmation (execution-apis PR 786):
    //    `finalized` is A2, head is A1 (canonical ancestor <= finalized), even WITH payloadAttributes:
    //    MUST return VALID + latestValidHash=A1 + payloadId=None, keeping canonical head at A3!
    let fcu_reaffirm = harness
        .fcu_v3_both(
            a1.hash(),
            a1.hash(),
            a1.hash(),
            Some(PayloadAttributesV3 {
                timestamp: a1.header.timestamp + 12,
                prev_randao: H256::repeat_byte(0x71),
                suggested_fee_recipient: BRANCH_C_FEE_RECIPIENT,
                withdrawals: Some(vec![]),
                parent_beacon_block_root: Some(H256::repeat_byte(0x72)),
            }),
        )
        .await;
    assert_eq!(
        fcu_reaffirm.payload_status.status,
        PayloadValidationStatus::Valid
    );
    assert_eq!(
        fcu_reaffirm.payload_status.latest_valid_hash,
        Some(a1.hash())
    );
    assert_eq!(
        fcu_reaffirm.payload_id, None,
        "PR 786 finalized-ancestor FCU must NOT start a payload build"
    );
    let snap_after_reaffirm = harness
        .assert_snapshot_parity(
            "after PR786 finalized-ancestor FCU",
            4,
            &watched_accounts,
            &watched_slots,
        )
        .await;
    assert_eq!(snap_after_reaffirm, baseline);

    // 5) Invalid PayloadAttributes (-38003 InvalidPayloadAttributes) on BOTH backends:
    let invalid_attr_cases: [(&str, PayloadAttributesV3); 4] = [
        (
            "timestamp_equal_head",
            PayloadAttributesV3 {
                timestamp: a3.header.timestamp,
                prev_randao: H256::repeat_byte(0x11),
                suggested_fee_recipient: BRANCH_C_FEE_RECIPIENT,
                withdrawals: Some(vec![]),
                parent_beacon_block_root: Some(H256::repeat_byte(0x22)),
            },
        ),
        (
            "timestamp_before_head",
            PayloadAttributesV3 {
                timestamp: a3.header.timestamp.saturating_sub(1),
                prev_randao: H256::repeat_byte(0x11),
                suggested_fee_recipient: BRANCH_C_FEE_RECIPIENT,
                withdrawals: Some(vec![]),
                parent_beacon_block_root: Some(H256::repeat_byte(0x22)),
            },
        ),
        (
            "missing_withdrawals",
            PayloadAttributesV3 {
                timestamp: a3.header.timestamp + 12,
                prev_randao: H256::repeat_byte(0x11),
                suggested_fee_recipient: BRANCH_C_FEE_RECIPIENT,
                withdrawals: None,
                parent_beacon_block_root: Some(H256::repeat_byte(0x22)),
            },
        ),
        (
            "missing_parent_beacon_block_root",
            PayloadAttributesV3 {
                timestamp: a3.header.timestamp + 12,
                prev_randao: H256::repeat_byte(0x11),
                suggested_fee_recipient: BRANCH_C_FEE_RECIPIENT,
                withdrawals: Some(vec![]),
                parent_beacon_block_root: None,
            },
        ),
    ];
    for (label, attrs) in invalid_attr_cases {
        let attrs_clone = PayloadAttributesV3 {
            timestamp: attrs.timestamp,
            prev_randao: attrs.prev_randao,
            suggested_fee_recipient: attrs.suggested_fee_recipient,
            withdrawals: attrs.withdrawals.clone(),
            parent_beacon_block_root: attrs.parent_beacon_block_root,
        };
        let r = harness
            .serial_mpt
            .fcu_v3(a3.hash(), a2.hash(), a2.hash(), Some(attrs_clone))
            .await;
        let e = harness
            .ethrexdb
            .fcu_v3(a3.hash(), a2.hash(), a2.hash(), Some(attrs))
            .await;
        assert_rpc_err_code(r, -38003, &format!("{label} (in-memory MPT)"));
        assert_rpc_err_code(e, -38003, &format!("{label} (EthrexDbHybrid)"));
    }

    // 5b) Engine API spec ordering: when FCU supplies a valid head transition (A3 -> B2)
    //     paired with invalid payloadAttributes (`timestamp <= head.timestamp`), the EL MUST
    //     still apply the valid forkchoiceState update BEFORE returning `-38003`.
    let bad_attrs_on_reorg = PayloadAttributesV3 {
        timestamp: b2.header.timestamp,
        prev_randao: H256::repeat_byte(0x33),
        suggested_fee_recipient: BRANCH_C_FEE_RECIPIENT,
        withdrawals: Some(vec![]),
        parent_beacon_block_root: Some(H256::repeat_byte(0x44)),
    };
    let bad_attrs_on_reorg_r = PayloadAttributesV3 {
        timestamp: bad_attrs_on_reorg.timestamp,
        prev_randao: bad_attrs_on_reorg.prev_randao,
        suggested_fee_recipient: bad_attrs_on_reorg.suggested_fee_recipient,
        withdrawals: bad_attrs_on_reorg.withdrawals.clone(),
        parent_beacon_block_root: bad_attrs_on_reorg.parent_beacon_block_root,
    };
    let r_reorg_bad_attr = harness
        .serial_mpt
        .fcu_v3(b2.hash(), b1.hash(), b1.hash(), Some(bad_attrs_on_reorg_r))
        .await;
    let e_reorg_bad_attr = harness
        .ethrexdb
        .fcu_v3(b2.hash(), b1.hash(), b1.hash(), Some(bad_attrs_on_reorg))
        .await;
    assert_rpc_err_code(
        r_reorg_bad_attr,
        -38003,
        "valid reorg + invalid attrs (in-memory MPT)",
    );
    assert_rpc_err_code(
        e_reorg_bad_attr,
        -38003,
        "valid reorg + invalid attrs (EthrexDbHybrid)",
    );
    let snap_b2_after_38003 = harness
        .assert_snapshot_parity(
            "head applied to B2 despite -38003 invalid attrs",
            4,
            &watched_accounts,
            &watched_slots,
        )
        .await;
    assert_eq!(snap_b2_after_38003.head_hash, b2.hash());
    assert_eq!(snap_b2_after_38003.safe_number, Some(1));
    assert_eq!(snap_b2_after_38003.finalized_number, Some(1));

    // Restore canonical head back to A3 (safe=A2, finalized=A2) for the payload-build round-trip.
    let fcu_restore_a3 = harness
        .fcu_v3_both(a3.hash(), a2.hash(), a2.hash(), None)
        .await;
    assert_eq!(
        fcu_restore_a3.payload_status.status,
        PayloadValidationStatus::Valid
    );

    // 6) Valid FCU with PayloadAttributes -> getPayloadV4 -> newPayloadV4 -> FCU advances head!
    let next_beacon_root = H256::repeat_byte(0x99);
    let expected_ts = a3.header.timestamp + 12;
    let expected_randao = H256::repeat_byte(0x88);
    let expected_withdrawals = vec![Withdrawal {
        index: 777,
        validator_index: 7,
        address: WITHDRAWAL_ADDR_A,
        amount: 500_000,
    }];
    let build_attrs = PayloadAttributesV3 {
        timestamp: expected_ts,
        prev_randao: expected_randao,
        suggested_fee_recipient: BRANCH_C_FEE_RECIPIENT,
        withdrawals: Some(expected_withdrawals.clone()),
        parent_beacon_block_root: Some(next_beacon_root),
    };
    let build_attrs_rocks = PayloadAttributesV3 {
        timestamp: build_attrs.timestamp,
        prev_randao: build_attrs.prev_randao,
        suggested_fee_recipient: build_attrs.suggested_fee_recipient,
        withdrawals: build_attrs.withdrawals.clone(),
        parent_beacon_block_root: build_attrs.parent_beacon_block_root,
    };

    let fcu_r = harness
        .serial_mpt
        .fcu_v3(a3.hash(), a2.hash(), a2.hash(), Some(build_attrs_rocks))
        .await
        .unwrap_or_else(|e| panic!("in-memory MPT FCU build failed: {e:?}"));
    let fcu_e = harness
        .ethrexdb
        .fcu_v3(a3.hash(), a2.hash(), a2.hash(), Some(build_attrs))
        .await
        .unwrap_or_else(|e| panic!("EthrexDbHybrid FCU build failed: {e:?}"));
    assert_eq!(fcu_r.payload_status.status, PayloadValidationStatus::Valid);
    assert_eq!(fcu_e.payload_status.status, PayloadValidationStatus::Valid);
    let id_r = fcu_r
        .payload_id
        .unwrap_or_else(|| panic!("in-memory MPT FCU must return payloadId"));
    let id_e = fcu_e
        .payload_id
        .unwrap_or_else(|| panic!("EthrexDbHybrid FCU must return payloadId"));

    let built_r = harness
        .serial_mpt
        .get_payload_v4(id_r)
        .await
        .unwrap_or_else(|e| panic!("in-memory MPT getPayloadV4 failed: {e:?}"));
    let built_e = harness
        .ethrexdb
        .get_payload_v4(id_e)
        .await
        .unwrap_or_else(|e| panic!("EthrexDbHybrid getPayloadV4 failed: {e:?}"));
    let built_r_json = serde_json::to_value(&built_r)
        .unwrap_or_else(|e| panic!("serialize in-memory MPT getPayloadV4 response: {e}"));
    let built_e_json = serde_json::to_value(&built_e)
        .unwrap_or_else(|e| panic!("serialize EthrexDbHybrid getPayloadV4 response: {e}"));
    assert_eq!(
        built_r_json, built_e_json,
        "in-memory MPT vs EthrexDbHybrid getPayloadV4 full response diverged"
    );
    assert_eq!(built_e.execution_payload.block_number, 4);
    assert_eq!(built_e.execution_payload.timestamp, expected_ts);
    assert_eq!(
        built_e.execution_payload.withdrawals,
        Some(expected_withdrawals)
    );
    assert_eq!(
        built_e_json["executionPayload"]["feeRecipient"],
        serde_json::json!(BRANCH_C_FEE_RECIPIENT)
    );
    assert_eq!(
        built_e_json["executionPayload"]["prevRandao"],
        serde_json::json!(expected_randao)
    );

    let reqs_r = built_r.execution_requests.clone().unwrap_or_else(|| {
        panic!("Prague getPayloadV4 (in-memory MPT) must include executionRequests")
    });
    let reqs_e = built_e.execution_requests.clone().unwrap_or_else(|| {
        panic!("Prague getPayloadV4 (EthrexDbHybrid) must include executionRequests")
    });
    let st_r = harness
        .serial_mpt
        .new_payload_v4_raw(built_r.execution_payload.clone(), next_beacon_root, reqs_r)
        .await
        .unwrap_or_else(|e| panic!("in-memory MPT newPayloadV4(built) failed: {e:?}"));
    let st_e = harness
        .ethrexdb
        .new_payload_v4_raw(built_e.execution_payload.clone(), next_beacon_root, reqs_e)
        .await
        .unwrap_or_else(|e| panic!("EthrexDbHybrid newPayloadV4(built) failed: {e:?}"));
    assert_payload_status_parity(&st_r, &st_e, "newPayloadV4(getPayloadV4)");
    assert_eq!(st_e.status, PayloadValidationStatus::Valid);
    assert_eq!(
        st_e.latest_valid_hash,
        Some(built_e.execution_payload.block_hash)
    );

    let built_hash = built_e.execution_payload.block_hash;
    let fcu_a4 = harness
        .fcu_v3_both(built_hash, a3.hash(), a2.hash(), None)
        .await;
    assert_eq!(fcu_a4.payload_status.status, PayloadValidationStatus::Valid);
    let snap_a4 = harness
        .assert_snapshot_parity(
            "after getPayloadV4 -> newPayloadV4 -> FCU",
            4,
            &watched_accounts,
            &watched_slots,
        )
        .await;
    assert_eq!(snap_a4.head_number, 4);
    assert_eq!(snap_a4.head_hash, built_hash);
}

/// 4. Idempotent / duplicate `newPayload` (already-canonical & already-known side-branch),
///    out-of-order orphan (`SYNCING`) followed by missing parent + FCU catchup, and
///    deterministic concurrent `newPayloadV4` + `forkchoiceUpdatedV3` (via `ExecutorGate`)
///    across BOTH `in-memory MPT` and `EthrexDbHybrid`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0c4_idempotent_duplicate_out_of_order_and_concurrent_newpayload_fcu() {
    let s0 = TestAccount::from_seed_byte(31);
    let accounts = [s0.clone()];
    let genesis = build_prague_engine_genesis(&accounts);
    let chain_id = genesis.config.chain_id;

    let branch_a = build_chain_blocks(
        &genesis,
        &[],
        7,
        BRANCH_A_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_A,
        vec![
            vec![s0.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 1, 0x7001),
                500_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                1,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 2, 0x7002),
                500_000,
            )],
        ],
    )
    .await;

    // Side-branch B1 from genesis (duplicate side-branch test).
    let branch_b = build_chain_blocks(
        &genesis,
        &[],
        8,
        BRANCH_B_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_B,
        vec![vec![s0.sign_eip1559(
            chain_id,
            0,
            STORAGE_RW_ADDR,
            U256::zero(),
            encode_storage_rw_call(0, 1, 0x8001),
            500_000,
        )]],
    )
    .await;

    // Extension C1 -> C2 -> C3 on top of A2 (for orphan C2-before-C1 + concurrent C3 test).
    let ext_c = build_chain_blocks(
        &genesis,
        &branch_a,
        9,
        BRANCH_C_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_A,
        vec![
            vec![s0.sign_eip1559(
                chain_id,
                2,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 3, 0x9001),
                500_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                3,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 4, 0x9002),
                500_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                4,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 5, 0x9003),
                500_000,
            )],
        ],
    )
    .await;

    let a1 = &branch_a[0];
    let a2 = &branch_a[1];
    let b1 = &branch_b[0];
    let c1 = &ext_c[0];
    let c2 = &ext_c[1];
    let c3 = &ext_c[2];

    let watched_accounts = vec![s0.address, STORAGE_RW_ADDR];
    let watched_slots = vec![
        (STORAGE_RW_ADDR, slot_key(1)),
        (STORAGE_RW_ADDR, slot_key(2)),
        (STORAGE_RW_ADDR, slot_key(3)),
        (STORAGE_RW_ADDR, slot_key(4)),
        (STORAGE_RW_ADDR, slot_key(5)),
    ];

    let harness = DualBackendHarness::new(&genesis, false).await;

    // Canonicalize A1 -> A2 and capture baseline before duplicates.
    for block in [a1, a2] {
        let st = harness.new_payload_v4_both(block, vec![]).await;
        assert_eq!(st.status, PayloadValidationStatus::Valid);
    }
    let fcu_a2 = harness
        .fcu_v3_both(a2.hash(), a2.hash(), a1.hash(), None)
        .await;
    assert_eq!(fcu_a2.payload_status.status, PayloadValidationStatus::Valid);
    let baseline_a2 = harness
        .assert_snapshot_parity(
            "baseline A2 before duplicates",
            5,
            &watched_accounts,
            &watched_slots,
        )
        .await;
    assert_eq!(baseline_a2.head_number, 2);
    assert_eq!(baseline_a2.head_hash, a2.hash());
    assert_eq!(baseline_a2.safe_number, Some(2));
    assert_eq!(baseline_a2.finalized_number, Some(1));

    // 1) Duplicate already-canonical block (A1 and A2) -> VALID, state identical to baseline A2.
    for dup in [a1, a2] {
        let st = harness.new_payload_v4_both(dup, vec![]).await;
        assert_eq!(st.status, PayloadValidationStatus::Valid);
        assert_eq!(st.latest_valid_hash, Some(dup.hash()));
    }
    let snap_after_canon_dup = harness
        .assert_snapshot_parity(
            "after duplicate canonical newPayload",
            5,
            &watched_accounts,
            &watched_slots,
        )
        .await;
    assert_eq!(snap_after_canon_dup, baseline_a2);

    // 2) Side-branch block B1 + duplicate B1 -> VALID both times, state identical to baseline A2.
    for attempt in 0..2 {
        let st = harness.new_payload_v4_both(b1, vec![]).await;
        assert_eq!(
            st.status,
            PayloadValidationStatus::Valid,
            "side-branch B1 attempt {attempt}"
        );
        assert_eq!(st.latest_valid_hash, Some(b1.hash()));
    }
    let snap_after_side_dup = harness
        .assert_snapshot_parity(
            "after duplicate side-branch newPayload",
            5,
            &watched_accounts,
            &watched_slots,
        )
        .await;
    assert_eq!(snap_after_side_dup, baseline_a2);

    // 3) Out-of-order orphan C2 before missing parent C1 -> SYNCING + latestValidHash: None.
    let st_orphan = harness.new_payload_v4_both(c2, vec![]).await;
    assert_eq!(st_orphan.status, PayloadValidationStatus::Syncing);
    assert_eq!(st_orphan.latest_valid_hash, None);
    let fcu_orphan = harness
        .fcu_v3_both(c2.hash(), a2.hash(), a1.hash(), None)
        .await;
    assert_eq!(
        fcu_orphan.payload_status.status,
        PayloadValidationStatus::Syncing
    );

    // Supply missing parent C1 -> VALID, then re-submit C2 -> VALID, then FCU -> C2!
    let st_c1 = harness.new_payload_v4_both(c1, vec![]).await;
    assert_eq!(st_c1.status, PayloadValidationStatus::Valid);
    assert_eq!(st_c1.latest_valid_hash, Some(c1.hash()));

    let st_c2 = harness.new_payload_v4_both(c2, vec![]).await;
    assert_eq!(st_c2.status, PayloadValidationStatus::Valid);
    assert_eq!(st_c2.latest_valid_hash, Some(c2.hash()));

    let fcu_c2 = harness
        .fcu_v3_both(c2.hash(), c1.hash(), a1.hash(), None)
        .await;
    assert_eq!(fcu_c2.payload_status.status, PayloadValidationStatus::Valid);
    let snap_c2 = harness
        .assert_snapshot_parity(
            "after orphan C2 catchup",
            5,
            &watched_accounts,
            &watched_slots,
        )
        .await;
    assert_eq!(snap_c2.head_number, 4);
    assert_eq!(snap_c2.head_hash, c2.hash());

    // 4) Deterministic concurrent `newPayloadV4(A2)` + `forkchoiceUpdatedV3(head=A2)` on a FRESH
    //    gated `DualBackendHarness` (zero prior executions that could race `arm_pause_after_next_block`!).
    //    Arm before the very first block A1 so the executor pauses deterministically right after A1,
    //    then confirm A2 is registered via `is_payload_in_flight` before firing concurrent FCU(A2).
    let gated_harness = DualBackendHarness::new(&genesis, true).await;
    for node in [&gated_harness.serial_mpt, &gated_harness.ethrexdb] {
        let gate = node
            .gate
            .as_ref()
            .unwrap_or_else(|| panic!("{}: missing ExecutorGate", node.label));
        gate.arm_pause_after_next_block();
        let st_a1 = tokio::time::timeout(Duration::from_secs(10), node.new_payload_v4(a1, vec![]))
            .await
            .unwrap_or_else(|_| panic!("{}: new_payload_v4(A1) timed out", node.label))
            .unwrap_or_else(|e| panic!("{}: new_payload_v4(A1): {e:?}", node.label));
        assert_eq!(st_a1.status, PayloadValidationStatus::Valid);
        gate.wait_entered(Duration::from_secs(5)).await;

        let fcu_a1 = tokio::time::timeout(
            Duration::from_secs(5),
            node.fcu_v3(a1.hash(), a1.hash(), a1.hash(), None),
        )
        .await
        .unwrap_or_else(|_| panic!("{}: fcu_v3(A1) timed out", node.label))
        .unwrap_or_else(|e| panic!("{}: fcu_v3(A1): {e:?}", node.label));
        assert_eq!(fcu_a1.payload_status.status, PayloadValidationStatus::Valid);

        // `block_executor` is now deterministically paused before dequeueing A2.
        let np_ctx = (*node.ctx).clone();
        let a2_clone = a2.clone();
        let np_task = tokio::spawn(async move {
            let req = NewPayloadV4Request {
                payload: ExecutionPayload::from_block(a2_clone.clone(), None),
                expected_blob_versioned_hashes: vec![],
                parent_beacon_block_root: a2_clone
                    .header
                    .parent_beacon_block_root
                    .unwrap_or_default(),
                execution_requests: vec![],
            };
            let val = req.handle(np_ctx).await?;
            Ok::<PayloadStatus, RpcErr>(
                serde_json::from_value(val).unwrap_or_else(|e| panic!("decode status: {e}")),
            )
        });

        // Deterministically wait until A2 is registered in `InFlightPayloads` before firing FCU(A2).
        let in_flight_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !is_payload_in_flight(&node.ctx, a2.hash()) {
            assert!(
                tokio::time::Instant::now() < in_flight_deadline,
                "{}: A2 never registered as in-flight before timeout",
                node.label
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(
            !np_task.is_finished(),
            "{}: newPayload(A2) finished while ExecutorGate was still paused",
            node.label
        );

        let fcu_ctx = (*node.ctx).clone();
        let a2_hash = a2.hash();
        let a1_hash = a1.hash();
        let fcu_started = Arc::new(tokio::sync::Notify::new());
        let fcu_started_bg = Arc::clone(&fcu_started);
        let fcu_task = tokio::spawn(async move {
            let req = ForkChoiceUpdatedV3 {
                fork_choice_state: ForkChoiceState {
                    head_block_hash: a2_hash,
                    safe_block_hash: a1_hash,
                    finalized_block_hash: a1_hash,
                },
                payload_attributes: None,
                payload_attributes_error: None,
            };
            fcu_started_bg.notify_one();
            let val = req.handle(fcu_ctx).await?;
            Ok::<ForkChoiceResponse, RpcErr>(
                serde_json::from_value(val).unwrap_or_else(|e| panic!("decode fcu: {e}")),
            )
        });

        // Wait until `fcu_task` has actually been scheduled and entered `handle_forkchoice`,
        // then yield to confirm it remains suspended awaiting in-flight A2 rather than
        // returning `SYNCING` prematurely.
        tokio::time::timeout(Duration::from_secs(5), fcu_started.notified())
            .await
            .unwrap_or_else(|_| panic!("{}: fcu_task was never scheduled", node.label));
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !fcu_task.is_finished(),
            "{}: FCU(A2) returned prematurely instead of waiting for in-flight newPayload(A2)",
            node.label
        );

        gate.release();

        let np_res = tokio::time::timeout(Duration::from_secs(10), np_task)
            .await
            .unwrap_or_else(|_| panic!("{}: np_task timed out", node.label))
            .unwrap_or_else(|e| panic!("{}: np_task panicked: {e}", node.label))
            .unwrap_or_else(|e| panic!("{}: np_task RpcErr: {e:?}", node.label));
        let fcu_res = tokio::time::timeout(Duration::from_secs(10), fcu_task)
            .await
            .unwrap_or_else(|_| panic!("{}: fcu_task timed out", node.label))
            .unwrap_or_else(|e| panic!("{}: fcu_task panicked: {e}", node.label))
            .unwrap_or_else(|e| panic!("{}: fcu_task RpcErr: {e:?}", node.label));
        assert_eq!(np_res.status, PayloadValidationStatus::Valid);
        assert_eq!(np_res.latest_valid_hash, Some(a2.hash()));
        assert_eq!(
            fcu_res.payload_status.status,
            PayloadValidationStatus::Valid
        );
        assert_eq!(fcu_res.payload_status.latest_valid_hash, Some(a2.hash()));
    }

    let snap_gated_a2 = gated_harness
        .assert_snapshot_parity(
            "after concurrent newPayload(A2) + FCU(A2)",
            3,
            &watched_accounts,
            &watched_slots,
        )
        .await;
    assert_eq!(snap_gated_a2.head_number, 2);
    assert_eq!(snap_gated_a2.head_hash, a2.hash());
    assert_eq!(
        snap_gated_a2.storage.get(&(STORAGE_RW_ADDR, slot_key(2))),
        Some(&Some(U256::from(0x7002u64)))
    );
    let _ = c3;
}

/// 5. Cancun-only `engine_newPayloadV3` + `engine_getPayloadV3` reorg equivalence across
///    BOTH `in-memory MPT` and `EthrexDbHybrid`, plus strict `-38005 Unsupported fork` checks
///    (`engine_newPayloadV4` rejected on Cancun, `engine_newPayloadV3` rejected on Prague).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn p0c4_cancun_newpayload_v3_and_fork_boundary_compliance() {
    let s0 = TestAccount::from_seed_byte(41);
    let accounts = [s0.clone()];
    let cancun_genesis = build_cancun_only_genesis(&accounts);
    let chain_id = cancun_genesis.config.chain_id;

    let branch_a = build_chain_blocks(
        &cancun_genesis,
        &[],
        11,
        BRANCH_A_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_A,
        vec![
            vec![s0.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 1, 0xc001),
                500_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                1,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 2, 0xc002),
                500_000,
            )],
        ],
    )
    .await;

    let branch_b = build_chain_blocks(
        &cancun_genesis,
        &[],
        12,
        BRANCH_B_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_B,
        vec![
            vec![s0.sign_eip1559(
                chain_id,
                0,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 1, 0xd001),
                500_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                1,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 3, 0xd002),
                500_000,
            )],
            vec![s0.sign_eip1559(
                chain_id,
                2,
                STORAGE_RW_ADDR,
                U256::zero(),
                encode_storage_rw_call(0, 3, 0xd003),
                500_000,
            )],
        ],
    )
    .await;

    let watched_accounts = vec![
        s0.address,
        STORAGE_RW_ADDR,
        BRANCH_A_FEE_RECIPIENT,
        BRANCH_B_FEE_RECIPIENT,
    ];
    let watched_slots = vec![
        (STORAGE_RW_ADDR, slot_key(1)),
        (STORAGE_RW_ADDR, slot_key(2)),
        (STORAGE_RW_ADDR, slot_key(3)),
    ];

    let cancun_harness = DualBackendHarness::new(&cancun_genesis, false).await;

    // Fork boundary check 1: `engine_newPayloadV4` on Cancun timestamp MUST return -38005 UnsupportedFork.
    let v4_on_cancun_r = cancun_harness
        .serial_mpt
        .new_payload_v4(&branch_a[0], vec![])
        .await;
    let v4_on_cancun_e = cancun_harness
        .ethrexdb
        .new_payload_v4(&branch_a[0], vec![])
        .await;
    assert_rpc_err_code(v4_on_cancun_r, -38005, "V4 on Cancun (in-memory MPT)");
    assert_rpc_err_code(v4_on_cancun_e, -38005, "V4 on Cancun (EthrexDbHybrid)");

    // Import Branch A via engine_newPayloadV3 -> canonicalize A2.
    for block in &branch_a {
        let st = cancun_harness.new_payload_v3_both(block).await;
        assert_eq!(st.status, PayloadValidationStatus::Valid);
        assert_eq!(st.latest_valid_hash, Some(block.hash()));
    }
    let fcu_a2 = cancun_harness
        .fcu_v3_both(
            branch_a[1].hash(),
            branch_a[0].hash(),
            branch_a[0].hash(),
            None,
        )
        .await;
    assert_eq!(fcu_a2.payload_status.status, PayloadValidationStatus::Valid);
    let snap_cancun_a2 = cancun_harness
        .assert_snapshot_parity("Cancun A2", 3, &watched_accounts, &watched_slots)
        .await;
    assert_eq!(snap_cancun_a2.head_number, 2);
    assert_eq!(snap_cancun_a2.head_hash, branch_a[1].hash());
    assert_eq!(snap_cancun_a2.safe_number, Some(1));
    assert_eq!(snap_cancun_a2.finalized_number, Some(1));
    assert_eq!(
        snap_cancun_a2.storage.get(&(STORAGE_RW_ADDR, slot_key(1))),
        Some(&Some(U256::from(0xc001u64)))
    );
    assert_eq!(
        snap_cancun_a2.storage.get(&(STORAGE_RW_ADDR, slot_key(2))),
        Some(&Some(U256::from(0xc002u64)))
    );

    // Reorg to Branch B (B1->B2->B3) via engine_newPayloadV3 + FCUv3!
    for block in &branch_b {
        let st = cancun_harness.new_payload_v3_both(block).await;
        assert_eq!(st.status, PayloadValidationStatus::Valid);
    }
    let fcu_b3 = cancun_harness
        .fcu_v3_both(
            branch_b[2].hash(),
            branch_b[1].hash(),
            branch_b[0].hash(),
            None,
        )
        .await;
    assert_eq!(fcu_b3.payload_status.status, PayloadValidationStatus::Valid);
    let snap_b3 = cancun_harness
        .assert_snapshot_parity(
            "Cancun reorg A2 -> B3",
            3,
            &watched_accounts,
            &watched_slots,
        )
        .await;
    assert_eq!(snap_b3.head_number, 3);
    assert_eq!(snap_b3.head_hash, branch_b[2].hash());
    assert_eq!(
        snap_b3.storage.get(&(STORAGE_RW_ADDR, slot_key(2))),
        Some(&None),
        "Cancun reorg must clear reverted Branch A slot(2)"
    );
    assert_eq!(
        snap_b3.storage.get(&(STORAGE_RW_ADDR, slot_key(3))),
        Some(&Some(U256::from(0xd003u64)))
    );

    // Build block B4 via FCUv3 + getPayloadV3 on Cancun and verify both backends agree.
    let attrs_b4 = PayloadAttributesV3 {
        timestamp: branch_b[2].header.timestamp + 12,
        prev_randao: H256::repeat_byte(0xc4),
        suggested_fee_recipient: BRANCH_C_FEE_RECIPIENT,
        withdrawals: Some(vec![]),
        parent_beacon_block_root: Some(H256::repeat_byte(0xc5)),
    };
    let attrs_b4_r = PayloadAttributesV3 {
        timestamp: attrs_b4.timestamp,
        prev_randao: attrs_b4.prev_randao,
        suggested_fee_recipient: attrs_b4.suggested_fee_recipient,
        withdrawals: attrs_b4.withdrawals.clone(),
        parent_beacon_block_root: attrs_b4.parent_beacon_block_root,
    };
    let fcu_build_r = cancun_harness
        .serial_mpt
        .fcu_v3(
            branch_b[2].hash(),
            branch_b[1].hash(),
            branch_b[0].hash(),
            Some(attrs_b4_r),
        )
        .await
        .unwrap_or_else(|e| panic!("in-memory MPT Cancun FCU build: {e:?}"));
    let fcu_build_e = cancun_harness
        .ethrexdb
        .fcu_v3(
            branch_b[2].hash(),
            branch_b[1].hash(),
            branch_b[0].hash(),
            Some(attrs_b4),
        )
        .await
        .unwrap_or_else(|e| panic!("EthrexDbHybrid Cancun FCU build: {e:?}"));
    let p3_r = cancun_harness
        .serial_mpt
        .get_payload_v3(
            fcu_build_r
                .payload_id
                .unwrap_or_else(|| panic!("in-memory MPT Cancun payloadId missing")),
        )
        .await
        .unwrap_or_else(|e| panic!("in-memory MPT getPayloadV3: {e:?}"));
    let p3_e = cancun_harness
        .ethrexdb
        .get_payload_v3(
            fcu_build_e
                .payload_id
                .unwrap_or_else(|| panic!("EthrexDbHybrid Cancun payloadId missing")),
        )
        .await
        .unwrap_or_else(|e| panic!("EthrexDbHybrid getPayloadV3: {e:?}"));
    assert_eq!(
        serde_json::to_value(&p3_r)
            .unwrap_or_else(|e| panic!("serialize in-memory MPT getPayloadV3 response: {e}")),
        serde_json::to_value(&p3_e)
            .unwrap_or_else(|e| panic!("serialize EthrexDbHybrid getPayloadV3 response: {e}")),
        "in-memory MPT vs EthrexDbHybrid getPayloadV3 full response mismatch"
    );

    // Fork boundary check 2: `engine_newPayloadV3` on Prague timestamp MUST return -38005 UnsupportedFork.
    let prague_genesis = build_prague_engine_genesis(&accounts);
    let prague_blocks = build_chain_blocks(
        &prague_genesis,
        &[],
        13,
        BRANCH_A_FEE_RECIPIENT,
        WITHDRAWAL_ADDR_A,
        vec![vec![]],
    )
    .await;
    let prague_harness = DualBackendHarness::new(&prague_genesis, false).await;
    let v3_on_prague_r = prague_harness
        .serial_mpt
        .new_payload_v3(&prague_blocks[0])
        .await;
    let v3_on_prague_e = prague_harness
        .ethrexdb
        .new_payload_v3(&prague_blocks[0])
        .await;
    assert_rpc_err_code(v3_on_prague_r, -38005, "V3 on Prague (in-memory MPT)");
    assert_rpc_err_code(v3_on_prague_e, -38005, "V3 on Prague (EthrexDbHybrid)");
}
