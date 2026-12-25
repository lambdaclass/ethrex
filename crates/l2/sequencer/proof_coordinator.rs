use crate::SequencerConfig;
use crate::sequencer::errors::{ConnectionHandlerError, ProofCoordinatorError};
use crate::sequencer::setup::{prepare_quote_prerequisites, register_tdx_key};
use crate::sequencer::utils::get_git_commit_hash;
use bytes::Bytes;
use ethrex_common::Address;
use ethrex_l2_common::prover::{ProofData, ProofFormat, ProverInputData, ProverOutput, ProverType};
use ethrex_metrics::metrics;
use ethrex_rpc::clients::eth::EthClient;
use ethrex_storage_rollup::StoreRollup;
use futures::stream;
use secp256k1::SecretKey;
use spawned_concurrency::{
    actor,
    error::ActorError,
    protocol,
    tasks::{Actor, ActorStart as _, Context, Handler, spawn_listener},
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{
    Arc, MutexGuard,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::timeout,
};
use tracing::{debug, error, info, warn};

#[cfg(feature = "metrics")]
use ethrex_metrics::l2::metrics::METRICS;

#[protocol]
pub trait ProofCoordinatorProtocol: Send + Sync {
    fn incoming_connection(
        &self,
        stream: Arc<TcpStream>,
        addr: SocketAddr,
    ) -> Result<(), ActorError>;
}

/// Tracks batch assignments to provers: (batch_number, prover_type) -> latest claim.
/// In-memory only; lost on restart. Keyed per proof type so that e.g. a RISC0
/// assignment doesn't block an SP1 prover from working on the same batch.
type Assignments = HashMap<(u64, ProverType), Claim>;

/// A prover's claim on a batch. Another prover can claim the batch once this one times out,
/// and `id` is what tells the two claims apart.
#[derive(Clone, Copy)]
struct Claim {
    id: u64,
    claimed_at: Instant,
    /// Which one it is of the batches sealed with its number. The ones sealed in place of it later
    /// aren't claimed.
    seal_generation: u64,
}

/// Added to the number of a batch without a generation in the id that a prover gets for it. No batch
/// that has one is stored with a number this large.
///
/// Such a batch was sealed by an older version, and is proven by a prover of that version, which
/// sends back the id but no generation. Without the mark, the proof is of a batch that was assigned
/// before the upgrade, and that version could have sealed another one in place of it since.
const NO_GENERATION: u64 = 1 << 63;

/// The id that a prover gets for a batch, and sends back along with the proof.
fn assignment_id(batch_number: u64, seal_generation: u64) -> u64 {
    match seal_generation {
        0 => batch_number | NO_GENERATION,
        _ => batch_number,
    }
}

/// The number of the batch that a proof is of, or `None` if there is no telling which one it was of
/// the batches sealed with that number.
fn assigned_batch(id: u64, seal_generation: u64) -> Option<u64> {
    match seal_generation {
        0 => id.checked_sub(NO_GENERATION),
        _ => Some(id),
    }
}

struct BatchToProve {
    number: u64,
    seal_generation: u64,
    input: ProverInputData,
}

/// Bounds what a client can make the coordinator hold, because anybody who reaches its port can be
/// one: up to `max_bytes` for each of the `slots`, for as long as `timeout`.
#[derive(Clone)]
struct RequestLimits {
    /// The largest message there can be. The largest valid ones are proofs of a few MiB, which take
    /// up to four times as much in JSON.
    max_bytes: u64,
    /// How long a client has to begin its message. It doesn't take a slot until then.
    idle_timeout: Duration,
    /// How long a message waits for a slot. The ones that came first get it first.
    slot_timeout: Duration,
    /// How long a client has to send all of its message once it has a slot.
    timeout: Duration,
    /// How many messages can be read at the same time. A slot is taken until the message is parsed.
    slots: Arc<Semaphore>,
}

impl Default for RequestLimits {
    fn default() -> Self {
        Self {
            max_bytes: 64 * 1024 * 1024,
            idle_timeout: Duration::from_secs(10),
            slot_timeout: Duration::from_secs(120),
            timeout: Duration::from_secs(60),
            slots: Arc::new(Semaphore::new(16)),
        }
    }
}

#[derive(Clone)]
pub struct ProofCoordinator {
    eth_client: EthClient,
    on_chain_proposer_address: Address,
    rollup_store: StoreRollup,
    rpc_url: String,
    tdx_private_key: Option<SecretKey>,
    needed_proof_types: Vec<ProverType>,
    aligned: bool,
    git_commit_hash: String,
    qpl_tool_path: Option<String>,
    assignments: Arc<std::sync::Mutex<Assignments>>,
    next_claim_id: Arc<AtomicU64>,
    prover_timeout: Duration,
    request_limits: RequestLimits,
}

#[actor(protocol = ProofCoordinatorProtocol, allow_shared_state)]
impl ProofCoordinator {
    pub fn new(
        config: &SequencerConfig,
        rollup_store: StoreRollup,
        needed_proof_types: Vec<ProverType>,
    ) -> Result<Self, ProofCoordinatorError> {
        let eth_client = EthClient::new_with_config(
            config.eth.rpc_url.clone(),
            config.eth.max_number_of_retries,
            config.eth.backoff_factor,
            config.eth.min_retry_delay,
            config.eth.max_retry_delay,
            Some(config.eth.maximum_allowed_max_fee_per_gas),
            Some(config.eth.maximum_allowed_max_fee_per_blob_gas),
        )?;
        let on_chain_proposer_address = config.l1_committer.on_chain_proposer_address;

        let rpc_url = config
            .eth
            .rpc_url
            .first()
            .ok_or(ProofCoordinatorError::Custom(
                "no rpc urls present!".to_string(),
            ))?
            .to_string();

        Ok(Self {
            eth_client,
            on_chain_proposer_address,
            rollup_store,
            rpc_url,
            tdx_private_key: config.proof_coordinator.tdx_private_key,
            needed_proof_types,
            git_commit_hash: get_git_commit_hash(),
            aligned: config.aligned.aligned_mode,
            qpl_tool_path: config.proof_coordinator.qpl_tool_path.clone(),
            assignments: Arc::new(std::sync::Mutex::new(HashMap::new())),
            next_claim_id: Arc::default(),
            prover_timeout: Duration::from_millis(config.proof_coordinator.prover_timeout_ms),
            request_limits: RequestLimits::default(),
        })
    }

    pub async fn spawn(
        rollup_store: StoreRollup,
        cfg: SequencerConfig,
        needed_proof_types: Vec<ProverType>,
    ) -> Result<(), ProofCoordinatorError> {
        let listen_ip = cfg.proof_coordinator.listen_ip;
        let port = cfg.proof_coordinator.listen_port;
        let state = Self::new(&cfg, rollup_store, needed_proof_types)?;
        let listener = TcpListener::bind(format!("{listen_ip}:{port}")).await?;
        let actor_ref = state.start();

        info!("Starting TCP server at {listen_ip}:{port}.");
        let accept_stream = stream::unfold(listener, |listener| async move {
            loop {
                match listener.accept().await {
                    Ok((stream, addr)) => {
                        return Some((
                            proof_coordinator_protocol::IncomingConnection {
                                stream: Arc::new(stream),
                                addr,
                            },
                            listener,
                        ));
                    }
                    Err(e) => {
                        error!("Failed to accept connection: {e}");
                    }
                }
            }
        });
        spawn_listener(actor_ref.context(), accept_stream);

        Ok(())
    }

    #[send_handler]
    async fn handle_incoming_connection(
        &mut self,
        msg: proof_coordinator_protocol::IncomingConnection,
        _ctx: &Context<Self>,
    ) {
        let _ = ConnectionHandler::spawn(self.clone(), msg.stream, msg.addr)
            .await
            .inspect_err(|err| {
                error!("Error starting ConnectionHandler: {err}");
            });
    }

    async fn next_batch_to_assign(
        &self,
        commit_hash: &str,
        prover_type: ProverType,
    ) -> Result<Option<BatchToProve>, ProofCoordinatorError> {
        let (last_verified, _) = self.rollup_store.get_latest_verified_batch_proof().await?;
        self.lock_assignments()?
            .retain(|&(batch, _), _| batch > last_verified);

        // There is none after the last possible number.
        let mut next = last_verified.checked_add(1);
        while let Some(number) = next
            && let Some(seal_generation) = self.rollup_store.get_seal_generation(number).await?
        {
            let is_assigned = {
                let assignments = self.lock_assignments()?;
                self.is_assigned(&assignments, number, prover_type, seal_generation)
            };
            if is_assigned {
                next = number.checked_add(1);
                continue;
            }

            // No prover input for this version — nothing left to assign. Checked before
            // claiming the batch, so that a prover of a version that did not commit it
            // never holds it back from the ones that can prove it.
            if !self
                .rollup_store
                .contains_prover_input_by_batch_and_version(number, commit_hash)
                .await?
            {
                return Ok(None);
            }

            // Another prover may have claimed it since it was found unassigned.
            let Some(claim_id) = self.claim_batch(number, prover_type, seal_generation)? else {
                continue;
            };

            let input = self.unproved_input(number, commit_hash, prover_type).await;
            let current = self.rollup_store.get_seal_generation(number).await;
            match (input, current) {
                // What was read can be of the batch that was sealed in place of the claimed one.
                (_, Ok(current)) if current != Some(seal_generation) => {}
                (Ok(Some(input)), Ok(_)) => {
                    return Ok(Some(BatchToProve {
                        number,
                        seal_generation,
                        input,
                    }));
                }
                // Skip batches where this proof type already exists (keep assignment
                // so the next requests advance past it)
                (Ok(None), Ok(_)) => {
                    debug!("Proof for {prover_type} already exists for batch {number}, skipping");
                    next = number.checked_add(1);
                }
                // Release it, or no prover would get the batch until the assignment expires.
                (Err(e), _) => {
                    self.release_claim(number, prover_type, claim_id)?;
                    return Err(e);
                }
                (_, Err(e)) => {
                    self.release_claim(number, prover_type, claim_id)?;
                    return Err(e.into());
                }
            }
        }
        Ok(None)
    }

    /// The input of `batch` for the provers of `commit_hash`, or `None` if the batch
    /// already has a proof of this type.
    async fn unproved_input(
        &self,
        batch: u64,
        commit_hash: &str,
        prover_type: ProverType,
    ) -> Result<Option<ProverInputData>, ProofCoordinatorError> {
        if self
            .rollup_store
            .get_proof_by_batch_and_type(batch, prover_type)
            .await?
            .is_some()
        {
            return Ok(None);
        }
        self.rollup_store
            .get_prover_input_by_batch_and_version(batch, commit_hash)
            .await?
            .map(Some)
            .ok_or_else(|| {
                ProofCoordinatorError::Custom(format!(
                    "the prover input of batch {batch} was removed while it was being assigned"
                ))
            })
    }

    /// Assigns `batch` to a prover of this type and returns the id of its claim, or `None` if
    /// one is already on it.
    fn claim_batch(
        &self,
        batch: u64,
        prover_type: ProverType,
        seal_generation: u64,
    ) -> Result<Option<u64>, ProofCoordinatorError> {
        let mut assignments = self.lock_assignments()?;
        if self.is_assigned(&assignments, batch, prover_type, seal_generation) {
            return Ok(None);
        }
        let id = self.next_claim_id.fetch_add(1, Ordering::Relaxed);
        let claim = Claim {
            id,
            claimed_at: Instant::now(),
            seal_generation,
        };
        assignments.insert((batch, prover_type), claim);
        Ok(Some(id))
    }

    /// Unassigns `batch` if `claim_id` is still the claim on it. If that claim timed out and
    /// another prover took the batch since, the batch stays assigned to that prover.
    fn release_claim(
        &self,
        batch: u64,
        prover_type: ProverType,
        claim_id: u64,
    ) -> Result<(), ProofCoordinatorError> {
        self.lock_assignments()?
            .retain(|key, claim| *key != (batch, prover_type) || claim.id != claim_id);
        Ok(())
    }

    /// Removes the assignment of a batch. The one of a batch sealed in place of it stays: another
    /// prover is working on that one.
    fn unassign(
        &self,
        batch: u64,
        prover_type: ProverType,
        seal_generation: u64,
    ) -> Result<(), ProofCoordinatorError> {
        self.lock_assignments()?.retain(|key, claim| {
            *key != (batch, prover_type) || claim.seal_generation != seal_generation
        });
        Ok(())
    }

    /// Whether a prover of this type took the batch sealed with this generation, or one sealed in
    /// place of it since, and has not timed out.
    fn is_assigned(
        &self,
        assignments: &Assignments,
        batch: u64,
        prover_type: ProverType,
        seal_generation: u64,
    ) -> bool {
        assignments.get(&(batch, prover_type)).is_some_and(|claim| {
            claim.seal_generation >= seal_generation
                && claim.claimed_at.elapsed() <= self.prover_timeout
        })
    }

    fn lock_assignments(&self) -> Result<MutexGuard<'_, Assignments>, ProofCoordinatorError> {
        self.assignments
            .lock()
            .map_err(|_| ProofCoordinatorError::Custom("Assignment lock poisoned".to_string()))
    }

    async fn handle_request(
        &self,
        stream: &mut TcpStream,
        commit_hash: String,
        prover_type: ProverType,
    ) -> Result<(), ProofCoordinatorError> {
        info!("InputRequest received from {prover_type} prover");

        // Step 1: Check if this prover's type is one of the needed proof types.
        // If not, tell the prover immediately — there's no point assigning
        // any batch to it (e.g. an SP1 prover connecting when only exec
        // proofs are needed). This is a permanent rejection.
        if !self.needed_proof_types.contains(&prover_type) {
            info!("{prover_type} proof is not needed, rejecting prover");
            let response = ProofData::ProverTypeNotNeeded { prover_type };
            self.send_response(stream, &response).await?;
            return Ok(());
        }

        // Step 2: Find the next unassigned batch for this prover.
        let Some(batch_to_prove) = self.next_batch_to_assign(&commit_hash, prover_type).await?
        else {
            // Distinguish "wrong version" from "no work available" so the
            // prover client knows whether its binary is outdated.
            if commit_hash != self.git_commit_hash {
                self.send_response(stream, &ProofData::version_mismatch())
                    .await?;
                info!("VersionMismatch sent");
            } else {
                self.send_response(stream, &ProofData::empty_input_response())
                    .await?;
                info!("Empty InputResponse sent (no work available)");
            }
            return Ok(());
        };

        let format = if self.aligned {
            ProofFormat::Compressed
        } else {
            ProofFormat::Groth16
        };
        let batch_number = batch_to_prove.number;
        let response = ProofData::input_response(
            assignment_id(batch_number, batch_to_prove.seal_generation),
            batch_to_prove.input,
            format,
            batch_to_prove.seal_generation,
        );
        self.send_response(stream, &response).await?;
        info!("InputResponse sent for batch number: {batch_number}");

        Ok(())
    }

    async fn handle_submit(
        &self,
        stream: &mut TcpStream,
        id: u64,
        proof_bytes: ProverOutput,
        seal_generation: u64,
    ) -> Result<(), ProofCoordinatorError> {
        let prover_type = proof_bytes.prover_type();
        if let Some(batch_number) = assigned_batch(id, seal_generation) {
            info!("ProofSubmit received for batch number: {batch_number}");
            self.store_proof(batch_number, prover_type, proof_bytes, seal_generation)
                .await?;
        } else {
            warn!(
                batch_number = id,
                ?prover_type,
                "Dropping a proof that was assigned by an older version: its batch may have been replaced since"
            );
        }

        self.send_response(stream, &ProofData::proof_submit_ack(id))
            .await?;
        info!("ProofSubmit ACK sent");
        Ok(())
    }

    async fn store_proof(
        &self,
        batch_number: u64,
        prover_type: ProverType,
        proof_bytes: ProverOutput,
        seal_generation: u64,
    ) -> Result<(), ProofCoordinatorError> {
        // Check if we have a proof for this batch and prover type
        if self
            .rollup_store
            .get_proof_by_batch_and_type(batch_number, prover_type)
            .await?
            .is_some()
        {
            info!(
                ?batch_number,
                ?prover_type,
                "A proof was received for a batch and type that is already stored"
            );
        } else {
            metrics!(if let Ok(assignments) = self.assignments.lock()
                && let Some(claim) = assignments.get(&(batch_number, prover_type))
                && claim.seal_generation == seal_generation
            {
                let proving_time: i64 =
                    claim
                        .claimed_at
                        .elapsed()
                        .as_secs()
                        .try_into()
                        .map_err(|_| {
                            ProofCoordinatorError::InternalError(
                                "failed to convert proving time to i64".to_string(),
                            )
                        })?;
                METRICS.set_batch_proving_time(batch_number, proving_time)?;
            });
            let is_stored = self
                .rollup_store
                .store_proof_by_batch_and_type(
                    batch_number,
                    seal_generation,
                    prover_type,
                    proof_bytes,
                )
                .await?;
            if !is_stored {
                warn!(
                    ?batch_number,
                    ?prover_type,
                    "Dropping the proof of a batch that was replaced while it was being proven"
                );
            }
        }

        self.unassign(batch_number, prover_type, seal_generation)
    }

    async fn handle_setup(
        &self,
        stream: &mut TcpStream,
        prover_type: ProverType,
        payload: Bytes,
    ) -> Result<(), ProofCoordinatorError> {
        info!("ProverSetup received for {prover_type}");

        match prover_type {
            ProverType::TDX => {
                let Some(key) = self.tdx_private_key.as_ref() else {
                    return Err(ProofCoordinatorError::MissingTDXPrivateKey);
                };
                let Some(qpl_tool_path) = self.qpl_tool_path.as_ref() else {
                    return Err(ProofCoordinatorError::Custom(
                        "Missing QPL tool path".to_string(),
                    ));
                };
                prepare_quote_prerequisites(
                    &self.eth_client,
                    &self.rpc_url,
                    &hex::encode(key.secret_bytes()),
                    &hex::encode(&payload),
                    qpl_tool_path,
                )
                .await
                .map_err(|e| {
                    ProofCoordinatorError::Custom(format!("Could not setup TDX key {e}"))
                })?;
                register_tdx_key(
                    &self.eth_client,
                    key,
                    self.on_chain_proposer_address,
                    payload,
                )
                .await?;
            }
            _ => {
                warn!("Setup requested for {prover_type}, which doesn't need setup.")
            }
        }

        let response = ProofData::prover_setup_ack();

        self.send_response(stream, &response).await?;
        info!("ProverSetupACK sent");
        Ok(())
    }

    /// Reads and parses the message of a client. An error if it goes past any of the limits.
    async fn read_request(
        &self,
        stream: &mut TcpStream,
    ) -> Result<serde_json::Result<ProofData<ProverInputData>>, ProofCoordinatorError> {
        let limits = &self.request_limits;
        // Connections that send nothing must not keep the ones that do waiting for a slot.
        timeout(limits.idle_timeout, stream.peek(&mut [0]))
            .await
            .map_err(|_| ProofCoordinatorError::RequestTimeout(limits.idle_timeout))??;
        let _slot = timeout(limits.slot_timeout, limits.slots.acquire())
            .await
            .map_err(|_| ProofCoordinatorError::NoRequestSlot(limits.slot_timeout))?
            .map_err(|e| ProofCoordinatorError::InternalError(e.to_string()))?;

        let mut buffer = Vec::new();
        // One more, to tell a message that ends at the limit from one that goes on.
        let mut stream = stream.take(limits.max_bytes.saturating_add(1));
        let read = timeout(limits.timeout, stream.read_to_end(&mut buffer))
            .await
            .map_err(|_| ProofCoordinatorError::RequestTimeout(limits.timeout))??;
        if u64::try_from(read).map_or(true, |read| read > limits.max_bytes) {
            return Err(ProofCoordinatorError::RequestTooLarge(limits.max_bytes));
        }
        Ok(serde_json::from_slice(&buffer))
    }

    /// Gives up after the time that a prover has for a batch: from then on another one can take the
    /// batch that the response is about.
    async fn send_response(
        &self,
        stream: &mut TcpStream,
        response: &ProofData<ProverInputData>,
    ) -> Result<(), ProofCoordinatorError> {
        let buffer = serde_json::to_vec(response)?;
        timeout(self.prover_timeout, stream.write_all(&buffer))
            .await
            .map_err(|_| ProofCoordinatorError::ResponseTimeout(self.prover_timeout))?
            .map_err(ProofCoordinatorError::ConnectionError)
    }
}

#[protocol]
pub trait ConnectionHandlerProtocol: Send + Sync {
    fn connection(&self, stream: Arc<TcpStream>, addr: SocketAddr) -> Result<(), ActorError>;
}

#[derive(Clone)]
struct ConnectionHandler {
    proof_coordinator: ProofCoordinator,
}

#[actor(protocol = ConnectionHandlerProtocol)]
impl ConnectionHandler {
    fn new(proof_coordinator: ProofCoordinator) -> Self {
        Self { proof_coordinator }
    }

    async fn spawn(
        proof_coordinator: ProofCoordinator,
        stream: Arc<TcpStream>,
        addr: SocketAddr,
    ) -> Result<(), ConnectionHandlerError> {
        let connection_handler = Self::new(proof_coordinator);
        let actor_ref = connection_handler.start();
        actor_ref
            .send(connection_handler_protocol::Connection { stream, addr })
            .map_err(ConnectionHandlerError::InternalError)
    }

    #[send_handler]
    async fn handle_connection_msg(
        &mut self,
        msg: connection_handler_protocol::Connection,
        ctx: &Context<Self>,
    ) {
        if let Err(err) = self.handle_connection(msg.stream).await {
            error!("Error handling connection from {}: {err}", msg.addr);
        } else {
            debug!("Connection from {} handled successfully", msg.addr);
        }
        ctx.stop();
    }

    async fn handle_connection(
        &mut self,
        stream: Arc<TcpStream>,
    ) -> Result<(), ProofCoordinatorError> {
        // TODO: This should be fixed in https://github.com/lambdaclass/ethrex/issues/3316
        // (stream should not be wrapped in an Arc)
        if let Some(mut stream) = Arc::into_inner(stream) {
            match self.proof_coordinator.read_request(&mut stream).await? {
                Ok(ProofData::InputRequest {
                    commit_hash,
                    prover_type,
                }) => {
                    if let Err(e) = self
                        .proof_coordinator
                        .handle_request(&mut stream, commit_hash, prover_type)
                        .await
                    {
                        error!("Failed to handle InputRequest: {e}");
                    }
                }
                Ok(ProofData::ProofSubmit {
                    id,
                    proof: proof_bytes,
                    seal_generation,
                }) => {
                    if let Err(e) = self
                        .proof_coordinator
                        .handle_submit(&mut stream, id, proof_bytes, seal_generation)
                        .await
                    {
                        error!("Failed to handle ProofSubmit: {e}");
                    }
                }
                Ok(ProofData::ProverSetup {
                    prover_type,
                    payload,
                }) => {
                    if let Err(e) = self
                        .proof_coordinator
                        .handle_setup(&mut stream, prover_type, payload)
                        .await
                    {
                        error!("Failed to handle ProverSetup: {e}");
                    }
                }
                Ok(_) => {
                    warn!("Invalid request");
                }
                Err(e) => {
                    warn!("Failed to parse request: {e}");
                }
            }
            debug!("Connection closed");
        } else {
            error!("Unable to use stream");
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use ethrex_common::types::{batch::Batch, block_execution_witness::ExecutionWitness};
    use ethrex_l2_common::prover::ProofBytes;
    use ethrex_storage_rollup::{EngineTypeRollup, SQLStore};

    const VERSION: &str = "version";
    const PROVER: ProverType = ProverType::Exec;

    async fn coordinator() -> ProofCoordinator {
        coordinator_with(StoreRollup::default()).await
    }

    async fn coordinator_with(rollup_store: StoreRollup) -> ProofCoordinator {
        rollup_store.init().await.unwrap();
        // Nothing is asked to L1.
        let rpc_url = "http://127.0.0.1:1";
        ProofCoordinator {
            eth_client: EthClient::new(rpc_url.parse().unwrap()).unwrap(),
            on_chain_proposer_address: Address::zero(),
            rollup_store,
            rpc_url: rpc_url.to_owned(),
            tdx_private_key: None,
            needed_proof_types: vec![PROVER],
            aligned: false,
            git_commit_hash: VERSION.to_owned(),
            qpl_tool_path: None,
            assignments: Default::default(),
            next_claim_id: Default::default(),
            prover_timeout: Duration::from_secs(3600),
            request_limits: RequestLimits::default(),
        }
    }

    /// Seals a batch with a single block and this input, in place of the one with its number.
    async fn seal(coordinator: &ProofCoordinator, number: u64, elasticity_multiplier: u64) {
        let batch = Batch {
            number,
            first_block: number,
            last_block: number,
            ..Default::default()
        };
        let input = ProverInputData {
            blocks: Vec::new(),
            execution_witness: Default::default(),
            elasticity_multiplier,
            blob_commitment: [0; 48],
            blob_proof: [0; 48],
            fee_configs: Vec::new(),
        };
        coordinator
            .rollup_store
            .seal_batch_with_prover_input(batch, VERSION, input)
            .await
            .unwrap();
    }

    fn proof(byte: u8) -> ProverOutput {
        ProverOutput::Proof(ProofBytes {
            prover_type: PROVER,
            proof: vec![byte],
        })
    }

    async fn stored_proof(coordinator: &ProofCoordinator, number: u64) -> Option<Vec<u8>> {
        let proof = coordinator
            .rollup_store
            .get_proof_by_batch_and_type(number, PROVER)
            .await
            .unwrap()?;
        let ProverOutput::Proof(proof) = proof else {
            panic!("another kind of proof");
        };
        Some(proof.proof)
    }

    /// The two ends of a connection, the one of the client first.
    async fn connect() -> (TcpStream, Arc<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        (client, Arc::new(stream))
    }

    async fn handle(
        coordinator: &ProofCoordinator,
        stream: Arc<TcpStream>,
    ) -> Result<(), ProofCoordinatorError> {
        let mut handler = ConnectionHandler::new(coordinator.clone());
        let handled = handler.handle_connection(stream);
        // No limit of these tests is close to this.
        timeout(Duration::from_secs(60), handled)
            .await
            .expect("the connection is still being handled")
    }

    /// Sends `message` to the coordinator as a prover does, and returns the response.
    async fn send(coordinator: &ProofCoordinator, message: &[u8]) -> ProofData<ProverInputData> {
        let (mut prover, stream) = connect().await;
        prover.write_all(message).await.unwrap();
        prover.shutdown().await.unwrap();
        handle(coordinator, stream).await.unwrap();
        let mut response = Vec::new();
        prover.read_to_end(&mut response).await.unwrap();
        serde_json::from_slice(&response).unwrap()
    }

    /// The number, the generation and the input of the batch that a prover gets, if there is any.
    async fn request(coordinator: &ProofCoordinator) -> Option<(u64, u64, u64)> {
        let request = ProofData::<ProverInputData>::input_request(VERSION.to_owned(), PROVER);
        let request = serde_json::to_vec(&request).unwrap();
        let ProofData::InputResponse {
            id,
            input,
            seal_generation,
            ..
        } = send(coordinator, &request).await
        else {
            panic!("not an input");
        };
        Some((id?, seal_generation, input?.elasticity_multiplier))
    }

    async fn submit(coordinator: &ProofCoordinator, number: u64, generation: u64, byte: u8) {
        let proof = ProofData::<ProverInputData>::proof_submit(number, proof(byte), generation);
        let response = send(coordinator, &serde_json::to_vec(&proof).unwrap()).await;
        // Otherwise the prover would take it for an error.
        assert!(matches!(response, ProofData::ProofSubmitACK { id } if id == number));
    }

    /// The client doesn't close the connection, so the coordinator has to stop reading by itself.
    #[tokio::test]
    async fn a_request_past_the_size_limit_is_rejected_without_reading_the_rest() {
        let mut coordinator = coordinator().await;
        let request = ProofData::<ProverInputData>::input_request(VERSION.to_owned(), PROVER);
        let request = serde_json::to_vec(&request).unwrap();
        let size = u64::try_from(request.len()).unwrap();

        coordinator.request_limits.max_bytes = size;
        let response = send(&coordinator, &request).await;
        assert!(matches!(response, ProofData::InputResponse { .. }));

        coordinator.request_limits.max_bytes = size - 1;
        let (mut client, stream) = connect().await;
        client.write_all(&request).await.unwrap();
        let result = handle(&coordinator, stream).await;
        assert!(
            matches!(result, Err(ProofCoordinatorError::RequestTooLarge(max)) if max == size - 1),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_client_that_does_not_end_its_request_is_disconnected() {
        let mut coordinator = coordinator().await;
        let limits = &mut coordinator.request_limits;
        limits.idle_timeout = Duration::from_millis(100);
        limits.timeout = Duration::from_millis(200);
        let limits = limits.clone();
        for (start, limit) in [
            (b"".as_slice(), limits.idle_timeout),
            (b"{", limits.timeout),
        ] {
            let (mut client, stream) = connect().await;
            client.write_all(start).await.unwrap();
            let result = handle(&coordinator, stream).await;
            assert!(
                matches!(result, Err(ProofCoordinatorError::RequestTimeout(time)) if time == limit),
                "{result:?}"
            );
            let mut response = Vec::new();
            client.read_to_end(&mut response).await.unwrap();
            assert_eq!(response, b"");
        }
    }

    /// With a limit for each request but not for how many there are, there is no limit.
    #[tokio::test]
    async fn requests_wait_for_the_ones_being_read() {
        let mut coordinator = coordinator().await;
        coordinator.request_limits.slots = Arc::new(Semaphore::new(1));
        let slots = coordinator.request_limits.slots.clone();
        let request = ProofData::<ProverInputData>::input_request(VERSION.to_owned(), PROVER);
        let request = serde_json::to_vec(&request).unwrap();

        let (start, rest) = request.split_at(1);
        let (mut first, stream) = connect().await;
        first.write_all(start).await.unwrap();
        let first_handled = tokio::spawn({
            let coordinator = coordinator.clone();
            async move { handle(&coordinator, stream).await }
        });
        let is_taken = async {
            while slots.available_permits() > 0 {
                tokio::task::yield_now().await;
            }
        };
        let is_taken = timeout(Duration::from_secs(30), is_taken).await;
        is_taken.expect("the request being read has no slot");

        let mut impatient = coordinator.clone();
        impatient.request_limits.slot_timeout = Duration::from_millis(100);
        let (mut second, stream) = connect().await;
        second.write_all(&request).await.unwrap();
        second.shutdown().await.unwrap();
        let result = handle(&impatient, stream).await;
        assert!(
            matches!(result, Err(ProofCoordinatorError::NoRequestSlot(_))),
            "{result:?}"
        );

        first.write_all(rest).await.unwrap();
        first.shutdown().await.unwrap();
        first_handled.await.unwrap().unwrap();
        let response = send(&coordinator, &request).await;
        assert!(matches!(response, ProofData::InputResponse { .. }));
    }

    /// Provers throw away a proof that they can't submit.
    #[tokio::test]
    async fn connections_that_send_nothing_do_not_keep_a_request_waiting() {
        let mut coordinator = coordinator().await;
        coordinator.request_limits.slots = Arc::new(Semaphore::new(1));
        coordinator.request_limits.idle_timeout = Duration::from_secs(3600);
        coordinator.request_limits.slot_timeout = Duration::from_millis(500);
        let mut idle = Vec::new();
        for _ in 0..3 {
            let (client, stream) = connect().await;
            let coordinator = coordinator.clone();
            let handled = tokio::spawn(async move { handle(&coordinator, stream).await });
            // For it to be waiting for the client by the time the request comes.
            tokio::task::yield_now().await;
            idle.push((client, handled));
        }

        seal(&coordinator, 1, 10).await;
        let prove = async {
            let (number, generation, _) = request(&coordinator).await.unwrap();
            submit(&coordinator, number, generation, 1).await;
        };
        let proven = timeout(Duration::from_secs(30), prove).await;

        proven.expect("the prover is still waiting");
        assert_eq!(stored_proof(&coordinator, 1).await, Some(vec![1]));
        for (_client, handled) in idle {
            assert!(!handled.is_finished());
            handled.abort();
        }
    }

    #[tokio::test]
    async fn a_request_has_all_of_its_time_once_it_has_a_slot() {
        let mut coordinator = coordinator().await;
        coordinator.request_limits.slots = Arc::new(Semaphore::new(1));
        coordinator.request_limits.timeout = Duration::from_millis(500);
        let slots = coordinator.request_limits.slots.clone();
        let slot = slots.acquire().await.unwrap();

        let (response, ()) = tokio::join!(request(&coordinator), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(slot);
        });

        assert_eq!(response, None, "there is no batch, but it is answered");
    }

    /// The batch goes to another prover once the time for it runs out, so nobody needs the rest.
    #[tokio::test]
    async fn a_client_that_does_not_read_its_response_is_disconnected() {
        let mut coordinator = coordinator().await;
        coordinator.prover_timeout = Duration::from_millis(100);
        // More than what the buffers of a connection take.
        let input = ProofData::input_response(
            1,
            ProverInputData {
                blocks: Vec::new(),
                execution_witness: ExecutionWitness {
                    codes: vec![vec![0; 32 * 1024 * 1024]],
                    ..Default::default()
                },
                elasticity_multiplier: 0,
                blob_commitment: [0; 48],
                blob_proof: [0; 48],
                fee_configs: Vec::new(),
            },
            ProofFormat::Groth16,
            1,
        );
        let (_client, stream) = connect().await;
        let mut stream = Arc::into_inner(stream).unwrap();

        let sent = coordinator.send_response(&mut stream, &input);
        let result = timeout(Duration::from_secs(30), sent).await;

        let result = result.expect("the response is still being sent");
        assert!(
            matches!(result, Err(ProofCoordinatorError::ResponseTimeout(_))),
            "{result:?}"
        );
    }

    /// Stored for the new batch, the proof would keep every prover from proving it.
    #[tokio::test]
    async fn the_proof_of_a_replaced_batch_is_not_taken_for_the_new_one() {
        // The new batch can be assigned to another prover before the first one ends, or after.
        for is_reassigned_first in [true, false] {
            let coordinator = coordinator().await;
            seal(&coordinator, 1, 10).await;
            let Some((1, replaced, 10)) = request(&coordinator).await else {
                panic!("batch 1 has to be proven");
            };
            assert_eq!(request(&coordinator).await, None, "it is assigned");

            seal(&coordinator, 1, 20).await;
            let current = if is_reassigned_first {
                let current = request(&coordinator).await;
                submit(&coordinator, 1, replaced, 1).await;
                // Its prover goes on with it.
                assert_eq!(request(&coordinator).await, None);
                current
            } else {
                submit(&coordinator, 1, replaced, 1).await;
                request(&coordinator).await
            };

            assert_eq!(stored_proof(&coordinator, 1).await, None);
            let Some((1, current, 20)) = current else {
                panic!("the new batch has to be proven: {current:?}");
            };
            assert!(current > replaced);
            submit(&coordinator, 1, current, 2).await;
            assert_eq!(stored_proof(&coordinator, 1).await, Some(vec![2]));
            // Not even now.
            submit(&coordinator, 1, replaced, 1).await;
            assert_eq!(stored_proof(&coordinator, 1).await, Some(vec![2]));
            assert_eq!(request(&coordinator).await, None);
        }
    }

    /// Nobody proves the batch that was sealed last if its number goes on being taken for proven.
    #[tokio::test]
    async fn a_batch_sealed_in_place_of_a_proven_one_is_assigned() {
        let coordinator = coordinator().await;
        for number in [1, 2] {
            seal(&coordinator, number, 10).await;
            let (assigned, generation, _) = request(&coordinator).await.unwrap();
            assert_eq!(assigned, number);
            submit(&coordinator, number, generation, 1).await;
        }
        // It goes through the proven ones, and remembers them.
        assert_eq!(request(&coordinator).await, None);

        seal(&coordinator, 1, 20).await;
        let (number, generation, input) = request(&coordinator).await.unwrap();
        assert_eq!((number, input), (1, 20));
        submit(&coordinator, 1, generation, 2).await;
        assert_eq!(stored_proof(&coordinator, 1).await, Some(vec![2]));
        // It was removed along with the one it came after.
        assert_eq!(request(&coordinator).await, None);
        assert_eq!(stored_proof(&coordinator, 2).await, None);
    }

    #[tokio::test]
    async fn provers_get_different_batches_until_their_time_is_over() {
        let mut coordinator = coordinator().await;
        for number in [1, 2] {
            seal(&coordinator, number, number).await;
        }
        for number in [1, 2] {
            let (assigned, _, input) = request(&coordinator).await.unwrap();
            assert_eq!((assigned, input), (number, number));
        }
        assert_eq!(request(&coordinator).await, None);

        coordinator.prover_timeout = Duration::ZERO;
        tokio::time::sleep(Duration::from_millis(1)).await;
        let (assigned, _, _) = request(&coordinator).await.unwrap();
        assert_eq!(assigned, 1);
    }

    /// L1 can reject a proof, which is deleted then.
    #[tokio::test]
    async fn a_batch_whose_proof_is_deleted_is_assigned_again_at_once() {
        let coordinator = coordinator().await;
        seal(&coordinator, 1, 10).await;
        let (_, generation, _) = request(&coordinator).await.unwrap();
        submit(&coordinator, 1, generation, 1).await;
        coordinator
            .rollup_store
            .delete_proof_by_batch_and_type(1, PROVER)
            .await
            .unwrap();
        assert_eq!(request(&coordinator).await, Some((1, generation, 10)));
    }

    /// Its input and its generation are read one after the other.
    #[test]
    fn a_batch_being_replaced_is_assigned_with_its_own_input() {
        use futures::executor::block_on;

        let coordinator = block_on(coordinator());
        let seals = 20_000;
        block_on(seal(&coordinator, 1, 0));
        let first = block_on(coordinator.rollup_store.get_seal_generation(1));
        let first = first.unwrap().unwrap();
        std::thread::scope(|scope| {
            let committer = scope.spawn(|| {
                // The input of each batch is how many were sealed before it.
                for input in 1..=seals {
                    block_on(seal(&coordinator, 1, input));
                }
            });
            let mut last_generation = first - 1;
            while last_generation < first + seals {
                let has_ended = committer.is_finished();
                let assigned = block_on(coordinator.next_batch_to_assign(VERSION, PROVER)).unwrap();
                let Some(assigned) = assigned else {
                    // Every batch is assigned once.
                    assert!(!has_ended, "the last one is {last_generation}");
                    continue;
                };
                let generation = assigned.seal_generation;
                assert_eq!(assigned.input.elasticity_multiplier, generation - first);
                assert!(generation > last_generation);
                last_generation = generation;
            }
        });
    }

    /// What the prover of an older version makes of the input that it gets, and the proof that it
    /// sends. It knows nothing about generations.
    async fn request_as_older_version(coordinator: &ProofCoordinator) -> Option<(u64, u64)> {
        let (id, _, input) = request(coordinator).await?;
        Some((id, input))
    }

    async fn submit_as_older_version(coordinator: &ProofCoordinator, id: u64, byte: u8) {
        let submit = ProofData::<ProverInputData>::proof_submit(id, proof(byte), 0);
        let mut submit = serde_json::to_value(&submit).unwrap();
        let fields = submit
            .get_mut("ProofSubmit")
            .and_then(|v| v.as_object_mut());
        assert!(fields.unwrap().remove("seal_generation").is_some());
        let response = send(coordinator, &serde_json::to_vec(&submit).unwrap()).await;
        assert!(matches!(response, ProofData::ProofSubmitACK { id: sent } if sent == id));
    }

    /// Only the provers of the version that sealed a batch can prove it. One of them can still be
    /// working on a batch that was replaced before the upgrade.
    #[tokio::test]
    async fn a_batch_of_an_older_version_is_proven_after_the_upgrade_but_not_with_an_earlier_proof()
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollup_store");
        let store = StoreRollup::new(&path, EngineTypeRollup::SQL).unwrap();
        seal(&coordinator_with(store).await, 1, 10).await;
        let database = SQLStore::new(&path).unwrap();
        let drop = "DROP TABLE seal_generations";
        database.query(drop, ()).await.unwrap();
        let store = StoreRollup::new(&path, EngineTypeRollup::SQL).unwrap();
        let coordinator = coordinator_with(store).await;

        // Of the batch that it had, or of another one that it was sealed in place of.
        submit_as_older_version(&coordinator, 1, 1).await;
        assert_eq!(stored_proof(&coordinator, 1).await, None);

        let (id, 10) = request_as_older_version(&coordinator).await.unwrap() else {
            panic!("another batch");
        };
        assert_eq!(request(&coordinator).await, None, "it is assigned");
        // It doesn't free the batch for another prover either.
        submit_as_older_version(&coordinator, 1, 1).await;
        assert_eq!(request(&coordinator).await, None, "it is assigned");
        assert_eq!(stored_proof(&coordinator, 1).await, None);
        submit_as_older_version(&coordinator, id, 2).await;
        assert_eq!(stored_proof(&coordinator, 1).await, Some(vec![2]));

        // The one that is sealed in place of it now has a generation.
        seal(&coordinator, 1, 20).await;
        for id in [1, id] {
            submit_as_older_version(&coordinator, id, 3).await;
            assert_eq!(stored_proof(&coordinator, 1).await, None);
        }
        let (1, generation, 20) = request(&coordinator).await.unwrap() else {
            panic!("another batch");
        };
        assert_ne!(generation, 0);
        submit(&coordinator, 1, generation, 4).await;
        assert_eq!(stored_proof(&coordinator, 1).await, Some(vec![4]));
    }

    /// The batches of the new store have the same numbers.
    #[tokio::test]
    async fn the_proof_of_a_batch_of_a_store_that_was_lost_is_not_taken_for_another_one() {
        let dir = tempfile::tempdir().unwrap();
        for engine in [EngineTypeRollup::InMemory, EngineTypeRollup::SQL] {
            let start = async |name: &str| {
                let store = StoreRollup::new(&dir.path().join(name), engine).unwrap();
                let coordinator = coordinator_with(store).await;
                seal(&coordinator, 1, 10).await;
                coordinator
            };
            let (_, lost, _) = request(&start("lost").await).await.unwrap();

            let coordinator = start("new").await;
            submit(&coordinator, 1, lost, 1).await;

            assert_eq!(stored_proof(&coordinator, 1).await, None);
            let (_, generation, _) = request(&coordinator).await.unwrap();
            submit(&coordinator, 1, generation, 2).await;
            assert_eq!(stored_proof(&coordinator, 1).await, Some(vec![2]));
        }
    }

    #[tokio::test]
    async fn there_is_no_batch_to_prove_after_the_last_number() {
        for is_proven in [false, true] {
            let coordinator = coordinator().await;
            seal(&coordinator, u64::MAX, 10).await;
            let verified = async |number| {
                let store = &coordinator.rollup_store;
                let stored = store.set_latest_verified_batch_proof(number, 0);
                stored.await.unwrap();
            };
            verified(u64::MAX - 1).await;
            let (u64::MAX, generation, 10) = request(&coordinator).await.unwrap() else {
                panic!("another batch");
            };
            if is_proven {
                submit(&coordinator, u64::MAX, generation, 1).await;
            }
            // The first request goes through the proven one, and the next through the assigned one.
            for _ in 0..2 {
                assert_eq!(request(&coordinator).await, None);
            }

            verified(u64::MAX).await;
            assert_eq!(request(&coordinator).await, None);
        }
    }

    /// The version that wrote the archive, when fee caps were `u64`.
    const PREVIOUS_VERSION: &str = "rkyv-0.8.15";

    /// A coordinator of a newer version, over a copy of a rollup store whose batches 1 and 2
    /// were stored by [`PREVIOUS_VERSION`].
    async fn upgraded_coordinator(dir: &tempfile::TempDir) -> ProofCoordinator {
        let path = dir.path().join("rollup.db");
        std::fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/rollup_store/prover_inputs_rkyv_0_8_15.sqlite"
            ),
            &path,
        )
        .unwrap();
        let rollup_store = StoreRollup::new(&path, EngineTypeRollup::SQL).unwrap();
        // The archive has only the inputs, and that version stored them for the batches it sealed.
        SQLStore::new(&path)
            .unwrap()
            .query(
                "INSERT INTO state_roots VALUES (1, zeroblob(32)), (2, zeroblob(32))",
                (),
            )
            .await
            .unwrap()
            .next()
            .await
            .unwrap();
        ProofCoordinator {
            eth_client: EthClient::new("http://localhost:8545".parse().unwrap()).unwrap(),
            on_chain_proposer_address: Address::zero(),
            rollup_store,
            rpc_url: String::new(),
            tdx_private_key: None,
            needed_proof_types: vec![ProverType::Exec],
            aligned: false,
            git_commit_hash: "upgraded".to_string(),
            qpl_tool_path: None,
            assignments: Arc::default(),
            next_claim_id: Arc::default(),
            prover_timeout: Duration::from_secs(600),
            request_limits: RequestLimits::default(),
        }
    }

    fn assigned_batches(coordinator: &ProofCoordinator) -> Vec<u64> {
        let assignments = coordinator.assignments.lock().unwrap();
        let mut batches: Vec<u64> = assignments.keys().map(|(batch, _)| *batch).collect();
        batches.sort();
        batches
    }

    /// Batches committed before an upgrade are proved by the previous version's prover,
    /// which the upgraded coordinator serves from the rows that version stored.
    #[tokio::test]
    async fn the_previous_versions_prover_gets_its_batches_after_an_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = upgraded_coordinator(&dir).await;

        // A prover of the new version has nothing to prove and holds no batch back.
        let assigned = coordinator
            .next_batch_to_assign("upgraded", ProverType::Exec)
            .await
            .unwrap();
        assert!(assigned.is_none());
        assert_eq!(assigned_batches(&coordinator), Vec::<u64>::new());

        for (batch, blocks) in [(1, vec![1_265_656]), (2, vec![42])] {
            let assigned = coordinator
                .next_batch_to_assign(PREVIOUS_VERSION, ProverType::Exec)
                .await
                .unwrap()
                .unwrap();
            assert_eq!((assigned.number, assigned.seal_generation), (batch, 0));
            let blocks_to_prove = assigned.input.blocks.iter();
            let numbers: Vec<u64> = blocks_to_prove.map(|b| b.header.number).collect();
            assert_eq!(numbers, blocks);
        }
        assert_eq!(assigned_batches(&coordinator), vec![1, 2]);
    }

    /// A row that cannot be decoded fails the request, but does not leave the batch assigned
    /// to a prover that never got it.
    #[tokio::test]
    async fn a_batch_whose_input_fails_to_decode_is_not_left_assigned() {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = upgraded_coordinator(&dir).await;
        let raw_store = SQLStore::new(dir.path().join("rollup.db")).unwrap();
        raw_store
            .query(
                "UPDATE batch_prover_input SET prover_input = X'00' WHERE batch = 1",
                (),
            )
            .await
            .unwrap()
            .next()
            .await
            .unwrap();

        let result = coordinator
            .next_batch_to_assign(PREVIOUS_VERSION, ProverType::Exec)
            .await;
        assert!(matches!(
            result,
            Err(ProofCoordinatorError::FailedAccessingRollupStore(_))
        ));
        assert_eq!(assigned_batches(&coordinator), Vec::<u64>::new());
    }

    /// A prover whose claim times out while its input is still being read, and whose read then
    /// fails, leaves alone the claim of the prover that took the batch in the meantime.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_read_keeps_the_claim_that_replaced_an_expired_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut coordinator = upgraded_coordinator(&dir).await;
        coordinator.prover_timeout = Duration::from_millis(1);
        // Reading an input now takes SQLite a count to ten million, and gives a row that does
        // not decode. Checking that there is one does not read it.
        let raw_store = SQLStore::new(dir.path().join("rollup.db")).unwrap();
        for statement in [
            "ALTER TABLE batch_prover_input RENAME TO stored_prover_input",
            "CREATE VIEW batch_prover_input AS SELECT batch, prover_version, (
                WITH RECURSIVE counter(n) AS (
                    SELECT 1 UNION ALL SELECT n + 1 FROM counter LIMIT 10000000
                )
                SELECT CASE WHEN count(*) > 0 THEN X'00' END FROM counter
            ) AS prover_input FROM stored_prover_input",
        ] {
            let mut rows = raw_store.query(statement, ()).await.unwrap();
            rows.next().await.unwrap();
        }

        let slow_request = tokio::spawn({
            let coordinator = coordinator.clone();
            async move {
                coordinator
                    .next_batch_to_assign(PREVIOUS_VERSION, ProverType::Exec)
                    .await
            }
        });
        while assigned_batches(&coordinator).is_empty() {
            assert!(!slow_request.is_finished());
            tokio::task::yield_now().await;
        }
        let newer_claim = loop {
            if let Some(id) = coordinator.claim_batch(1, ProverType::Exec, 0).unwrap() {
                break id;
            }
        };
        assert!(!slow_request.is_finished());

        assert!(matches!(
            slow_request.await.unwrap(),
            Err(ProofCoordinatorError::FailedAccessingRollupStore(_))
        ));
        let claim_id = |batch| {
            let assignments = coordinator.assignments.lock().unwrap();
            assignments
                .get(&(batch, ProverType::Exec))
                .map(|claim| claim.id)
        };
        assert_eq!(claim_id(1), Some(newer_claim));

        // The newer claim's own failure does release the batch.
        coordinator
            .release_claim(1, ProverType::Exec, newer_claim)
            .unwrap();
        assert_eq!(claim_id(1), None);
    }
}
