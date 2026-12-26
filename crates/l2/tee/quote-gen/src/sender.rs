use ethrex_guest_program::input::ProgramInput;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};

use ethrex_common::Bytes;
use ethrex_l2_common::prover::{ProofData, ProverInputData, ProverOutput, ProverType};

const SERVER_URL: &str = "172.17.0.1:3900";
const SERVER_URL_DEV: &str = "localhost:3900";

/// The largest response there can be. The input of a batch can take hundreds of MiB, and up to four
/// times as much in JSON.
const MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// How long the coordinator can go without sending anything. It sends nothing while it registers
/// the quote on L1, for example.
const MAX_SILENCE: Duration = Duration::from_secs(600);

/// Returns the number of the next batch to prove, its seal generation, and its input.
pub async fn get_batch(commit_hash: String) -> Result<(u64, u64, ProgramInput), String> {
    let batch = connect_to_prover_server_wr(&ProofData::<ProverInputData>::input_request(
        commit_hash.clone(),
        ProverType::TDX,
    ))
    .await
    .map_err(|e| format!("Failed to get Response: {e}"))?;
    match batch {
        ProofData::InputResponse {
            id: batch_number,
            input,
            seal_generation,
            ..
        } => match (batch_number, input) {
            (Some(batch_number), Some(input)) => {
                #[cfg(feature = "l2")]
                let input = ProgramInput {
                    blocks: input.blocks,
                    execution_witness: input.execution_witness,
                    elasticity_multiplier: input.elasticity_multiplier,
                    blob_commitment: input.blob_commitment,
                    blob_proof: input.blob_proof,
                    fee_configs: input.fee_configs,
                };
                #[cfg(not(feature = "l2"))]
                let input = ProgramInput {
                    blocks: input.blocks,
                    execution_witness: input.execution_witness,
                };
                Ok((batch_number, seal_generation, input))
            }
            _ => Err("No blocks to prove.".to_owned()),
        },
        ProofData::VersionMismatch => Err(
            "Version mismatch: the next batch to prove was built with a different code version"
                .to_owned(),
        ),
        _ => Err("Expecting ProofData::Response".to_owned()),
    }
}

pub async fn submit_proof(
    batch_number: u64,
    seal_generation: u64,
    proof_bytes: ProverOutput,
) -> Result<u64, String> {
    let submit = ProofData::proof_submit(batch_number, proof_bytes, seal_generation);

    let submit_ack = connect_to_prover_server_wr(&submit)
        .await
        .map_err(|e| format!("Failed to get SubmitAck: {e}"))?;

    match submit_ack {
        ProofData::ProofSubmitACK { id: batch_number } => Ok(batch_number),
        _ => Err("Expecting ProofData::SubmitAck".to_owned()),
    }
}

pub async fn submit_quote(quote: Bytes) -> Result<(), String> {
    let setup = ProofData::prover_setup(ProverType::TDX, quote);

    let setup_ack = connect_to_prover_server_wr(&setup)
        .await
        .map_err(|e| format!("Failed to get ProverSetupAck: {e}"))?;

    match setup_ack {
        ProofData::ProverSetupACK => Ok(()),
        _ => Err("Expecting ProofData::ProverSetupACK".to_owned()),
    }
}

async fn connect_to_prover_server_wr(
    write: &ProofData<ProverInputData>,
) -> Result<ProofData<ProverInputData>, Box<dyn std::error::Error>> {
    let addr = if std::env::var("ETHREX_TDX_DEV_MODE").is_ok() {
        SERVER_URL_DEV
    } else {
        SERVER_URL
    };
    let mut stream = TcpStream::connect(addr).await?;

    stream.write_all(&serde_json::to_vec(&write)?).await?;
    stream.shutdown().await?;

    let mut buffer = Vec::new();
    // One more, to tell a response that ends at the limit from one that goes on.
    let mut stream = stream.take(MAX_RESPONSE_BYTES + 1);
    while timeout(MAX_SILENCE, stream.read_buf(&mut buffer)).await?? > 0 {}
    if stream.limit() == 0 {
        return Err(format!("the response has more than {MAX_RESPONSE_BYTES} bytes").into());
    }

    let response: Result<ProofData<ProverInputData>, _> = serde_json::from_slice(&buffer);
    Ok(response?)
}
