use crate::{
    backend::{BackendType, ExecBackend, ProverBackend},
    protocol::ProofData,
};
use ethrex_common::types::prover::{ProofFormat, ProverOutput, ProverType};
use ethrex_guest_program::input::ProgramInput;
use serde::{Serialize, de::DeserializeOwned};
use spawned_concurrency::{
    error::ActorError,
    protocol, send_handler,
    tasks::{Actor, ActorStart as _, Backend, Context, Handler, Init, send_after},
};
use std::time::Duration;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tracing::{debug, error, info, warn};
use url::Url;

struct ProverData {
    id: u64,
    input: ProgramInput,
    format: ProofFormat,
    /// Sent back along with the proof, see [`ProofData::InputResponse`].
    seal_generation: u64,
}

/// The result of polling a proof coordinator for work.
enum InputRequest {
    /// Work was assigned to this prover.
    Work(Box<ProverData>),
    /// No work available right now (prover ahead of proposer, proof already
    /// exists, version mismatch). The prover should retry later.
    RetryLater,
    /// The coordinator permanently rejected this prover's type.
    /// The prover should skip this coordinator and continue with others.
    ProverTypeNotNeeded(ProverType),
}

/// Configuration for the generic prover pull loop.
pub struct ProverPullConfig {
    pub proof_coordinator_endpoints: Vec<Url>,
    pub proving_time_ms: u64,
    pub timed: bool,
    pub commit_hash: String,
}

/// Protocol for the generic Prover actor.
#[protocol]
pub trait ProverProtocol: Send + Sync {
    /// Poll all coordinator endpoints for work, prove, and submit.
    /// After completing one cycle, reschedules itself via `send_after`.
    fn poll(&self) -> Result<(), ActorError>;
    /// Stop the prover gracefully.
    fn abort(&self) -> Result<(), ActorError>;
}

/// Generic prover that polls coordinator endpoints for work, proves, and submits.
///
/// Uses a periodic polling loop: each `Poll` message triggers one cycle across
/// all configured endpoints, then schedules the next `Poll` after the configured
/// delay. Send `Abort` to stop the prover cleanly.
///
/// - `B` is the backend (SP1, RISC0, Exec, etc.)
/// - `I` is the input type received from the coordinator (e.g., `ProverInputData` for L2,
///   `ProgramInput` for L1). Must implement `Into<ProgramInput>`.
pub struct Prover<B: ProverBackend, I> {
    backend: B,
    config: ProverPullConfig,
    _input: std::marker::PhantomData<I>,
}

impl<B: ProverBackend, I> Prover<B, I>
where
    I: Into<ProgramInput> + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    pub fn new(backend: B, config: ProverPullConfig) -> Self {
        Self {
            backend,
            config,
            _input: std::marker::PhantomData,
        }
    }

    /// Run one polling cycle: iterate all coordinator endpoints, request work,
    /// prove, and submit results.
    async fn poll_endpoints(&self) {
        for endpoint in &self.config.proof_coordinator_endpoints {
            let prover_data = match self.request_new_input(endpoint).await {
                Ok(InputRequest::Work(data)) => *data,
                Ok(InputRequest::RetryLater) => continue,
                Ok(InputRequest::ProverTypeNotNeeded(prover_type)) => {
                    error!(
                        %endpoint,
                        "Proof coordinator does not need {prover_type} proofs. \
                         This prover's backend is not in the required proof types \
                         for this deployment."
                    );
                    continue;
                }
                Err(e) => {
                    error!(%endpoint, "Failed to request new data: {e}");
                    continue;
                }
            };

            let prover_output = if self.config.timed {
                self.backend
                    .prove_timed(prover_data.input, prover_data.format)
                    .and_then(|(output, elapsed)| {
                        info!(
                            id = prover_data.id,
                            proving_time_s = elapsed.as_secs(),
                            proving_time_ms =
                                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                            "Proved payload #{} in {:.2?}",
                            prover_data.id,
                            elapsed
                        );
                        self.backend.to_proof_bytes(output, prover_data.format)
                    })
            } else {
                self.backend
                    .prove(prover_data.input, prover_data.format)
                    .and_then(|output| {
                        info!(id = prover_data.id, "Proved payload #{}", prover_data.id);
                        self.backend.to_proof_bytes(output, prover_data.format)
                    })
            };
            let Ok(prover_output) = prover_output.inspect_err(|e| error!("{e}")) else {
                continue;
            };

            let _ = self
                .submit_proof(
                    endpoint,
                    prover_data.id,
                    prover_output,
                    prover_data.seal_generation,
                )
                .await
                .inspect_err(|e|
                // TODO: Retry?
                warn!(%endpoint, "Failed to submit proof: {e}"));
        }
    }

    async fn request_new_input(&self, endpoint: &Url) -> Result<InputRequest, String> {
        let request: ProofData<I> =
            ProofData::input_request(self.config.commit_hash.clone(), self.backend.prover_type());
        let response: ProofData<I> = connect_to_prover_server_wr(endpoint, &request)
            .await
            .map_err(|e| format!("Failed to get Response: {e}"))?;

        let (id, input, format, seal_generation) = match response {
            ProofData::InputResponse {
                id,
                input,
                format,
                seal_generation,
            } => (id, input, format, seal_generation),
            ProofData::VersionMismatch => {
                warn!(
                    "Version mismatch: the next payload to prove was built with a different code \
                     version. This prover may need to be updated."
                );
                return Ok(InputRequest::RetryLater);
            }
            ProofData::ProverTypeNotNeeded { prover_type } => {
                return Ok(InputRequest::ProverTypeNotNeeded(prover_type));
            }
            _ => return Err("Expecting ProofData::Response".to_owned()),
        };

        let (Some(id), Some(input), Some(format)) = (id, input, format) else {
            debug!(
                %endpoint,
                "No pending work, the prover may be ahead of the proposer"
            );
            return Ok(InputRequest::RetryLater);
        };

        info!(%endpoint, "Received payload #{id}");
        let input: ProgramInput = input.into();
        Ok(InputRequest::Work(Box::new(ProverData {
            id,
            input,
            format,
            seal_generation,
        })))
    }

    async fn submit_proof(
        &self,
        endpoint: &Url,
        id: u64,
        prover_output: ProverOutput,
        seal_generation: u64,
    ) -> Result<(), String> {
        let submit: ProofData<I> = ProofData::proof_submit(id, prover_output, seal_generation);

        let ProofData::ProofSubmitACK { id } = connect_to_prover_server_wr(endpoint, &submit)
            .await
            .map_err(|e| format!("Failed to get SubmitAck: {e}"))?
        else {
            return Err("Expecting ProofData::SubmitAck".to_owned());
        };

        info!(%endpoint, "Proof for payload #{id} accepted");
        Ok(())
    }
}

// Manual Actor + Handler impls because `#[actor]` doesn't support generic impl blocks.
impl<B, I> Actor for Prover<B, I>
where
    B: ProverBackend + Send + Sync + 'static,
    I: Into<ProgramInput> + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    // Returns an `Init`, which refines the trait's `impl Into<Init<Self>>`.
    #[allow(refining_impl_trait)]
    async fn started(&mut self, _ctx: &Context<Self>) -> Init<Self> {
        // Poll the coordinators at once; the handler schedules the next poll.
        Init::continue_with(prover_protocol::Poll)
    }
}

#[send_handler]
impl<B, I> Handler<prover_protocol::Poll> for Prover<B, I>
where
    B: ProverBackend + Send + Sync + 'static,
    I: Into<ProgramInput> + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    async fn handle(&mut self, _msg: prover_protocol::Poll, ctx: &Context<Self>) {
        self.poll_endpoints().await;
        send_after(
            Duration::from_millis(self.config.proving_time_ms),
            ctx.clone(),
            prover_protocol::Poll,
        );
    }
}

#[send_handler]
impl<B, I> Handler<prover_protocol::Abort> for Prover<B, I>
where
    B: ProverBackend + Send + Sync + 'static,
    I: Into<ProgramInput> + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    async fn handle(&mut self, _msg: prover_protocol::Abort, ctx: &Context<Self>) {
        // Stopping the actor ends the blocking runner cleanly.
        ctx.stop();
    }
}

/// Starts the prover with the appropriate backend based on the given config.
///
/// The caller provides the `ProverPullConfig` and the type parameter `I` determines
/// the input type used in the protocol.
///
/// The prover runs as an actor on a blocking thread (via `Backend::Blocking`) since
/// proving is CPU-intensive. This function blocks until the prover is stopped.
pub async fn start_prover<I>(backend_type: BackendType, config: ProverPullConfig)
where
    I: Into<ProgramInput> + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    match backend_type {
        BackendType::Exec => {
            let prover: Prover<ExecBackend, I> = Prover::new(ExecBackend::new(), config);
            run_prover(prover).await;
        }
        #[cfg(feature = "sp1")]
        BackendType::SP1 => {
            use crate::backend::sp1::{PROVER_SETUP, Sp1Backend, init_prover_setup};
            PROVER_SETUP.get_or_init(|| init_prover_setup(None));
            let prover: Prover<Sp1Backend, I> = Prover::new(Sp1Backend::new(), config);
            run_prover(prover).await;
        }
        #[cfg(feature = "risc0")]
        BackendType::RISC0 => {
            use crate::backend::Risc0Backend;
            let prover: Prover<Risc0Backend, I> = Prover::new(Risc0Backend::new(), config);
            run_prover(prover).await;
        }
        #[cfg(feature = "zisk")]
        BackendType::ZisK => {
            use crate::backend::ZiskBackend;
            let prover: Prover<ZiskBackend, I> = Prover::new(ZiskBackend::new(), config);
            run_prover(prover).await;
        }
    }
}

/// The largest response there can be. The input of a batch can take hundreds of MiB, and up to four
/// times as much in JSON.
const MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// How long the coordinator can go without sending anything. It sends nothing while it registers
/// the key of a prover on L1, for example.
const MAX_SILENCE: Duration = Duration::from_secs(600);

/// Reads until the other end closes the connection. An error if it sends more than `max_bytes`, or
/// nothing for as long as `max_silence`.
async fn read_response(
    stream: impl AsyncRead + Unpin,
    max_bytes: u64,
    max_silence: Duration,
) -> std::io::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    // One more, to tell a response that ends at the limit from one that goes on.
    let mut stream = stream.take(max_bytes.saturating_add(1));
    while timeout(max_silence, stream.read_buf(&mut buffer)).await?? > 0 {}
    if stream.limit() == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("the response has more than {max_bytes} bytes"),
        ));
    }
    Ok(buffer)
}

/// Runs `prover` on a blocking thread until it stops.
async fn run_prover<B, I>(prover: Prover<B, I>)
where
    B: ProverBackend + Send + Sync + 'static,
    I: Into<ProgramInput> + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    match prover.with_options(Backend::Blocking).start().await {
        Ok(actor_ref) => actor_ref.join().await,
        Err(err) => error!("Failed to start the prover: {err}"),
    }
}

async fn connect_to_prover_server_wr<I: Serialize + DeserializeOwned>(
    endpoint: &Url,
    write: &ProofData<I>,
) -> Result<ProofData<I>, Box<dyn std::error::Error>> {
    debug!("Connecting with {endpoint}");
    let mut stream = TcpStream::connect(&*endpoint.socket_addrs(|| None)?).await?;
    debug!("Connection established!");

    stream.write_all(&serde_json::to_vec(&write)?).await?;
    stream.shutdown().await?;

    let buffer = read_response(stream, MAX_RESPONSE_BYTES, MAX_SILENCE).await?;

    let response: Result<ProofData<I>, _> = serde_json::from_slice(&buffer);
    Ok(response?)
}

// The coordinator is the one of an L2.
#[cfg(all(test, feature = "l2"))]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::backend::BackendError;
    use ethrex_common::types::prover::ProofBytes;
    use serde::Deserialize;
    use std::io::ErrorKind;
    use tokio::net::TcpListener;

    #[derive(Serialize, Deserialize)]
    struct Input {}

    impl From<Input> for ProgramInput {
        fn from(_: Input) -> Self {
            Self::default()
        }
    }

    /// Proves anything with an empty proof.
    struct EmptyProofs;

    impl ProverBackend for EmptyProofs {
        type ProofOutput = ();
        type SerializedInput = ();

        fn prover_type(&self) -> ProverType {
            ProverType::Exec
        }

        fn serialize_input(&self, _: &ProgramInput) -> Result<(), BackendError> {
            Ok(())
        }

        fn execute(&self, _: ProgramInput) -> Result<(), BackendError> {
            Ok(())
        }

        fn prove(&self, _: ProgramInput, _: ProofFormat) -> Result<(), BackendError> {
            Ok(())
        }

        fn verify(&self, _: &()) -> Result<(), BackendError> {
            Ok(())
        }

        fn to_proof_bytes(&self, _: (), _: ProofFormat) -> Result<ProverOutput, BackendError> {
            Ok(ProverOutput::Proof(ProofBytes {
                prover_type: self.prover_type(),
                proof: Vec::new(),
            }))
        }
    }

    /// Reads the message of the next connection, and answers it with `response`.
    async fn answer(listener: &TcpListener, response: ProofData<Input>) -> ProofData<Input> {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut message = Vec::new();
        stream.read_to_end(&mut message).await.unwrap();
        let response = serde_json::to_vec(&response).unwrap();
        stream.write_all(&response).await.unwrap();
        serde_json::from_slice(&message).unwrap()
    }

    #[tokio::test]
    async fn a_response_is_only_read_up_to_the_limits() {
        let silence = Duration::from_secs(60);
        for sent in [0, 99, 100] {
            let response = vec![1; sent];
            let read = read_response(response.as_slice(), 100, silence).await;
            assert_eq!(read.unwrap(), response);
        }
        let result = read_response([1; 101].as_slice(), 100, silence).await;
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
        // This one never ends.
        let result = read_response(tokio::io::repeat(1), 100, silence).await;
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);

        let (mut coordinator, prover) = tokio::io::duplex(100);
        coordinator.write_all(b"{").await.unwrap();
        let result = read_response(prover, 100, Duration::from_millis(50)).await;
        assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
    }

    /// Without it, the coordinator can't tell which of the batches with that number was proven.
    #[tokio::test]
    async fn the_generation_of_the_input_is_sent_back_with_the_proof() {
        for timed in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let config = ProverPullConfig {
                proof_coordinator_endpoints: vec![endpoint.parse().unwrap()],
                proving_time_ms: 0,
                timed,
                commit_hash: String::new(),
            };
            let prover = Prover::<_, Input>::new(EmptyProofs, config);

            let (_, submitted) = tokio::join!(prover.poll_endpoints(), async {
                let work = ProofData::input_response(5, Input {}, ProofFormat::Groth16, 7);
                answer(&listener, work).await;
                let submitted = answer(&listener, ProofData::proof_submit_ack(5));
                tokio::time::timeout(Duration::from_secs(60), submitted).await
            });

            let ProofData::ProofSubmit {
                id,
                seal_generation,
                ..
            } = submitted.unwrap()
            else {
                panic!("not a proof");
            };
            assert_eq!((id, seal_generation), (5, 7));
        }
    }
}
