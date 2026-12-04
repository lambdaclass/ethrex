use crate::discovery::{LOOKUP_INTERVAL_MS, lookup_interval_function};
use crate::peer_table::PeerTableServerProtocol as _;
use crate::types::Node;
use crate::{metrics::METRICS, network::P2PContext, rlpx::connection::server::PeerConnection};
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    system::ExecutionGroup,
    tasks::{ActorRef, ActorStart as _, Backend, Context, Init, StartError, send_after},
};
use std::time::Duration;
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
}

#[actor(protocol = RlpxInitiatorProtocol)]
impl RLPxInitiator {
    pub fn new(context: P2PContext) -> Self {
        Self { context }
    }

    pub fn spawn(context: P2PContext) -> ActorRef<RLPxInitiator> {
        debug!("Starting RLPx initiator");
        RLPxInitiator::new(context).spawn()
    }

    /// [`Self::spawn`], admitted to `group`, whose actor system stops it on
    /// shutdown. The initiator does not stop itself on ctrl-c.
    pub fn spawn_on(
        context: P2PContext,
        group: &ExecutionGroup,
    ) -> Result<ActorRef<RLPxInitiator>, StartError> {
        debug!("Starting RLPx initiator");
        RLPxInitiator::new(context).with_options(group).spawn()
    }

    /// Like [`Self::spawn`], on a dedicated OS thread. Fails if the thread
    /// cannot be created.
    pub fn spawn_on_thread(context: P2PContext) -> Result<ActorRef<RLPxInitiator>, StartError> {
        debug!("Starting RLPx initiator on a dedicated thread");
        RLPxInitiator::new(context)
            .with_options(Backend::Thread)
            .spawn()
    }

    #[started]
    async fn started(&mut self, _ctx: &Context<Self>) -> Init<Self> {
        // The first lookup runs before any other message.
        Init::continue_with(rlpx_initiator_protocol::LookForPeer)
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
        if !self.context.table.target_peers_reached().await? {
            if let Some(contact) = self.context.table.get_contact_to_initiate().await? {
                PeerConnection::spawn_as_initiator(self.context.clone(), &contact.node);
                METRICS.record_new_rlpx_conn_attempt().await;
            };
        } else {
            debug!("Target peer connections reached, no need to initiate new connections.");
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
