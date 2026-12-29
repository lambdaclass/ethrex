#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! Reproducible multi-core `EIP-7928 BAL` Gigagas/s benchmark for `ethrex` + `EthrexDB v6`.

pub mod generator;
pub mod runner;
pub mod workloads;

pub use generator::{
    GeneratedBlock, GeneratedCorpus, MAX_ACCOUNTS, MAX_TOTAL_BLOCKS, MAX_TOTAL_TXS, generate_corpus,
};
pub use runner::{
    BenchConfig, BlockMetrics, HardwareInfo, SequentialComparison, VerificationSummary,
    WorkloadReport, active_storage_engine_name, detect_hardware, ensure_isolated_storage_env,
    ensure_isolated_storage_env_with, read_peak_rss_mib, run_workload,
};
pub use workloads::{BenchAccount, BlockWorkloadStats, WorkloadKind};

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_blockchain::Blockchain;
    use ethrex_common::U256;
    use ethrex_common::utils::keccak;
    use ethrex_storage::{EngineType, Store};
    use std::ffi::OsString;
    use workloads::{
        DEFI_POOL_ADDR, DEFI_SWAP_SELECTOR, DEFI_SWAP_TOPIC, ERC20_ADDR, ERC20_TRANSFER_SELECTOR,
        ERC20_TRANSFER_TOPIC, INITIAL_ERC20_BALANCE, INITIAL_POOL_RESERVE, defi_pool_reserve_slot,
        defi_user_slot, erc20_balance_slot,
    };

    pub(crate) fn small_config(workload: WorkloadKind, conflict_ratio: f64) -> BenchConfig {
        BenchConfig {
            workload,
            blocks: 2,
            warmup_blocks: 1,
            txs_per_block: 24,
            accounts: 64,
            conflict_ratio,
            threads: 4,
            compare_sequential: true,
            seed: 42,
            cache_mib: 32,
            flat_cache_mib: 16,
            datadir: None,
        }
    }

    #[tokio::test]
    async fn osaka_rejects_duplicate_sequential_comparison() {
        let cfg = small_config(WorkloadKind::OsakaMixed, 0.25);
        let err = run_workload(cfg)
            .await
            .expect_err("both passes would be sequential");
        assert!(err.to_string().contains("--compare-sequential"));
    }

    #[tokio::test]
    async fn osaka_corpus_has_no_bal() {
        for workload in [
            WorkloadKind::OsakaMixed,
            WorkloadKind::OsakaCold,
            WorkloadKind::OsakaJumpStatic,
            WorkloadKind::OsakaJumpComputed,
            WorkloadKind::OsakaDirty,
            WorkloadKind::OsakaDelegateOnce,
            WorkloadKind::OsakaDelegated,
            WorkloadKind::OsakaCalls,
        ] {
            let corpus = generate_corpus(workload, 2, 4, 16, workload.default_conflict_ratio(), 42)
                .await
                .expect("generate Osaka blocks");
            for item in corpus.blocks {
                let header = item.block.header;
                assert!(corpus.genesis.config.is_osaka_activated(header.timestamp));
                assert!(
                    !corpus
                        .genesis
                        .config
                        .is_amsterdam_activated(header.timestamp)
                );
                assert!(header.block_access_list_hash.is_none());
                assert!(item.bal.is_none());
                assert!(header.gas_used > 4 * 21000);
            }
        }
    }

    #[tokio::test]
    async fn osaka_delegated_charges_one_cold_then_63_warm_accesses() -> anyhow::Result<()> {
        let direct = generate_corpus(WorkloadKind::OsakaCalls, 2, 4, 16, 0.0, 42).await?;
        let delegated = generate_corpus(WorkloadKind::OsakaDelegated, 2, 4, 16, 0.0, 42).await?;
        for (a, b) in direct.blocks.iter().zip(&delegated.blocks) {
            assert_eq!(
                b.block.header.gas_used,
                a.block.header.gas_used + 4 * (2600 + 63 * 100)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn osaka_churn_deletes_only_previous_keys() -> anyhow::Result<()> {
        check_churn(Store::new("churn-check", EngineType::InMemory)?).await
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn osaka_ethrexdb_churn_deletes_only_previous_keys() -> anyhow::Result<()> {
        ensure_isolated_storage_env()?;
        let dir = tempfile::tempdir()?;
        let config = small_config(WorkloadKind::OsakaChurn, 0.0);
        let store = runner::open_store_at(dir.path(), &config)?;
        assert!(store.is_inline_merkle_v2());
        assert!(store.slot_hashes().is_some());
        check_churn(store).await
    }

    async fn check_churn(mut store: Store) -> anyhow::Result<()> {
        let corpus = generate_corpus(WorkloadKind::OsakaChurn, 3, 4, 16, 0.0, 42).await?;
        store.add_initial_state(corpus.genesis).await?;
        let chain = Blockchain::default_with_store(store.clone());
        for item in corpus.blocks {
            assert!(item.bal.is_none());
            let header = item.block.header.clone();
            chain.add_block_pipeline_bal(item.block, None)?;
            for account in corpus.accounts.iter().take(4) {
                for number in 0..=header.number {
                    for i in 0..8u64 {
                        let key = (U256::from_big_endian(account.address.as_bytes()) << 32usize)
                            + U256::from((number << 8) + i);
                        let actual = store.get_storage_at_root(
                            header.state_root,
                            ERC20_ADDR,
                            ethrex_common::H256(key.to_big_endian()),
                        )?;
                        assert_eq!(
                            actual,
                            (number == header.number).then_some(U256::from(number))
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn osaka_nested_reverts_half_the_writes() -> anyhow::Result<()> {
        let corpus = generate_corpus(WorkloadKind::OsakaNested, 2, 4, 16, 0.0, 42).await?;
        let mut store = Store::new("nested-check", EngineType::InMemory)?;
        store.add_initial_state(corpus.genesis).await?;
        let chain = Blockchain::default_with_store(store.clone());
        for item in corpus.blocks {
            assert!(item.bal.is_none());
            let header = item.block.header.clone();
            chain.add_block(item.block)?;
            for account in corpus.accounts.iter().take(4) {
                let slot = erc20_balance_slot(account.address);
                assert_eq!(
                    store.get_storage_at_root(header.state_root, DEFI_POOL_ADDR, slot)?,
                    Some(U256::from(4 * header.number))
                );
            }
        }
        Ok(())
    }

    #[test]
    fn abi_selectors_and_event_topics_match_keccak_signatures() {
        let erc20_sel = keccak(b"transfer(address,uint256)");
        assert_eq!(&erc20_sel.as_bytes()[..4], &ERC20_TRANSFER_SELECTOR);

        let erc20_topic = keccak(b"Transfer(address,address,uint256)");
        assert_eq!(erc20_topic.as_bytes(), &ERC20_TRANSFER_TOPIC);

        let swap_sel = keccak(b"swap(uint256,uint256)");
        assert_eq!(&swap_sel.as_bytes()[..4], &DEFI_SWAP_SELECTOR);

        let swap_topic = keccak(b"Swap(uint256,uint256,uint256)");
        assert_eq!(swap_topic.as_bytes(), &DEFI_SWAP_TOPIC);
    }

    #[test]
    fn rejects_external_ethrexdb_sidecar_path_env_vars() {
        assert!(ensure_isolated_storage_env_with(|_| None).is_ok());
        assert!(ensure_isolated_storage_env_with(|_| Some(OsString::new())).is_ok());

        let err = ensure_isolated_storage_env_with(|k| {
            (k == "ETHREXDB_CODE_SLAB_PATH").then(|| OsString::from("/var/lib/live-node/code.slab"))
        });
        assert!(err.is_err());

        let err2 = ensure_isolated_storage_env_with(|k| {
            (k == "ETHREXDB_SFLT_PATH").then(|| OsString::from("/var/lib/live-node/slots.sflt"))
        });
        assert!(err2.is_err());
    }

    #[tokio::test]
    async fn eth_transfers_parallel_bal_matches_sequential_state_roots() {
        let cfg = small_config(WorkloadKind::EthTransfers, 0.0);
        let report = run_workload(cfg)
            .await
            .unwrap_or_else(|e| panic!("eth-transfers benchmark failed: {e:#}"));

        assert_eq!(report.total_measured_blocks, 2);
        assert_eq!(report.total_txs, 48);
        assert_eq!(report.total_gas, 48 * 21_000);
        assert!(report.exec_gigagas_per_sec > 0.0);
        assert!(report.e2e_pipeline_gigagas_per_sec > 0.0);
        assert!(report.e2e_durable_gigagas_per_sec > 0.0);
        assert!(report.verification.e2e_state_roots_verified);
        assert!(report.verification.e2e_receipts_recomputed_verified);
        assert!(report.verification.e2e_persistence_drained);
        assert_eq!(
            report.verification.e2e_durable_checkpoint_verified,
            cfg!(feature = "ethrexdb")
        );
        assert!(report.verification.exec_only_receipts_and_gas_verified);
        let seq = report
            .sequential
            .as_ref()
            .unwrap_or_else(|| panic!("expected sequential comparison"));
        assert!(seq.state_roots_matched);
        assert!(seq.seq_exec_gigagas_per_sec > 0.0);
        assert!(seq.seq_e2e_pipeline_gigagas_per_sec > 0.0);
        assert!(seq.seq_e2e_durable_gigagas_per_sec > 0.0);
        assert_eq!(seq.exec_speedup.is_some(), cfg!(feature = "rayon"));
        assert_eq!(seq.e2e_pipeline_speedup.is_some(), cfg!(feature = "rayon"));
        assert_eq!(seq.e2e_durable_speedup.is_some(), cfg!(feature = "rayon"));
    }

    #[tokio::test]
    async fn erc20_transfers_updates_exact_balances_and_matches_sequential() {
        let cfg = small_config(WorkloadKind::Erc20Transfers, 0.25);
        let report = run_workload(cfg)
            .await
            .unwrap_or_else(|e| panic!("erc20-transfers benchmark failed: {e:#}"));

        assert_eq!(report.total_measured_blocks, 2);
        assert_eq!(report.total_txs, 48);
        assert!(
            report.total_gas > 48 * 25_000,
            "ERC-20 transfers should execute real SLOAD/SSTORE/LOG3 work (gas={})",
            report.total_gas
        );
        let seq = report
            .sequential
            .as_ref()
            .unwrap_or_else(|| panic!("expected sequential comparison"));
        assert!(seq.state_roots_matched);

        // Verify exact ERC-20 post-state balances on a clean 1-block disjoint run.
        let corpus = generate_corpus(WorkloadKind::Erc20Transfers, 1, 4, 16, 0.0, 99)
            .await
            .unwrap_or_else(|e| panic!("generate 1-block erc20 corpus: {e:#}"));
        let mut store = Store::new("erc20-state-check", EngineType::InMemory)
            .unwrap_or_else(|e| panic!("create in-memory store: {e}"));
        store
            .add_initial_state(corpus.genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("init genesis: {e}"));
        let chain = Blockchain::default_with_store(store.clone());
        chain
            .add_block(corpus.blocks[0].block.clone())
            .unwrap_or_else(|e| panic!("add_block: {e}"));

        let state_root = corpus.blocks[0].block.header.state_root;
        let active_accounts = corpus.accounts.len() - 1;
        let half = active_accounts / 2;
        for tx_idx in 0..4usize {
            let amount = U256::from(10u64 + (tx_idx as u64 % 100));
            let sender = corpus.accounts[tx_idx % half].address;
            let receiver = corpus.accounts[half + (tx_idx % (active_accounts - half))].address;

            let sender_bal = store
                .get_storage_at_root(state_root, ERC20_ADDR, erc20_balance_slot(sender))
                .unwrap_or_else(|e| panic!("read sender balance: {e}"))
                .unwrap_or_else(|| panic!("missing sender balance"));
            let receiver_bal = store
                .get_storage_at_root(state_root, ERC20_ADDR, erc20_balance_slot(receiver))
                .unwrap_or_else(|e| panic!("read receiver balance: {e}"))
                .unwrap_or_else(|| panic!("missing receiver balance"));
            assert_eq!(sender_bal, U256::from(INITIAL_ERC20_BALANCE) - amount);
            assert_eq!(receiver_bal, U256::from(INITIAL_ERC20_BALANCE) + amount);
        }
    }

    #[tokio::test]
    async fn mixed_defi_preserves_constant_product_and_matches_all_paths() {
        let cfg = small_config(WorkloadKind::MixedDefi, 0.35);
        let report = run_workload(cfg)
            .await
            .unwrap_or_else(|e| panic!("mixed-defi benchmark failed: {e:#}"));

        assert_eq!(report.total_measured_blocks, 2);
        assert_eq!(report.total_txs, 48);
        let seq = report
            .sequential
            .as_ref()
            .unwrap_or_else(|| panic!("expected sequential comparison"));
        assert!(seq.state_roots_matched);

        // Verify exact AMM constant-product rounding (`amount_out == 999_999`, `k_after >= k_before`)
        // on a 100%-contended 1-tx swap into pool 0, plus cross-check `Blockchain::add_block`.
        let corpus = generate_corpus(WorkloadKind::MixedDefi, 1, 1, 8, 1.0, 77)
            .await
            .unwrap_or_else(|e| panic!("generate 1-tx amm corpus: {e:#}"));
        let mut store = Store::new("amm-state-check", EngineType::InMemory)
            .unwrap_or_else(|e| panic!("create in-memory store: {e}"));
        store
            .add_initial_state(corpus.genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("init genesis: {e}"));
        let chain = Blockchain::default_with_store(store.clone());
        chain
            .add_block(corpus.blocks[0].block.clone())
            .unwrap_or_else(|e| panic!("add_block: {e}"));

        let state_root = corpus.blocks[0].block.header.state_root;
        let r0 = store
            .get_storage_at_root(state_root, DEFI_POOL_ADDR, defi_pool_reserve_slot(0, 0))
            .unwrap_or_else(|e| panic!("read r0: {e}"))
            .unwrap_or_else(|| panic!("missing r0"));
        let r1 = store
            .get_storage_at_root(state_root, DEFI_POOL_ADDR, defi_pool_reserve_slot(0, 1))
            .unwrap_or_else(|e| panic!("read r1: {e}"))
            .unwrap_or_else(|| panic!("missing r1"));
        let user_out = store
            .get_storage_at_root(
                state_root,
                DEFI_POOL_ADDR,
                defi_user_slot(corpus.accounts[0].address),
            )
            .unwrap_or_else(|e| panic!("read user slot: {e}"))
            .unwrap_or_else(|| panic!("missing user slot"));

        let init_r = U256::from(INITIAL_POOL_RESERVE);
        let amount_in = U256::from(1_000_000u64);
        let expected_out = U256::from(999_999u64);
        assert_eq!(r0, init_r + amount_in);
        assert_eq!(r1, init_r - expected_out);
        assert!(
            r0 * r1 >= init_r * init_r,
            "constant-product invariant violated: k_after={} < k_before={}",
            r0 * r1,
            init_r * init_r
        );
        // User slot starts pre-seeded at 1.
        assert_eq!(user_out, U256::from(1u64) + expected_out);

        // Verify JSON report round-trip serialization.
        let json = serde_json::to_string(&report)
            .unwrap_or_else(|e| panic!("serialize report to json: {e}"));
        let decoded: WorkloadReport =
            serde_json::from_str(&json).unwrap_or_else(|e| panic!("deserialize json report: {e}"));
        assert_eq!(decoded.total_gas, report.total_gas);
        assert_eq!(decoded.blocks.len(), 2);
    }

    #[tokio::test]
    async fn datadir_never_deletes_preexisting_user_files() {
        let base = tempfile::tempdir().unwrap_or_else(|e| panic!("create base dir: {e}"));
        let sentinel_dir = base.path().join("eth-transfers-par-e2e");
        std::fs::create_dir_all(&sentinel_dir)
            .unwrap_or_else(|e| panic!("create sentinel dir: {e}"));
        let sentinel_file = sentinel_dir.join("do-not-delete.txt");
        std::fs::write(&sentinel_file, b"precious-user-data")
            .unwrap_or_else(|e| panic!("write sentinel file: {e}"));

        let mut cfg = small_config(WorkloadKind::EthTransfers, 0.0);
        cfg.blocks = 1;
        cfg.warmup_blocks = 0;
        cfg.txs_per_block = 4;
        cfg.accounts = 16;
        cfg.compare_sequential = false;
        cfg.datadir = Some(base.path().to_path_buf());

        let report = run_workload(cfg)
            .await
            .unwrap_or_else(|e| panic!("zero-warmup datadir run failed: {e:#}"));
        assert_eq!(report.total_measured_blocks, 1);

        let preserved = std::fs::read(&sentinel_file)
            .unwrap_or_else(|e| panic!("sentinel file was deleted or unreadable: {e}"));
        assert_eq!(preserved, b"precious-user-data");
    }

    #[tokio::test]
    async fn rejects_invalid_config_and_aggregate_corpus_bounds() {
        let mut bad_ratio = small_config(WorkloadKind::EthTransfers, 1.5);
        assert!(run_workload(bad_ratio.clone()).await.is_err());

        bad_ratio.conflict_ratio = f64::NAN;
        assert!(run_workload(bad_ratio).await.is_err());

        let mut zero_threads = small_config(WorkloadKind::EthTransfers, 0.0);
        zero_threads.threads = 0;
        assert!(run_workload(zero_threads).await.is_err());

        let mut huge_blocks = small_config(WorkloadKind::EthTransfers, 0.0);
        huge_blocks.blocks = usize::MAX;
        assert!(run_workload(huge_blocks).await.is_err());

        let mut over_rlp_txs = small_config(WorkloadKind::Erc20Transfers, 0.0);
        over_rlp_txs.txs_per_block = WorkloadKind::Erc20Transfers.max_txs_per_block() + 1;
        assert!(run_workload(over_rlp_txs).await.is_err());

        // Individually valid blocks (50) and txs_per_block (10,000), but product 500,000 > MAX_TOTAL_TXS.
        let mut over_aggregate = small_config(WorkloadKind::EthTransfers, 0.0);
        over_aggregate.blocks = 50;
        over_aggregate.warmup_blocks = 0;
        over_aggregate.txs_per_block = 10_000;
        assert!(run_workload(over_aggregate).await.is_err());

        // Contended transfer workload with only 2 accounts cannot keep treasury separate.
        let mut tiny_contended = small_config(WorkloadKind::EthTransfers, 0.5);
        tiny_contended.accounts = 2;
        assert!(run_workload(tiny_contended).await.is_err());
    }
}
