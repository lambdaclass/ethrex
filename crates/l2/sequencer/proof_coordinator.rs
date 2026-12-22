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
    ) -> Result<Option<(u64, ProverInputData)>, ProofCoordinatorError> {
        let base_batch = 1 + self.rollup_store.get_latest_verified_batch_proof().await?.0;

        loop {
            let candidate = self.next_unassigned_batch(base_batch, prover_type)?;

            // No prover input for this version — nothing left to assign. Checked before
            // claiming the batch, so that a prover of a version that did not commit it
            // never holds it back from the ones that can prove it.
            if !self
                .rollup_store
                .contains_prover_input_by_batch_and_version(candidate, commit_hash)
                .await?
            {
                return Ok(None);
            }

            // Another prover may have claimed it since it was found unassigned.
            let Some(claim_id) = self.claim_batch(candidate, prover_type)? else {
                continue;
            };

            match self
                .unproved_input(candidate, commit_hash, prover_type)
                .await
            {
                Ok(Some(input)) => return Ok(Some((candidate, input))),
                // Skip batches where this proof type already exists (keep assignment
                // so the scan advances past it on next iteration)
                Ok(None) => {
                    debug!("Proof for {prover_type} already exists for batch {candidate}, skipping")
                }
                // Release it, or no prover would get the batch until the assignment expires.
                Err(e) => {
                    self.release_claim(candidate, prover_type, claim_id)?;
                    return Err(e);
                }
            }
        }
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

    /// The first batch from `base_batch` on that no prover of this type is working on.
    fn next_unassigned_batch(
        &self,
        base_batch: u64,
        prover_type: ProverType,
    ) -> Result<u64, ProofCoordinatorError> {
        let mut assignments = self.lock_assignments()?;
        assignments.retain(|&(batch, _), _| batch >= base_batch);

        // Ends within `assignments.len()` steps: each one passes an assigned batch.
        let mut batch = base_batch;
        while self.is_assigned(&assignments, batch, prover_type) {
            batch += 1;
        }
        Ok(batch)
    }

    /// Assigns `batch` to a prover of this type and returns the id of its claim, or `None` if
    /// one is already on it.
    fn claim_batch(
        &self,
        batch: u64,
        prover_type: ProverType,
    ) -> Result<Option<u64>, ProofCoordinatorError> {
        let mut assignments = self.lock_assignments()?;
        if self.is_assigned(&assignments, batch, prover_type) {
            return Ok(None);
        }
        let id = self.next_claim_id.fetch_add(1, Ordering::Relaxed);
        let claim = Claim {
            id,
            claimed_at: Instant::now(),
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
        let mut assignments = self.lock_assignments()?;
        if assignments
            .get(&(batch, prover_type))
            .is_some_and(|claim| claim.id == claim_id)
        {
            assignments.remove(&(batch, prover_type));
        }
        Ok(())
    }

    /// Whether a prover of this type took `batch` and has not timed out.
    fn is_assigned(&self, assignments: &Assignments, batch: u64, prover_type: ProverType) -> bool {
        assignments
            .get(&(batch, prover_type))
            .is_some_and(|claim| claim.claimed_at.elapsed() <= self.prover_timeout)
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
            send_response(stream, &response).await?;
            return Ok(());
        }

        // Step 2: Find the next unassigned batch for this prover.
        let Some((batch_to_prove, input)) =
            self.next_batch_to_assign(&commit_hash, prover_type).await?
        else {
            // Distinguish "wrong version" from "no work available" so the
            // prover client knows whether its binary is outdated.
            if commit_hash != self.git_commit_hash {
                send_response(stream, &ProofData::version_mismatch()).await?;
                info!("VersionMismatch sent");
            } else {
                send_response(stream, &ProofData::empty_input_response()).await?;
                info!("Empty InputResponse sent (no work available)");
            }
            return Ok(());
        };

        let format = if self.aligned {
            ProofFormat::Compressed
        } else {
            ProofFormat::Groth16
        };
        let response = ProofData::input_response(batch_to_prove, input, format);
        send_response(stream, &response).await?;
        info!("InputResponse sent for batch number: {batch_to_prove}");

        Ok(())
    }

    async fn handle_submit(
        &self,
        stream: &mut TcpStream,
        batch_number: u64,
        proof_bytes: ProverOutput,
    ) -> Result<(), ProofCoordinatorError> {
        info!("ProofSubmit received for batch number: {batch_number}");

        // Check if we have a proof for this batch and prover type
        let prover_type = proof_bytes.prover_type();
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
            self.rollup_store
                .store_proof_by_batch_and_type(batch_number, prover_type, proof_bytes)
                .await?;
        }

        // Remove the assignment for this (batch, prover_type)
        if let Ok(mut assignments) = self.assignments.lock() {
            assignments.remove(&(batch_number, prover_type));
        }

        let response = ProofData::proof_submit_ack(batch_number);
        send_response(stream, &response).await?;
        info!("ProofSubmit ACK sent");
        Ok(())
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

        send_response(stream, &response).await?;
        info!("ProverSetupACK sent");
        Ok(())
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
        let mut buffer = Vec::new();
        // TODO: This should be fixed in https://github.com/lambdaclass/ethrex/issues/3316
        // (stream should not be wrapped in an Arc)
        if let Some(mut stream) = Arc::into_inner(stream) {
            stream.read_to_end(&mut buffer).await?;

            let data: Result<ProofData<ProverInputData>, _> = serde_json::from_slice(&buffer);
            match data {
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
                    id: batch_number,
                    proof: proof_bytes,
                }) => {
                    if let Err(e) = self
                        .proof_coordinator
                        .handle_submit(&mut stream, batch_number, proof_bytes)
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

async fn send_response(
    stream: &mut TcpStream,
    response: &ProofData<ProverInputData>,
) -> Result<(), ProofCoordinatorError> {
    let buffer = serde_json::to_vec(response)?;
    stream
        .write_all(&buffer)
        .await
        .map_err(ProofCoordinatorError::ConnectionError)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_storage_rollup::{EngineTypeRollup, SQLStore};

    /// The version that wrote the archive, when fee caps were `u64`.
    const PREVIOUS_VERSION: &str = "rkyv-0.8.15";

    /// A coordinator of a newer version, over a copy of a rollup store whose batches 1 and 2
    /// were stored by [`PREVIOUS_VERSION`].
    fn upgraded_coordinator(dir: &tempfile::TempDir) -> ProofCoordinator {
        let path = dir.path().join("rollup.db");
        std::fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/rollup_store/prover_inputs_rkyv_0_8_15.sqlite"
            ),
            &path,
        )
        .unwrap();
        ProofCoordinator {
            eth_client: EthClient::new("http://localhost:8545".parse().unwrap()).unwrap(),
            on_chain_proposer_address: Address::zero(),
            rollup_store: StoreRollup::new(&path, EngineTypeRollup::SQL).unwrap(),
            rpc_url: String::new(),
            tdx_private_key: None,
            needed_proof_types: vec![ProverType::Exec],
            aligned: false,
            git_commit_hash: "upgraded".to_string(),
            qpl_tool_path: None,
            assignments: Arc::default(),
            next_claim_id: Arc::default(),
            prover_timeout: Duration::from_secs(600),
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
        let coordinator = upgraded_coordinator(&dir);

        // A prover of the new version has nothing to prove and holds no batch back.
        let assigned = coordinator
            .next_batch_to_assign("upgraded", ProverType::Exec)
            .await
            .unwrap();
        assert!(assigned.is_none());
        assert_eq!(assigned_batches(&coordinator), Vec::<u64>::new());

        for (batch, blocks) in [(1, vec![1_265_656]), (2, vec![42])] {
            let (assigned, input) = coordinator
                .next_batch_to_assign(PREVIOUS_VERSION, ProverType::Exec)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(assigned, batch);
            let numbers: Vec<u64> = input.blocks.iter().map(|b| b.header.number).collect();
            assert_eq!(numbers, blocks);
        }
        assert_eq!(assigned_batches(&coordinator), vec![1, 2]);
    }

    /// A row that cannot be decoded fails the request, but does not leave the batch assigned
    /// to a prover that never got it.
    #[tokio::test]
    async fn a_batch_whose_input_fails_to_decode_is_not_left_assigned() {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = upgraded_coordinator(&dir);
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
        let mut coordinator = upgraded_coordinator(&dir);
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
            if let Some(id) = coordinator.claim_batch(1, ProverType::Exec).unwrap() {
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
