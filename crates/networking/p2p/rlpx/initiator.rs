use crate::discovery::{LOOKUP_INTERVAL_MS, lookup_interval_function};
use crate::metrics::{CurrentStepValue, METRICS};
use crate::network::P2PContext;
use crate::peer_table::PeerTableServerProtocol as _;
use crate::rlpx::connection::server::PeerConnection;
use crate::types::Node;
use ethrex_common::H256;
use rustc_hash::FxHashMap;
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

/// Maximum concurrent outbound RLPx handshakes allowed during active snap sync ramp.
/// Bounded to avoid CPU or file-descriptor starvation while rapidly reaching 50–100 healthy
/// snap peers under Mainnet dial failure / timeout rates.
const MAX_CONCURRENT_RAMP_DIALS: usize = 96;
/// Cooldown before re-dialing the same endpoint during ramp (matches handshake timeout window),
/// preventing duplicate concurrent dials when a small candidate pool resets.
const ENDPOINT_DIAL_DEDUP_WINDOW: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
struct DialRamp {
    permits: Arc<Semaphore>,
    recent_dials: FxHashMap<H256, Instant>,
}

impl DialRamp {
    fn new() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_RAMP_DIALS)),
            recent_dials: FxHashMap::default(),
        }
    }

    /// Outbound dial batch size per initiator tick during active snap sync, bounded by
    /// remaining peer capacity so small configured targets are not overshot.
    fn budget(&self, progress: f64, remaining_slots: usize) -> usize {
        if remaining_slots == 0 {
            return 0;
        }
        let raw = if progress < 0.65 {
            12
        } else if progress < 0.85 {
            4
        } else {
            1
        };
        raw.min(remaining_slots.max(1))
    }

    /// Caps tick delay during active snap sync so peer discovery converges to 60–100+ snap peers
    /// quickly instead of plateauing under Mainnet dial failure rates.
    fn lookup_interval(&self, progress: f64, normal: Duration) -> Duration {
        if progress < 0.65 {
            normal.min(Duration::from_millis(100))
        } else if progress < 0.85 {
            normal.min(Duration::from_millis(200))
        } else {
            normal
        }
    }

    /// Returns false if `node_id` was dialed within [`ENDPOINT_DIAL_DEDUP_WINDOW`].
    fn mark_dial_attempt(&mut self, node_id: H256, now: Instant) -> bool {
        if self.recent_dials.len() >= 1_024 {
            self.recent_dials
                .retain(|_, ts| now.saturating_duration_since(*ts) < ENDPOINT_DIAL_DEDUP_WINDOW);
        }
        if let Some(&last) = self.recent_dials.get(&node_id)
            && now.saturating_duration_since(last) < ENDPOINT_DIAL_DEDUP_WINDOW
        {
            return false;
        }
        self.recent_dials.insert(node_id, now);
        true
    }
}

fn is_snap_sync_ramp_active(context: &P2PContext) -> bool {
    if context.blockchain.is_synced() {
        return false;
    }
    if context.blockchain.state_sync_needs_trie_nodes() {
        return true;
    }
    if matches!(
        METRICS.current_step.get(),
        CurrentStepValue::RequestingAccountRanges
            | CurrentStepValue::RequestingStorageRanges
            | CurrentStepValue::RequestingBytecodes
            | CurrentStepValue::HealingState
            | CurrentStepValue::HealingStorage
    ) {
        return true;
    }
    // Fresh genesis-only node starting initial snap sync before the first FCU arrives.
    context.storage.get_latest_block_number().unwrap_or(1) == 0
}

#[actor(protocol = RlpxInitiatorProtocol)]
impl RLPxInitiator {
    pub fn new(context: P2PContext) -> Self {
        let ramp_disabled = std::env::var("ETHREXDB_SNAP_RAMP").is_ok_and(|v| v == "0");
        let ramp = (!ramp_disabled && is_snap_sync_ramp_active(&context)).then(DialRamp::new);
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
        if !has_tcp_listener(&msg.node) {
            debug!(node = %msg.node, "Not dialing a node that advertises no TCP port");
            return;
        }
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
        let remaining_slots = self.context.table.remaining_peer_slots().await?;
        if remaining_slots == 0 {
            debug!("Target peer connections reached, no need to initiate new connections.");
            return Ok(());
        }
        if self.ramp.is_some() && !is_snap_sync_ramp_active(&self.context) {
            self.ramp = None;
        }
        let budget = if let Some(ramp) = &self.ramp {
            ramp.budget(
                self.context.table.target_peers_completion().await?,
                remaining_slots,
            )
        } else {
            1
        };
        let now = Instant::now();
        let max_probes = budget.saturating_mul(2);
        let mut initiated = 0usize;
        for _ in 0..max_probes {
            if initiated >= budget {
                break;
            }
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
            // The table does not offer such nodes; dialing port 0 could only fail.
            if !has_tcp_listener(&contact.node) {
                continue;
            }
            if let Some(ramp) = &mut self.ramp
                && !ramp.mark_dial_attempt(contact.node.node_id(), now)
            {
                continue;
            }
            PeerConnection::spawn_outbound(self.context.clone(), &contact.node, permit);
            METRICS.record_new_rlpx_conn_attempt().await;
            initiated = initiated.saturating_add(1);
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
        let normal = lookup_interval_function(
            peer_completion,
            self.context.initial_lookup_interval,
            LOOKUP_INTERVAL_MS,
        );
        if let Some(ramp) = &self.ramp {
            ramp.lookup_interval(peer_completion, normal)
        } else {
            normal
        }
    }
}

/// Whether `node` advertises a TCP port to connect to. A record or enode of a
/// discovery-only node leaves it at 0.
fn has_tcp_listener(node: &Node) -> bool {
    node.tcp_port != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_only_nodes_are_not_dialed() {
        let signer = secp256k1::SecretKey::from_slice(&[9; 32]).unwrap();
        let with_ports = |udp_port, tcp_port| {
            let pairs = crate::types::NodeRecordPairs {
                ip: Some([1, 2, 3, 4].into()),
                udp_port,
                tcp_port,
                ..Default::default()
            };
            let record = crate::types::NodeRecord::from_pairs(1, &signer, pairs).unwrap();
            Node::from_enr(&record).unwrap()
        };
        assert!(!has_tcp_listener(&with_ports(Some(30303), None)));
        assert!(has_tcp_listener(&with_ports(Some(30303), Some(30303))));
        assert!(has_tcp_listener(&with_ports(None, Some(30303))));
    }

    #[test]
    fn dial_ramp_caps_concurrency_and_reverts_to_normal_cadence() {
        let mut ramp = DialRamp::new();
        assert_eq!(ramp.budget(0.1, 80), 12);
        assert_eq!(ramp.budget(0.1, 2), 2);
        assert_eq!(ramp.budget(0.1, 0), 0);
        assert_eq!(ramp.budget(0.64, 50), 12);
        assert_eq!(ramp.budget(0.70, 30), 4);
        assert_eq!(ramp.budget(0.85, 15), 1);
        assert_eq!(
            ramp.lookup_interval(0.2, Duration::from_millis(500)),
            Duration::from_millis(100)
        );
        assert_eq!(
            ramp.lookup_interval(0.75, Duration::from_millis(500)),
            Duration::from_millis(200)
        );
        assert_eq!(
            ramp.lookup_interval(0.90, Duration::from_millis(500)),
            Duration::from_millis(500)
        );
        let now = Instant::now();
        let node_id = H256::from_low_u64_be(9);
        assert!(ramp.mark_dial_attempt(node_id, now));
        assert!(!ramp.mark_dial_attempt(node_id, now + Duration::from_secs(5)));
        assert!(ramp.mark_dial_attempt(node_id, now + ENDPOINT_DIAL_DEDUP_WINDOW));
        let busy = ramp
            .permits
            .clone()
            .try_acquire_many_owned(MAX_CONCURRENT_RAMP_DIALS as u32)
            .unwrap();
        assert!(ramp.permits.clone().try_acquire_owned().is_err());
        drop(busy);
        assert_eq!(ramp.permits.available_permits(), MAX_CONCURRENT_RAMP_DIALS);
    }
}
