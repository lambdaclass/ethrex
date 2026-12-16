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

/// Maximum concurrent outbound RLPx handshakes allowed during active snap sync ramp on hosts
/// with ample file-descriptor headroom (`RLIMIT_NOFILE >= 4,096`). Dynamically scaled down to
/// `<= 64` under tight FD limits (e.g. `ulimit -n 1024`) so concurrent staging scans + dials
/// never hit `EMFILE`.
const MAX_CONCURRENT_RAMP_DIALS: usize = 192;
const LOW_NOFILE_MAX_CONCURRENT_RAMP_DIALS: usize = 64;
const FALLBACK_CONCURRENT_RAMP_DIALS: usize = 96;
/// Cooldown before re-dialing the same endpoint during ramp. Strictly exceeds the full
/// `2 * HANDSHAKE_TIMEOUT` (`20s`: cryptographic handshake + Hello/Status init) lifetime so a
/// previous outbound attempt has always exited before the same identity can be dialed again.
const ENDPOINT_DIAL_DEDUP_WINDOW: Duration = Duration::from_secs(25);

/// Minimum free process file descriptors kept reserved before opening additional outbound ramp
/// dial sockets so concurrent flat-staging scans + RocksDB never hit `EMFILE` under tight limits
/// (e.g. `ulimit -n 1024`).
const RAMP_DIAL_FD_HEADROOM_FLOOR: usize = 64;

fn read_soft_nofile_limit() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/self/limits").ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Max open files") {
                let first = rest.split_whitespace().next()?;
                if first == "unlimited" {
                    return Some(u64::MAX);
                }
                return first.parse::<u64>().ok();
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[inline]
fn ramp_dial_limit_for_nofile(soft_nofile: Option<u64>) -> usize {
    match soft_nofile {
        Some(soft) if soft >= 4_096 => MAX_CONCURRENT_RAMP_DIALS,
        Some(soft) => usize::try_from(soft / 16)
            .unwrap_or(LOW_NOFILE_MAX_CONCURRENT_RAMP_DIALS)
            .clamp(16, LOW_NOFILE_MAX_CONCURRENT_RAMP_DIALS),
        None => FALLBACK_CONCURRENT_RAMP_DIALS,
    }
}

#[derive(Debug, Clone)]
struct DialRamp {
    permits: Arc<Semaphore>,
    recent_dials: FxHashMap<H256, Instant>,
}

impl DialRamp {
    fn new() -> Self {
        Self::with_permit_limit(ramp_dial_limit_for_nofile(read_soft_nofile_limit()))
    }

    fn with_permit_limit(limit: usize) -> Self {
        let cap = limit.max(1);
        let permits = Arc::new(Semaphore::new(cap));
        crate::sync::flat_staging::register_dial_ramp_semaphore(&permits, cap);
        Self {
            permits,
            recent_dials: FxHashMap::default(),
        }
    }

    /// Outbound dial batch size per initiator tick during active snap sync, bounded by
    /// remaining peer capacity so small configured targets are not overshot.
    fn budget(&self, progress: f64, remaining_slots: usize) -> usize {
        if remaining_slots == 0 {
            return 0;
        }
        let raw = if progress < 0.75 {
            24
        } else if progress < 0.90 {
            8
        } else {
            2
        };
        raw.min(remaining_slots.max(1))
    }

    /// Caps tick delay during active snap sync so peer discovery converges to 100–140+ snap peers
    /// within 2–3 minutes instead of plateauing under Mainnet dial failure rates.
    fn lookup_interval(&self, progress: f64, normal: Duration) -> Duration {
        if progress < 0.75 {
            normal.min(Duration::from_millis(100))
        } else if progress < 0.90 {
            normal.min(Duration::from_millis(200))
        } else {
            normal
        }
    }

    /// Returns true if `node_id` was dialed within [`ENDPOINT_DIAL_DEDUP_WINDOW`].
    fn is_recently_dialed(&mut self, node_id: H256, now: Instant) -> bool {
        if self.recent_dials.len() >= 1_024 {
            self.recent_dials
                .retain(|_, ts| now.saturating_duration_since(*ts) < ENDPOINT_DIAL_DEDUP_WINDOW);
        }
        self.recent_dials
            .get(&node_id)
            .is_some_and(|&last| now.saturating_duration_since(last) < ENDPOINT_DIAL_DEDUP_WINDOW)
    }

    /// Record a dial attempt (returning false if already dialed within [`ENDPOINT_DIAL_DEDUP_WINDOW`]).
    fn mark_dial_attempt(&mut self, node_id: H256, now: Instant) -> bool {
        if self.is_recently_dialed(node_id, now) {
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
            | CurrentStepValue::Snap2DownloadingState
            | CurrentStepValue::Snap2CatchUp
    ) {
        return true;
    }
    // Fresh genesis-only node starting initial snap sync before the first FCU arrives.
    context.storage.get_latest_block_number().unwrap_or(1) == 0
}

#[actor(protocol = RlpxInitiatorProtocol)]
impl RLPxInitiator {
    pub fn new(context: P2PContext) -> Self {
        let ramp = is_snap_sync_ramp_active(&context).then(DialRamp::new);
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
        let mut permits = if let Some(ramp) = &self.ramp {
            let mut acquired = Vec::with_capacity(budget);
            for _ in 0..budget {
                let Some(permit) =
                    crate::sync::flat_staging::try_acquire_fd_guarded_ramp_dial_permit(
                        &ramp.permits,
                        RAMP_DIAL_FD_HEADROOM_FLOOR,
                    )
                else {
                    break;
                };
                acquired.push(permit);
            }
            if acquired.is_empty() {
                return Ok(());
            }
            Some(acquired)
        } else {
            None
        };

        let target_dials = permits.as_ref().map_or(budget, Vec::len);
        if target_dials == 0 {
            return Ok(());
        }
        let max_probes = target_dials.saturating_mul(2);
        let mut remaining_dials = target_dials;
        let mut total_probed = 0usize;

        // Fetch contacts in a batched PeerTable actor RPC (at most 2 batches per tick if cooldown
        // skips leave unused permits, preserving the 2x replacement probe cap) while holding
        // pre-acquired FD-guarded permits so FD denial NEVER consumes undialed candidates.
        for _ in 0..2 {
            let batch_req = remaining_dials.min(max_probes.saturating_sub(total_probed));
            if batch_req == 0 {
                break;
            }
            let contacts = self
                .context
                .table
                .get_contacts_to_initiate_batch(batch_req)
                .await?;
            if contacts.is_empty() {
                break;
            }
            let fetched = contacts.len();
            total_probed = total_probed.saturating_add(fetched);
            let mut skipped_cooldown = 0usize;
            for contact in contacts {
                if let Some(ramp) = &mut self.ramp
                    && ramp.is_recently_dialed(contact.node.node_id(), now)
                {
                    skipped_cooldown = skipped_cooldown.saturating_add(1);
                    continue;
                }
                let permit = permits.as_mut().and_then(Vec::pop);
                if self.ramp.is_some() && permit.is_none() {
                    break;
                }
                if let Some(ramp) = &mut self.ramp {
                    let _ = ramp.mark_dial_attempt(contact.node.node_id(), now);
                }
                PeerConnection::spawn_outbound(self.context.clone(), &contact.node, permit);
                METRICS.record_new_rlpx_conn_attempt().await;
                remaining_dials = remaining_dials.saturating_sub(1);
            }
            if remaining_dials == 0 || skipped_cooldown == 0 || fetched < batch_req {
                break;
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dial_ramp_caps_concurrency_and_reverts_to_normal_cadence() {
        assert_eq!(ramp_dial_limit_for_nofile(Some(65_536)), 192);
        assert_eq!(ramp_dial_limit_for_nofile(Some(4_096)), 192);
        assert_eq!(ramp_dial_limit_for_nofile(Some(1_024)), 64);
        assert_eq!(ramp_dial_limit_for_nofile(Some(256)), 16);
        assert_eq!(
            ramp_dial_limit_for_nofile(None),
            FALLBACK_CONCURRENT_RAMP_DIALS
        );

        let mut ramp = DialRamp::with_permit_limit(MAX_CONCURRENT_RAMP_DIALS);
        assert_eq!(ramp.budget(0.1, 80), 24);
        assert_eq!(ramp.budget(0.1, 2), 2);
        assert_eq!(ramp.budget(0.1, 0), 0);
        assert_eq!(ramp.budget(0.74, 50), 24);
        assert_eq!(ramp.budget(0.80, 30), 8);
        assert_eq!(ramp.budget(0.90, 15), 2);
        assert_eq!(
            ramp.lookup_interval(0.2, Duration::from_millis(500)),
            Duration::from_millis(100)
        );
        assert_eq!(
            ramp.lookup_interval(0.80, Duration::from_millis(500)),
            Duration::from_millis(200)
        );
        assert_eq!(
            ramp.lookup_interval(0.92, Duration::from_millis(500)),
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
