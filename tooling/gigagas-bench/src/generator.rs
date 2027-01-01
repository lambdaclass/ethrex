use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
use ethrex_common::types::block_access_list::BlockAccessList;
use ethrex_common::types::{
    Block, ELASTICITY_MULTIPLIER, Genesis, GenesisAccount, compute_receipts_root_and_logs_bloom,
};
use ethrex_common::{Address, H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{EngineType, Store};
use ethrex_vm::system_contracts::SYSTEM_CONTRACTS;

use crate::workloads::{
    BenchAccount, BlockWorkloadStats, DEFI_POOL_ADDR, ERC20_ADDR, FEE_RECIPIENT,
    INITIAL_ERC20_BALANCE, INITIAL_POOL_RESERVE, NUM_HOT_POOLS, WorkloadKind,
    build_block_transactions, defi_pool_bytecode, defi_pool_reserve_slot, defi_user_slot,
    erc20_balance_slot, erc20_bytecode, generate_accounts,
};

/// Embedded Amsterdam (`EIP-7928 BAL`) genesis template carrying the canonical system contract
/// predeploys (EIP-4788, EIP-2935, EIP-6110, EIP-7002, EIP-7251, EIP-8282).
const AMSTERDAM_GENESIS_JSON: &str = include_str!("../../../fixtures/genesis/l1-bal.json");

/// Practical upper bounds guarding CLI/library callers against accidental OOM, allocation panics,
/// or exceeding Ethereum's 8 MiB Osaka RLP block-size limit.
pub const MAX_TOTAL_BLOCKS: usize = 1_000;
pub const MAX_TOTAL_TXS: usize = 250_000;
pub const MAX_ACCOUNTS: usize = 250_000;

/// A generated, cryptographically valid block with its EIP-7928 BAL on Amsterdam only.
#[derive(Clone)]
pub struct GeneratedBlock {
    pub block: Block,
    pub bal: Option<Arc<BlockAccessList>>,
    pub stats: BlockWorkloadStats,
}

/// Complete deterministic benchmark corpus: fork-specific genesis + consecutive valid blocks.
pub struct GeneratedCorpus {
    pub genesis: Genesis,
    pub accounts: Vec<BenchAccount>,
    pub blocks: Vec<GeneratedBlock>,
}

/// Build a self-contained Osaka or Amsterdam genesis with:
/// - all canonical Amsterdam system contracts,
/// - `accounts` pre-funded with `1,000,000 ETH` each,
/// - deployed ERC-20 contract with pre-seeded per-account token balances,
/// - deployed AMM pool contract with pre-seeded hot liquidity pools,
/// - a block gas limit sized for `txs_per_block` transactions.
pub fn build_benchmark_genesis(
    workload: WorkloadKind,
    txs_per_block: usize,
    accounts: &[BenchAccount],
) -> Result<Genesis> {
    let mut genesis: Genesis = serde_json::from_str(AMSTERDAM_GENESIS_JSON)
        .context("parse embedded Amsterdam genesis fixture")?;

    // Keep ONLY the canonical system contracts from the fixture (drop unrelated fixture EOAs)
    // so genesis state stays lean and deterministic.
    let system_addrs: Vec<Address> = SYSTEM_CONTRACTS.iter().map(|c| c.address).collect();
    genesis.alloc.retain(|addr, _| system_addrs.contains(addr));

    // Size the block gas limit generously so every generated transaction fits in one
    // block (EIP-1559 base fee starts at 1 gwei in genesis and adjusts normally per block).
    let needed_gas = (txs_per_block as u64)
        .checked_mul(workload.max_gas_per_tx())
        .and_then(|v| v.checked_mul(2))
        .context("block gas limit calculation overflowed u64")?;
    genesis.gas_limit = needed_gas.max(60_000_000);
    genesis.base_fee_per_gas = Some(1_000_000_000);

    let rich_eth = U256::from(1_000_000u64) * U256::from(1_000_000_000_000_000_000u128);
    for acc in accounts {
        genesis.alloc.insert(
            acc.address,
            GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: rich_eth,
                nonce: 0,
            },
        );
    }

    // Deploy ERC-20 contract with pre-seeded balances for every benchmark account.
    if matches!(
        workload,
        WorkloadKind::Erc20Transfers | WorkloadKind::MixedDefi | WorkloadKind::OsakaMixed
    ) {
        let mut erc20_storage = BTreeMap::new();
        let initial_tokens = U256::from(INITIAL_ERC20_BALANCE);
        for acc in accounts {
            let slot = U256::from_big_endian(erc20_balance_slot(acc.address).as_bytes());
            erc20_storage.insert(slot, initial_tokens);
        }
        genesis.alloc.insert(
            ERC20_ADDR,
            GenesisAccount {
                code: erc20_bytecode()?,
                storage: erc20_storage,
                balance: U256::zero(),
                nonce: 1,
            },
        );
    }

    // Deploy hot synthetic constant-product AMM pools for `mixed-defi`.
    if matches!(workload, WorkloadKind::MixedDefi | WorkloadKind::OsakaMixed) {
        let mut pool_storage = BTreeMap::new();
        let initial_reserve = U256::from(INITIAL_POOL_RESERVE);
        for pool_id in 0..NUM_HOT_POOLS {
            let r0 = U256::from_big_endian(defi_pool_reserve_slot(pool_id, 0).as_bytes());
            let r1 = U256::from_big_endian(defi_pool_reserve_slot(pool_id, 1).as_bytes());
            pool_storage.insert(r0, initial_reserve);
            pool_storage.insert(r1, initial_reserve);
        }
        // Pre-seed per-caller output balance slots to non-zero so swaps measure steady-state EVM
        // execution gas rather than Amsterdam EIP-8037 cold state-creation gas.
        let one = U256::from(1u64);
        for acc in accounts {
            let slot = U256::from_big_endian(defi_user_slot(acc.address).as_bytes());
            pool_storage.insert(slot, one);
        }
        genesis.alloc.insert(
            DEFI_POOL_ADDR,
            GenesisAccount {
                code: defi_pool_bytecode()?,
                storage: pool_storage,
                balance: U256::zero(),
                nonce: 1,
            },
        );
    }

    if workload.osaka() {
        genesis.config.amsterdam_time = None;
        let mut code = Vec::new();
        match workload {
            WorkloadKind::OsakaChurn => {
                // Write eight new keys and delete the previous block's eight.
                // The raw slot is (caller << 32) + (block << 8) + i.
                for i in 0..8 {
                    // SSTORE(previous, 0), with a no-op for the first block.
                    code.extend([0x5f, 0x60, 1, 0x43, 0x03]);
                    code.extend([
                        0x60, 8, 0x1b, 0x33, 0x60, 32, 0x1b, 0x01, 0x60, i, 0x01, 0x55,
                    ]);
                    // SSTORE(current, NUMBER).
                    code.extend([0x43, 0x43]);
                    code.extend([
                        0x60, 8, 0x1b, 0x33, 0x60, 32, 0x1b, 0x01, 0x60, i, 0x01, 0x55,
                    ]);
                }
            }
            WorkloadKind::OsakaCold => {
                // SSTORE((caller << 8) + i, NUMBER), distinct cold keys per transaction.
                for i in 0..16 {
                    code.extend([0x43, 0x33, 0x60, 8, 0x1b, 0x60, i, 0x01, 0x55]);
                }
            }
            WorkloadKind::OsakaJumpStatic | WorkloadKind::OsakaJumpComputed => {
                // Count down from 10,000. Each taken JUMPI targets the JUMPDEST at pc 3.
                code.extend([0x61, 0x27, 0x10, 0x5b, 0x60, 1, 0x90, 0x03, 0x80, 0x60, 3]);
                if matches!(workload, WorkloadKind::OsakaJumpComputed) {
                    // PUSH0, ADD keeps the target at 3 but separates PUSH1 from JUMPI.
                    code.extend([0x5f, 0x01]);
                }
                code.extend([0x57, 0x00]);
            }
            WorkloadKind::OsakaDirty => {
                // One cold write then 127 warm updates of the same slot.
                for i in 1..=128 {
                    code.extend([0x60, i, 0x33, 0x55]);
                }
            }
            WorkloadKind::OsakaNested => {
                let (parent, child) = crate::workloads::nested_storage_code()?;
                code.extend_from_slice(&parent);
                genesis.alloc.insert(
                    DEFI_POOL_ADDR,
                    GenesisAccount {
                        code: child,
                        storage: BTreeMap::new(),
                        balance: U256::zero(),
                        nonce: 1,
                    },
                );
            }
            WorkloadKind::OsakaDelegateOnce => {
                // A single CALL per transaction. Unique delegate hashes prevent
                // amortizing first insertion across transactions in a block.
                for i in 0..txs_per_block {
                    let (authority, delegate) = crate::workloads::delegate_once_addresses(i);
                    let mut indicator = ethrex_common::types::EIP7702_DELEGATION_PREFIX.to_vec();
                    indicator.extend_from_slice(delegate.as_bytes());
                    // Return the transaction index plus one as a nonzero word.
                    let [hi, lo] = u16::try_from(i + 1)?.to_be_bytes();
                    let implementation = vec![0x61, hi, lo, 0x5f, 0x52, 0x60, 32, 0x5f, 0xf3];
                    for (addr, bytes) in [(authority, indicator), (delegate, implementation)] {
                        genesis.alloc.insert(
                            addr,
                            GenesisAccount {
                                code: Bytes::from(bytes),
                                storage: BTreeMap::new(),
                                balance: U256::zero(),
                                nonce: 1,
                            },
                        );
                    }
                }
                // CALL(calldataload(0)), require success and the expected return
                // word, derived from the low 16 bits of the authority address.
                code.extend([
                    0x60, 32, 0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x35, 0x5a, 0xf1, 0x5f, 0x51, 0x5f,
                    0x35, 0x61, 0xff, 0xff, 0x16, 0x60, 1, 0x01, 0x14, 0x16,
                ]);
                let dest = u16::try_from(code.len() + 5)?;
                code.push(0x61);
                code.extend(dest.to_be_bytes());
                code.extend([0x57, 0xfe, 0x5b]);
            }
            WorkloadKind::OsakaCalls | WorkloadKind::OsakaDelegated => {
                let stop = Bytes::from_static(&[0x00]);
                let target_code = if matches!(workload, WorkloadKind::OsakaDelegated) {
                    // Preinstall an EIP-7702 delegation so this isolates target
                    // resolution without charging authorization-list processing.
                    let delegate = Address::repeat_byte(0xd7);
                    genesis.alloc.insert(
                        delegate,
                        GenesisAccount {
                            code: stop,
                            storage: BTreeMap::new(),
                            balance: U256::zero(),
                            nonce: 1,
                        },
                    );
                    let mut indicator = ethrex_common::types::EIP7702_DELEGATION_PREFIX.to_vec();
                    indicator.extend_from_slice(delegate.as_bytes());
                    Bytes::from(indicator)
                } else {
                    stop
                };
                genesis.alloc.insert(
                    DEFI_POOL_ADDR,
                    GenesisAccount {
                        code: target_code,
                        storage: BTreeMap::new(),
                        balance: U256::zero(),
                        nonce: 1,
                    },
                );
                // Alternate CALL and CALLCODE to a STOP contract. Reject any child failure.
                for i in 0..64 {
                    code.extend([0x5f, 0x5f, 0x5f, 0x5f, 0x5f, 0x73]);
                    code.extend(DEFI_POOL_ADDR.as_bytes());
                    code.extend([0x5a, if i % 2 == 0 { 0xf1 } else { 0xf2 }]);
                    let dest = u16::try_from(code.len() + 5)?;
                    code.push(0x61);
                    code.extend(dest.to_be_bytes());
                    code.extend([0x57, 0xfe, 0x5b]);
                }
            }
            _ => {}
        }
        if !code.is_empty() {
            genesis.alloc.insert(
                ERC20_ADDR,
                GenesisAccount {
                    code: code.into(),
                    storage: BTreeMap::new(),
                    balance: U256::zero(),
                    nonce: 1,
                },
            );
        }
    }
    Ok(genesis)
}

/// Generate `total_blocks` consecutive, cryptographically valid blocks with exact
/// `state_root`, `receipts_root`, `logs_bloom`, `gas_used`, `requests_hash`, and the EIP-7928 BAL when active.
pub async fn generate_corpus(
    workload: WorkloadKind,
    total_blocks: usize,
    txs_per_block: usize,
    num_accounts: usize,
    conflict_ratio: f64,
    seed: u64,
) -> Result<GeneratedCorpus> {
    let max_txs = workload.max_txs_per_block();
    ensure!(
        (1..=MAX_TOTAL_BLOCKS).contains(&total_blocks),
        "total_blocks must be in 1..={MAX_TOTAL_BLOCKS}, got {total_blocks}"
    );
    ensure!(
        (1..=max_txs).contains(&txs_per_block),
        "txs_per_block for {} must be in 1..={max_txs}, got {txs_per_block}",
        workload.as_str()
    );
    let total_txs = total_blocks
        .checked_mul(txs_per_block)
        .context("total_blocks * txs_per_block overflowed usize")?;
    ensure!(
        total_txs <= MAX_TOTAL_TXS,
        "total corpus transactions ({total_txs}) exceeds maximum {MAX_TOTAL_TXS}"
    );
    ensure!(
        (2..=MAX_ACCOUNTS).contains(&num_accounts),
        "accounts must be in 2..={MAX_ACCOUNTS}, got {num_accounts}"
    );

    let accounts = generate_accounts(seed, num_accounts)?;
    let genesis = build_benchmark_genesis(workload, txs_per_block, &accounts)?;

    let mut store = Store::new("gigagas-generator", EngineType::InMemory)
        .context("create in-memory generator store")?;
    store
        .add_initial_state(genesis.clone())
        .await
        .context("initialize generator genesis state")?;

    let chain_id = store.get_chain_config().chain_id;
    let blockchain = Blockchain::default_with_store(store.clone());

    let mut parent_header = store
        .get_block_header(0)
        .context("read generator genesis header")?
        .context("generator genesis header missing")?;

    let mut nonces = vec![0u64; accounts.len()];
    let mut blocks = Vec::with_capacity(total_blocks);

    for block_idx in 0..total_blocks {
        let (txs, stats) = build_block_transactions(
            workload,
            chain_id,
            block_idx,
            txs_per_block,
            conflict_ratio,
            &accounts,
            &mut nonces,
        )?;
        let expected_tx_count = txs.len();

        let args = BuildPayloadArgs {
            parent: parent_header.hash(),
            timestamp: parent_header.timestamp.saturating_add(12),
            fee_recipient: FEE_RECIPIENT,
            random: H256::from_low_u64_be((block_idx as u64).saturating_add(1)),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::from_low_u64_be(0x1000 + block_idx as u64)),
            slot_number: (!workload.osaka()).then_some((block_idx as u64).saturating_add(1)),
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: parent_header.gas_limit,
        };
        let template = create_payload(&args, &store, Bytes::new())
            .with_context(|| format!("create payload template for block {}", block_idx + 1))?;
        let built = blockchain
            .build_payload_with_transactions(template, txs)
            .with_context(|| format!("build payload for block {}", block_idx + 1))?;

        let block = built.payload;
        ensure!(
            block.body.transactions.len() == expected_tx_count,
            "block {} included {} txs, expected {}",
            block.header.number,
            block.body.transactions.len(),
            expected_tx_count
        );
        let bal_arc = if workload.osaka() {
            ensure!(
                built.block_access_list.is_none() && block.header.block_access_list_hash.is_none(),
                "unexpected Osaka BAL"
            );
            None
        } else {
            let bal = built.block_access_list.with_context(|| {
                format!(
                    "Amsterdam block {} missing generated BAL",
                    block.header.number
                )
            })?;

            let expected_bal_hash = block.header.block_access_list_hash.with_context(|| {
                format!(
                    "Amsterdam block {} missing block_access_list_hash",
                    block.header.number
                )
            })?;
            ensure!(
                bal.compute_hash(&NativeCrypto) == expected_bal_hash,
                "generated BAL hash mismatch at block {}",
                block.header.number
            );
            bal.validate_ordering().map_err(|e| {
                anyhow::anyhow!(
                    "generated BAL ordering error at block {}: {e}",
                    block.header.number
                )
            })?;

            Some(Arc::new(bal))
        };
        // Advance generator store so block N+1 builds on exact post-state of block N, and verify
        // that every generated transaction succeeded (no silent bytecode reverts).
        blockchain
            .add_block_pipeline_bal(block.clone(), bal_arc.clone())
            .with_context(|| format!("generator import block {}", block.header.number))?;

        let receipts = store
            .get_receipts_for_block(&block.hash())
            .await
            .with_context(|| {
                format!("read generated receipts for block {}", block.header.number)
            })?;
        ensure!(
            receipts.len() == expected_tx_count,
            "block {} stored {} receipts, expected {}",
            block.header.number,
            receipts.len(),
            expected_tx_count
        );
        for (tx_i, receipt) in receipts.iter().enumerate() {
            ensure!(
                receipt.succeeded,
                "generated workload transaction {tx_i} reverted in block {} (workload={})",
                block.header.number,
                workload.as_str()
            );
        }
        let (calc_receipts_root, calc_bloom) =
            compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto);
        ensure!(
            calc_receipts_root == block.header.receipts_root
                && calc_bloom == block.header.logs_bloom,
            "receipts root or logs bloom mismatch during generation at block {}",
            block.header.number
        );

        parent_header = block.header.clone();
        blocks.push(GeneratedBlock {
            block,
            bal: bal_arc,
            stats,
        });
    }

    Ok(GeneratedCorpus {
        genesis,
        accounts,
        blocks,
    })
}
