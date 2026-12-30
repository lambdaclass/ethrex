use crate::{sequencer::errors::ProofCoordinatorError, utils::parse::hash_to_address};
use ethrex_common::types::TxType;
use ethrex_common::utils::keccak;
use ethrex_common::{Address, Bytes, U256};
use ethrex_l2_common::calldata::Value;
use ethrex_l2_common::utils::get_address_from_secret_key;
use ethrex_l2_rpc::signer::{LocalSigner, Signer};
use ethrex_l2_sdk::calldata::encode_calldata;
use ethrex_l2_sdk::{build_generic_tx, send_tx_bump_gas_exponential_backoff};
use ethrex_rpc::clients::{Overrides, eth::EthClient};
use secp256k1::SecretKey;
use std::time::Duration;
use tokio::{process::Command, time::timeout};
use tracing::{debug, info};

/// Environment variable with the private key for the QPL tool. The tool is given its name, not the
/// key: any user of the system can read the arguments of a process. The `--private_key_env` argument
/// is added by the patch in `tee/contracts`. A tool without it exits with an error.
const QPL_TOOL_PRIVATE_KEY: &str = "QPL_TOOL_PRIVATE_KEY";

/// How long the QPL tool has to upload what is missing on L1.
const QPL_TOOL_TIMEOUT: Duration = Duration::from_secs(600);

pub async fn prepare_quote_prerequisites(
    eth_client: &EthClient,
    rpc_url: &str,
    private_key_str: &str,
    quote: &str,
    qpl_tool_path: &str,
) -> Result<(), ProofCoordinatorError> {
    let chain_id = eth_client
        .get_chain_id()
        .await
        .map_err(ProofCoordinatorError::EthClientError)?;

    let command = qpl_tool_command(qpl_tool_path, chain_id, rpc_url, private_key_str, quote);
    run_qpl_tool(command, private_key_str, QPL_TOOL_TIMEOUT).await
}

fn qpl_tool_command(
    qpl_tool_path: &str,
    chain_id: U256,
    rpc_url: &str,
    private_key: &str,
    quote: &str,
) -> Command {
    let chain_id = chain_id.to_string();
    let mut command = Command::new(qpl_tool_path);
    command
        .args([
            "--chain_id",
            &chain_id,
            "--rpc_url",
            rpc_url,
            "--private_key_env",
            QPL_TOOL_PRIVATE_KEY,
            "--quote_hex",
            quote,
        ])
        .env(QPL_TOOL_PRIVATE_KEY, private_key)
        .env("RPC_URL", rpc_url)
        .env("CHAIN_ID", &chain_id);
    command
}

/// Fails if the tool does. The error has what the tool says about it, without the private key.
async fn run_qpl_tool(
    mut command: Command,
    private_key: &str,
    time_limit: Duration,
) -> Result<(), ProofCoordinatorError> {
    // The tool is killed if the time runs out.
    let output = timeout(time_limit, command.kill_on_drop(true).output())
        .await
        .map_err(|_| ProofCoordinatorError::QplToolTimeout(time_limit))?
        .map_err(ProofCoordinatorError::ComandError)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ProofCoordinatorError::QplToolFailed {
            status: output.status,
            stderr: stderr.trim().replace(private_key, "<private key>"),
        });
    }
    Ok(())
}

const TDX_REGISTER_FUNCTION_SIGNATURE: &str = "register(bytes)";

pub async fn register_tdx_key(
    eth_client: &EthClient,
    private_key: &SecretKey,
    on_chain_proposer_address: Address,
    quote: Bytes,
) -> Result<(), ProofCoordinatorError> {
    debug!("Registering TDX key");

    let calldata_values = vec![Value::Bytes(quote)];

    let calldata = encode_calldata(TDX_REGISTER_FUNCTION_SIGNATURE, &calldata_values)?;

    let gas_price = eth_client.get_gas_price_with_extra(20).await?;

    let tdx_address = get_tdx_address(eth_client, on_chain_proposer_address).await?;
    let verify_tx = build_generic_tx(
        eth_client,
        TxType::EIP1559,
        tdx_address,
        get_address_from_secret_key(&private_key.secret_bytes())
            .map_err(ProofCoordinatorError::InternalError)?,
        calldata.into(),
        Overrides {
            max_fee_per_gas: Some(gas_price),
            max_priority_fee_per_gas: Some(gas_price),
            ..Default::default()
        },
    )
    .await?;

    let signer = Signer::Local(LocalSigner::new(*private_key));

    let verify_tx_hash =
        send_tx_bump_gas_exponential_backoff(eth_client, verify_tx, &signer).await?;

    info!("Registered TDX key with transaction hash {verify_tx_hash:#x}");
    Ok(())
}

async fn get_tdx_address(
    eth_client: &EthClient,
    on_chain_proposer_address: Address,
) -> Result<Address, ProofCoordinatorError> {
    let calldata = keccak("TDX_VERIFIER_ADDRESS()")[..4].to_vec();

    let response = eth_client
        .call(
            on_chain_proposer_address,
            calldata.into(),
            Overrides::default(),
        )
        .await?;
    parse_address(&response)
}

/// Parses the address that a contract returned, which takes a whole word.
fn parse_address(response: &str) -> Result<Address, ProofCoordinatorError> {
    response.parse().map(hash_to_address).map_err(|e| {
        ProofCoordinatorError::InternalError(format!(
            "Failed to convert TDX_VERIFIER_ADDRESS result {response:?} to address: {e}"
        ))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use ethrex_common::H256;

    const KEY: &str = "39725efee3fb28614de3bacaffe4cc4bd8c436257e2c8bb887c4b5c4be45e76d";

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).env(QPL_TOOL_PRIVATE_KEY, KEY);
        command
    }

    #[test]
    fn the_private_key_is_not_an_argument_of_the_qpl_tool() {
        let command = qpl_tool_command(
            "qpl-tool",
            U256::one(),
            "http://localhost:8545",
            KEY,
            "0x01",
        );
        let command = command.as_std();

        let arguments: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert!(!arguments.iter().any(|arg| arg.contains(KEY)));
        assert!(
            arguments
                .windows(2)
                .any(|pair| pair == ["--private_key_env", QPL_TOOL_PRIVATE_KEY])
        );
        let mut variables = command.get_envs();
        assert!(
            variables.any(|variable| {
                variable == (QPL_TOOL_PRIVATE_KEY.as_ref(), Some(KEY.as_ref()))
            })
        );
    }

    #[tokio::test]
    async fn a_failure_of_the_qpl_tool_is_an_error_without_the_private_key() {
        run_qpl_tool(shell("exit 0"), KEY, QPL_TOOL_TIMEOUT)
            .await
            .unwrap();

        let script = format!("echo \"no such chain, key 0x${QPL_TOOL_PRIVATE_KEY}\" >&2; exit 3");
        let error = run_qpl_tool(shell(&script), KEY, QPL_TOOL_TIMEOUT).await;

        let error = error.unwrap_err();
        let ProofCoordinatorError::QplToolFailed { status, .. } = &error else {
            unreachable!("another error: {error}");
        };
        assert_eq!(status.code(), Some(3));
        for message in [error.to_string(), format!("{error:?}")] {
            assert!(message.contains("no such chain"), "{message}");
            assert!(!message.contains(KEY), "{message}");
        }
    }

    #[tokio::test]
    async fn the_qpl_tool_does_not_run_for_ever() {
        let limit = Duration::from_millis(50);
        let result = run_qpl_tool(shell("sleep 600"), KEY, limit).await;
        assert!(matches!(
            result,
            Err(ProofCoordinatorError::QplToolTimeout(_))
        ));
    }

    #[test]
    fn a_response_that_is_not_an_address_is_an_error() {
        let address = Address::repeat_byte(0xab);
        let word = format!("{:#x}", H256::from(address));
        assert_eq!(parse_address(&word).unwrap(), address);

        // Every length, up to more than a word.
        for length in (0..word.len()).chain([word.len() + 1]) {
            let response = format!("{word}0").get(..length).unwrap().to_owned();
            assert!(parse_address(&response).is_err(), "{response}");
        }
        for response in ["not an address, but long enough", "0xé".repeat(30).as_str()] {
            assert!(parse_address(response).is_err(), "{response}");
        }
    }
}
