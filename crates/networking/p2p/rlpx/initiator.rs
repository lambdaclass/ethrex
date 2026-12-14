use crate::discovery::{LOOKUP_INTERVAL_MS, lookup_interval_function};
use crate::peer_table::PeerTableServerProtocol as _;
use crate::types::Node;
use crate::{metrics::METRICS, network::P2PContext, rlpx::connection::server::PeerConnection};
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{
        Actor, ActorRef, ActorStart as _, Backend, Context, Handler, send_after, send_message_on,
    },
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
use tracing::{debug, error};

#[derive(Debug, thiserror::Error)]
pub enum RLPxInitiatorError {
    #[error(transparent)]
    ActorError(#[from] ActorError),
}

#[protocol]
pub trait RlpxInitiatorProtocol: Send + Sync {
    fn look_for_peer(&self) -> Result<(), ActorError>;
    fn initiate(&self, node: Node) -> Result<(), ActorError>;
    fn shutdown(&self) -> Result<(), ActorError>;
}

#[derive(Debug, Clone)]
pub struct RLPxInitiator {
    context: P2PContext,
    ramp: Option<DialRamp>,
}

#[derive(Debug, Clone)]
struct DialRamp {
    started: Instant,
    permits: Arc<Semaphore>,
    tried: std::collections::HashSet<ethrex_common::H256>,
}

impl DialRamp {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            permits: Arc::new(Semaphore::new(32)),
            tried: Default::default(),
        }
    }

    // One extra attempt per endpoint during bootstrap. The ordinary dialer
    // handles retries when the initial pool is exhausted.
    fn budget(&self, progress: f64) -> usize {
        if progress < 0.5 && self.tried.len() < 128 {
            3
        } else {
            1
        }
    }
}

#[actor(protocol = RlpxInitiatorProtocol)]
impl RLPxInitiator {
    pub fn new(context: P2PContext) -> Self {
        let ramp = (context.storage.is_inline_merkle_v2()
            && std::env::var("ETHREXDB_SNAP_RAMP").is_ok_and(|v| v == "1"))
        .then(DialRamp::new);
        Self { context, ramp }
    }

    pub fn spawn(context: P2PContext) -> ActorRef<RLPxInitiator> {
        Self::spawn_with_backend(context, None)
    }

    pub fn spawn_on_thread(context: P2PContext) -> ActorRef<RLPxInitiator> {
        Self::spawn_with_backend(context, Some(Backend::Thread))
    }

    fn spawn_with_backend(
        context: P2PContext,
        backend: Option<Backend>,
    ) -> ActorRef<RLPxInitiator> {
        debug!("Starting RLPx initiator");
        let state = RLPxInitiator::new(context);
        let actor_ref = match backend {
            Some(b) => state.start_with_backend(b),
            None => state.start(),
        };
        let _ = actor_ref.send(rlpx_initiator_protocol::LookForPeer);
        actor_ref
    }

    #[started]
    async fn started(&mut self, ctx: &Context<Self>) {
        send_message_on(
            ctx.clone(),
            tokio::signal::ctrl_c(),
            rlpx_initiator_protocol::Shutdown,
        );
    }

    #[send_handler]
    async fn handle_look_for_peer(
        &mut self,
        _msg: rlpx_initiator_protocol::LookForPeer,
        ctx: &Context<Self>,
    ) {
        let _ = self
            .do_look_for_peer()
            .await
            .inspect_err(|e| error!(err=?e, "Error looking for peers"));

        send_after(
            self.get_lookup_interval().await,
            ctx.clone(),
            rlpx_initiator_protocol::LookForPeer,
        );
    }

    #[send_handler]
    async fn handle_initiate(
        &mut self,
        msg: rlpx_initiator_protocol::Initiate,
        _ctx: &Context<Self>,
    ) {
        PeerConnection::spawn_as_initiator(self.context.clone(), &msg.node);
        METRICS.record_new_rlpx_conn_attempt().await;
    }

    #[send_handler]
    async fn handle_shutdown(
        &mut self,
        _msg: rlpx_initiator_protocol::Shutdown,
        ctx: &Context<Self>,
    ) {
        ctx.stop();
    }

    async fn do_look_for_peer(&mut self) -> Result<(), RLPxInitiatorError> {
        if self.context.table.target_peers_reached().await? {
            debug!("Target peer connections reached, no need to initiate new connections.");
            return Ok(());
        }
        if self.ramp.as_ref().is_some_and(|r| {
            r.started.elapsed() >= Duration::from_secs(60) || self.context.blockchain.is_synced()
        }) {
            self.ramp = None;
        }
        let budget = if let Some(ramp) = &self.ramp {
            ramp.budget(self.context.table.target_peers_completion().await?)
        } else {
            1
        };
        for i in 0..budget {
            let permit = if let Some(ramp) = &self.ramp {
                let Ok(permit) = ramp.permits.clone().try_acquire_owned() else {
                    break;
                };
                Some(permit)
            } else {
                None
            };
            let Some(contact) = self.context.table.get_contact_to_initiate().await? else {
                break;
            };
            if let Some(ramp) = &mut self.ramp
                && budget > 1
                && !ramp.tried.insert(contact.node.node_id())
                && i > 0
            {
                break;
            }
            PeerConnection::spawn_outbound(self.context.clone(), &contact.node, permit);
            METRICS.record_new_rlpx_conn_attempt().await;
        }
        Ok(())
    }

    // We use the same lookup intervals as Discovery to try to get both process to check at the same rate
    async fn get_lookup_interval(&mut self) -> Duration {
        let peer_completion = self
            .context
            .table
            .target_peers_completion()
            .await
            .unwrap_or_default();
        lookup_interval_function(
            peer_completion,
            self.context.initial_lookup_interval,
            LOOKUP_INTERVAL_MS,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dial_ramp_caps_concurrency_and_reverts_to_normal_cadence() {
        let mut ramp = DialRamp::new();
        assert_eq!(ramp.budget(0.1), 3);
        assert_eq!(ramp.budget(0.5), 1);
        let busy = ramp.permits.clone().try_acquire_many_owned(32).unwrap();
        assert!(ramp.permits.clone().try_acquire_owned().is_err());
        drop(busy);
        assert_eq!(ramp.permits.available_permits(), 32);
        ramp.tried
            .extend((0..128).map(ethrex_common::H256::from_low_u64_be));
        assert_eq!(ramp.budget(0.1), 1);
    }
}
