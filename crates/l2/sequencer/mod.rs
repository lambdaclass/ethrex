use std::path::PathBuf;
use std::sync::Arc;

use crate::sequencer::admin_server::start_api;
use crate::sequencer::errors::SequencerError;
use crate::sequencer::state_updater::StateUpdater;
use crate::{BlockFetcher, SequencerConfig};
use block_producer::BlockProducer;
use ethrex_blockchain::Blockchain;
use ethrex_common::Address;
use ethrex_common::types::Genesis;
use ethrex_l2_common::prover::ProverType;
use ethrex_monitor::{EthrexMonitor, MonitorConfig as ExternalMonitorConfig};
use ethrex_rpc::SubscriptionManager;
use ethrex_storage::Store;
use ethrex_storage_rollup::StoreRollup;
use l1_committer::L1Committer;
use l1_proof_sender::L1ProofSender;
use l1_watcher::L1Watcher;
#[cfg(feature = "metrics")]
use metrics::MetricsGatherer;
use proof_coordinator::ProofCoordinator;
use reqwest::Url;
use spawned_concurrency::tasks::ActorRef;
use std::pin::Pin;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};
use utils::get_needed_proof_types;

mod admin_server;
pub mod block_producer;
mod checkpoint_generations;
pub mod l1_committer;
pub mod l1_proof_sender;
pub mod l1_proof_verifier;
pub mod l1_watcher;
#[cfg(feature = "metrics")]
pub mod metrics;
pub mod proof_coordinator;
mod speculative_block;
pub use ethrex_l2_common::sequencer_state::{SequencerState, SequencerStatus, TrustedSequencer};
pub mod state_updater;

pub mod native_rollup;

pub mod configs;
pub mod errors;
pub mod setup;
pub mod utils;

pub fn initial_sequencer_status(cfg: &SequencerConfig) -> SequencerStatus {
    sequencer_status_at_start(cfg.based.enabled, cfg.state_updater.start_at)
}

pub fn initial_trusted_sequencer(cfg: &SequencerConfig) -> TrustedSequencer {
    trusted_sequencer_at_start(cfg.based.enabled, cfg.l1_committer.signer.address())
}

fn sequencer_status_at_start(based: bool, start_at: u64) -> SequencerStatus {
    if based {
        SequencerStatus::default()
    } else if start_at > 0 {
        SequencerStatus::Syncing
    } else {
        SequencerStatus::Sequencing
    }
}

fn trusted_sequencer_at_start(based: bool, committer: Address) -> TrustedSequencer {
    if based {
        TrustedSequencer::new(None)
    } else {
        TrustedSequencer::new(Some(committer))
    }
}

/// `sequencer_state` and `trusted_sequencer` are shared with the L2 P2P capability, and must
/// start as [`initial_sequencer_status`] and [`initial_trusted_sequencer`] of `cfg`.
#[expect(clippy::too_many_arguments)]
#[allow(clippy::result_large_err)]
pub async fn start_l2(
    store: Store,
    rollup_store: StoreRollup,
    blockchain: Arc<Blockchain>,
    cfg: SequencerConfig,
    sequencer_state: SequencerState,
    trusted_sequencer: TrustedSequencer,
    cancellation_token: CancellationToken,
    l2_url: Url,
    genesis: Genesis,
    checkpoints_dir: PathBuf,
    l2_gas_limit: u64,
    subscription_manager: Option<ActorRef<SubscriptionManager>>,
) -> Result<
    (
        Option<ActorRef<L1Committer>>,
        Option<ActorRef<BlockProducer>>,
        Pin<Box<dyn Future<Output = Result<(), errors::SequencerError>> + Send>>,
    ),
    errors::SequencerError,
> {
    let initial_status = sequencer_state.status();

    if let Some(batch_gas_limit) = cfg.l1_committer.batch_gas_limit {
        let block_gas_limit = l2_gas_limit;
        if batch_gas_limit < block_gas_limit {
            error!(
                "The block gas limit ({block_gas_limit}) cannot be greater than the batch gas limit ({batch_gas_limit})."
            );
            return Err(errors::SequencerError::GasLimitError);
        }
    }

    info!("Starting Sequencer in {initial_status} mode");

    let shared_state = sequencer_state;

    let Ok(needed_proof_types) = get_needed_proof_types(
        cfg.eth.rpc_url.clone(),
        cfg.l1_committer.on_chain_proposer_address,
    )
    .await
    .inspect_err(|e| error!("Error starting Sequencer: {e}")) else {
        return Ok((
            None,
            None,
            Box::pin(async { Ok::<(), errors::SequencerError>(()) }),
        ));
    };

    if needed_proof_types.contains(&ProverType::TDX)
        && cfg.proof_coordinator.tdx_private_key.is_none()
    {
        error!(
            "A private key for TDX is required. Please set the flag `--proof-coordinator.tdx-private-key <KEY>` or use the `ETHREX_PROOF_COORDINATOR_TDX_PRIVATE_KEY` environment variable to set the private key"
        );
        return Ok((
            None,
            None,
            Box::pin(async { Ok::<(), errors::SequencerError>(()) }),
        ));
    }

    let l1_watcher = L1Watcher::spawn(
        store.clone(),
        blockchain.clone(),
        cfg.clone(),
        shared_state.clone(),
        l2_url.clone(),
    )
    .inspect_err(|err| {
        error!("Error starting Watcher: {err}");
    });
    let l1_committer = L1Committer::spawn(
        store.clone(),
        blockchain.clone(),
        rollup_store.clone(),
        cfg.clone(),
        shared_state.clone(),
        genesis,
        checkpoints_dir.clone(),
    )
    .await
    .inspect_err(|err| {
        error!("Error starting Committer: {err}");
    });
    let _ = ProofCoordinator::spawn(
        rollup_store.clone(),
        cfg.clone(),
        needed_proof_types.clone(),
    )
    .await
    .inspect_err(|err| {
        error!("Error starting Proof Coordinator: {err}");
    });
    let l1_proof_sender = L1ProofSender::spawn(
        cfg.clone(),
        shared_state.clone(),
        rollup_store.clone(),
        needed_proof_types.clone(),
        checkpoints_dir.clone(),
    )
    .await
    .inspect_err(|err| {
        error!("Error starting L1 Proof Sender: {err}");
    });
    let block_producer = BlockProducer::spawn(
        store.clone(),
        rollup_store.clone(),
        blockchain.clone(),
        cfg.clone(),
        shared_state.clone(),
        cfg.l1_watcher.router_address,
        l2_gas_limit,
        subscription_manager,
    )
    .await
    .inspect_err(|err| {
        error!("Error starting Block Producer: {err}");
    });

    #[cfg(feature = "metrics")]
    let metrics_gatherer = MetricsGatherer::spawn(&cfg, rollup_store.clone(), l2_url)
        .await
        .inspect_err(|err| {
            error!("Error starting Block Producer: {err}");
        });
    let mut verifier_handle = None;

    if cfg.aligned.aligned_mode {
        verifier_handle = Some(tokio::spawn(l1_proof_verifier::start_l1_proof_verifier(
            cfg.clone(),
            rollup_store.clone(),
            needed_proof_types.clone(),
            checkpoints_dir.clone(),
        )));
    }
    let state_updater = StateUpdater::spawn(
        cfg.clone(),
        shared_state.clone(),
        trusted_sequencer,
        blockchain.clone(),
        store.clone(),
        rollup_store.clone(),
    )
    .await
    .inspect_err(|err| {
        error!("Error starting State Updater: {err}");
    });
    if cfg.based.enabled {
        let _ = BlockFetcher::spawn(
            &cfg,
            store.clone(),
            rollup_store.clone(),
            blockchain,
            shared_state.clone(),
        )
        .await
        .inspect_err(|err| {
            error!("Error starting Block Fetcher: {err}");
        });
    }

    if cfg.monitor.enabled {
        let monitor_cfg = monitor_config_from(&cfg);
        if let Err(err) = EthrexMonitor::spawn(
            shared_state.clone(),
            store.clone(),
            rollup_store.clone(),
            &monitor_cfg,
            cancellation_token.clone(),
        )
        .await
        {
            if let Ok(committer) = l1_committer.as_ref() {
                let _ = committer.send(l1_committer::l1_committer_protocol::Abort);
            }
            if let Ok(producer) = block_producer.as_ref() {
                let _ = producer.send(block_producer::block_producer_protocol::Abort);
            }
            return Err(err.into());
        }
    }

    let l1_committer_handle = l1_committer.ok();
    let block_producer_handle = block_producer.ok();
    let admin_server = start_api(
        format!(
            "{}:{}",
            cfg.admin_server.listen_ip, cfg.admin_server.listen_port
        ),
        l1_committer_handle.clone(),
        l1_watcher.ok(),
        l1_proof_sender.ok(),
        block_producer_handle.clone(),
        state_updater.ok(),
        #[cfg(feature = "metrics")]
        metrics_gatherer.ok(),
    )
    .await
    .inspect_err(|err| {
        error!("Error starting admin server: {err}");
    })
    .ok();

    let driver = Box::pin(async move {
        match (verifier_handle, admin_server) {
            (Some(handle), Some(admin_server)) => {
                let (server_res, verifier_res) = tokio::join!(admin_server.into_future(), handle);
                if let Err(e) = server_res {
                    error!("Admin server task error: {e}");
                }
                handle_verifier_result(verifier_res);
            }
            (Some(handle), None) => handle_verifier_result(tokio::join!(handle).0),
            (None, Some(admin_server)) => {
                if let Err(e) = admin_server.into_future().await {
                    error!("Admin server task error: {e}");
                }
            }
            (None, None) => {}
        }

        Ok(())
    });
    Ok((l1_committer_handle, block_producer_handle, driver))
}

fn monitor_config_from(cfg: &SequencerConfig) -> ExternalMonitorConfig {
    let sequencer_registry_address =
        if cfg.state_updater.sequencer_registry == ethrex_common::Address::default() {
            None
        } else {
            Some(cfg.state_updater.sequencer_registry)
        };
    ExternalMonitorConfig {
        enabled: cfg.monitor.enabled,
        tick_rate: cfg.monitor.tick_rate,
        batch_widget_height: cfg.monitor.batch_widget_height,
        on_chain_proposer_address: cfg.l1_committer.on_chain_proposer_address,
        bridge_address: cfg.l1_watcher.bridge_address,
        sequencer_registry_address,
        rpc_urls: cfg.eth.rpc_url.clone(),
        is_based: cfg.based.enabled,
        osaka_activation_time: cfg.eth.osaka_activation_time,
    }
}

fn handle_verifier_result(res: Result<Result<(), SequencerError>, tokio::task::JoinError>) {
    match res {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => error!("verifier error: {err}"),
        Err(err) => error!("verifier task join error: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_non_based_sequencer_starting_at_genesis_starts_sequencing() {
        assert_eq!(sequencer_status_at_start(true, 0), SequencerStatus::Syncing);
        assert_eq!(sequencer_status_at_start(true, 5), SequencerStatus::Syncing);
        assert_eq!(
            sequencer_status_at_start(false, 0),
            SequencerStatus::Sequencing
        );
        assert_eq!(
            sequencer_status_at_start(false, 5),
            SequencerStatus::Syncing
        );
    }

    #[test]
    fn only_a_non_based_node_trusts_its_committer_at_start() {
        let committer = Address::repeat_byte(1);
        assert_eq!(
            trusted_sequencer_at_start(false, committer).address(),
            Some(committer)
        );
        assert_eq!(trusted_sequencer_at_start(true, committer).address(), None);
        assert_eq!(
            trusted_sequencer_at_start(false, Address::zero()).address(),
            None
        );
    }
}
