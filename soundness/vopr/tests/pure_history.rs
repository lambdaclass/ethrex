//! Run the VOPR DAG generator against disk and its independent account and slot models.
use ethrex_blockchain::Blockchain;
use ethrex_soundness_vopr::{
    VoprRng,
    corpus::{ChainDagBuilder, read_watched_accounts, read_watched_storage},
};
use ethrex_storage::{EngineType, Store};

#[tokio::test]
async fn pure_history_matches_seeded_dag_across_restarts() {
    for seed in [0x51a7_cafe, 0xdead_beef, 42] {
        let dir = tempfile::tempdir().expect("create history directory");
        let (mut dag, mut oracle) = ChainDagBuilder::new(seed).await.expect("build seeded DAG");
        let mut rng = VoprRng::from_seed(seed);
        let mut parent = oracle.genesis_hash;
        for round in 0..=3 {
            let mut store =
                Store::new(dir.path(), EngineType::EthrexDbPureRust).expect("open disk history");
            store
                .add_initial_state(dag.genesis.clone())
                .await
                .expect("load genesis");
            let chain = Blockchain::default_with_store(store.clone());
            for step in 0..=3 {
                let record = &oracle.blocks[&parent];
                assert_eq!(store.get_latest_block_header().hash(), parent);
                assert_eq!(
                    store.inline_merkle_v2_head_block(),
                    Some((record.number, parent, record.state_root))
                );
                assert_eq!(
                    read_watched_accounts(&store, parent, &dag.watched_accounts)
                        .expect("read watched accounts"),
                    record.accounts
                );
                assert_eq!(
                    read_watched_storage(&store, record.state_root, &dag.watched_slots)
                        .expect("read watched storage"),
                    record.storage
                );
                if step == 3 || round == 3 {
                    break;
                }
                let block = dag
                    .build_child_block(parent, 0, &mut rng, &mut oracle)
                    .await
                    .expect("build child");
                let number = block.header.number;
                parent = block.hash();
                chain
                    .add_block_pipeline(block, None)
                    .expect("execute child");
                store
                    .forkchoice_update(vec![(number, parent)], number, parent, None, None)
                    .await
                    .expect("publish child");
                oracle.set_canonical_tip(parent);
            }
            store
                .checkpoint_inline_merkle_v2_through(parent)
                .expect("seal round");
            drop(chain);
            store.shutdown().await.expect("close history");
        }
    }
}
