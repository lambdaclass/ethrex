use ethrex::{
    initializers::{init_blockchain, init_store, regenerate_head_state},
    utils::read_chain_file,
};
use ethrex_blockchain::{BlockchainOptions, fork_choice::apply_fork_choice_with_deep_reorg};
use ethrex_common::H256;
use ethrex_config::networks::{Network, PublicNetwork};
use eyre::{OptionExt, ensure};
use std::{path::Path, sync::Arc, time::Instant};
#[tokio::main]
async fn main() -> eyre::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [datadir, blocks] = &args[..] else {
        eyre::bail!("need copy and blocks");
    };
    ensure!(
        std::fs::canonicalize(datadir)?
            == std::fs::canonicalize(
                Path::new(&std::env::var("HOME")?)
                    .join("replay/ethrex-mainnet-26723627-174b3f6/db/mainnet")
            )?
    );
    let blocks = read_chain_file(Path::new(blocks)).map_err(|e| eyre::eyre!("{e:#}"))?;

    let started = Instant::now();
    let genesis = Network::PublicNetwork(PublicNetwork::Mainnet).get_genesis()?;
    let store = init_store(Path::new(datadir), genesis).await?;
    let node = init_blockchain(store.clone(), BlockchainOptions::default());
    let durable = store
        .inline_merkle_v2_durable_head_block()
        .ok_or_eyre("no state on disk")?;
    regenerate_head_state(&store, &node).await?;
    node.set_synced();
    let (_, head) = store.canonical_head_snapshot();
    println!(
        "NOTE,state on disk {} head {} after {:?}",
        durable.0,
        head.number,
        started.elapsed()
    );
    ensure!(
        blocks
            .first()
            .is_some_and(|block| block.header.parent_hash == head.hash()),
        "the first block does not follow the head"
    );

    ensure!(blocks.len() == 293);
    store.wait_for_persistence_idle().await?;
    ethrex_storage::trace::report(0);
    for block in blocks {
        let n = block.header.number;
        let expected = (n, block.hash(), block.header.state_root);
        let worker = Arc::clone(&node);
        tokio::task::spawn_blocking(move || worker.add_block_pipeline(block, None))
            .await?
            .map_err(|err| eyre::eyre!("{err:?}"))?;
        ensure!(store.inline_merkle_v2_head_block() == Some(expected));
        apply_fork_choice_with_deep_reorg(&node, expected.1, H256::zero(), H256::zero()).await?;
        store.wait_for_persistence_idle().await?;
        ethrex_storage::trace::report(n);
    }
    Ok(())
}
