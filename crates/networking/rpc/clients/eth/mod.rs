use std::collections::BTreeMap;

use crate::{
    eth::client::EthConfigResponse,
    mempool::MempoolContent,
    types::{
        block::RpcBlock,
        block_identifier::{BlockIdentifier, BlockIdentifierOrHash},
        receipt::{RpcLog, RpcReceipt},
        transaction::RpcTransaction,
    },
    utils::{RpcRequest, RpcResponse},
};
use bytes::Bytes;
use errors::{EthClientError, RpcRequestError};
use ethrex_common::{
    Address, H256, U256, U512,
    types::{
        AuthorizationTupleEntry, BlobsBundle, Block, GenericTransaction, TxKind,
        block_execution_witness::RpcExecutionWitness,
    },
    utils::decode_hex,
};
use ethrex_rlp::decode::RLPDecode;
use reqwest::{Client, Url};
use serde_json::{Value, json};
use tracing::{debug, trace, warn};

pub mod errors;

#[derive(Debug, Clone)]
pub struct EthClient {
    client: Client,
    pub urls: Vec<Url>,
    pub max_number_of_retries: u64,
    pub backoff_factor: u64,
    pub min_retry_delay: u64,
    pub max_retry_delay: u64,
    pub maximum_allowed_max_fee_per_gas: Option<u64>,
    pub maximum_allowed_max_fee_per_blob_gas: Option<u64>,
}

#[derive(Default, Clone, Debug)]
pub struct Overrides {
    pub from: Option<Address>,
    pub to: Option<TxKind>,
    pub value: Option<U256>,
    pub nonce: Option<u64>,
    pub chain_id: Option<u64>,
    pub gas_limit: Option<u64>,
    pub max_fee_per_gas: Option<U256>,
    pub max_priority_fee_per_gas: Option<U256>,
    pub access_list: Vec<(Address, Vec<H256>)>,
    pub fee_token: Option<Address>,
    pub gas_price_per_blob: Option<U256>,
    pub block: Option<BlockIdentifierOrHash>,
    pub blobs_bundle: Option<BlobsBundle>,
    pub authorization_list: Option<Vec<AuthorizationTupleEntry>>,
    pub wrapper_version: Option<u8>,
}

pub const MAX_NUMBER_OF_RETRIES: u64 = 10;
pub const BACKOFF_FACTOR: u64 = 2;
// Give at least 8 blocks before trying to bump gas.
pub const MIN_RETRY_DELAY: u64 = 96;
pub const MAX_RETRY_DELAY: u64 = 1800;

// 0x08c379a0 == Error(String)
pub const ERROR_FUNCTION_SELECTOR: [u8; 4] = [0x08, 0xc3, 0x79, 0xa0];

/// Builds the call object `eth_estimateGas` is asked about.
///
/// Split out from [`EthClient::estimate_gas`] so the field set can be asserted on: an
/// omitted field is not a smaller question, it is a different one.
pub fn estimate_gas_call_object(transaction: GenericTransaction) -> Result<Value, EthClientError> {
    let to = match transaction.to {
        TxKind::Call(addr) => Some(format!("{addr:#x}")),
        TxKind::Create => None,
    };

    let mut data = json!({
        "to": to,
        "input": format!("0x{:#x}", transaction.input),
        "from": format!("{:#x}", transaction.from),
        "value": format!("{:#x}", transaction.value),

    });

    if !transaction.blob_versioned_hashes.is_empty() {
        let blob_versioned_hashes_str: Vec<_> = transaction
            .blob_versioned_hashes
            .into_iter()
            .map(|hash| format!("{hash:#x}"))
            .collect();

        data.as_object_mut()
            .ok_or_else(|| {
                EthClientError::Custom("Failed to mutate data in estimate_gas".to_owned())
            })?
            .insert(
                "blobVersionedHashes".to_owned(),
                json!(blob_versioned_hashes_str),
            );
    }

    if !transaction.blobs.is_empty() {
        let blobs_str: Vec<_> = transaction
            .blobs
            .into_iter()
            .map(|blob| format!("0x{}", hex::encode(blob)))
            .collect();

        data.as_object_mut()
            .ok_or_else(|| {
                EthClientError::Custom("Failed to mutate data in estimate_gas".to_owned())
            })?
            .insert("blobs".to_owned(), json!(blobs_str));
    }

    // Add the nonce just if present, otherwise the RPC will use the latest nonce
    if let Some(nonce) = transaction.nonce
        && let Value::Object(ref mut map) = data
    {
        map.insert("nonce".to_owned(), json!(format!("{nonce:#x}")));
    }

    // Send the fees the transaction will actually carry. Omitting them leaves the
    // server simulating at a zero gas price, and on an L2 a zero gas price disables
    // the fee configs entirely (`adjust_disabled_l2_fees`), so the estimate comes back
    // without the L1 data fee gas that the submitted transaction is charged — and the
    // transaction then runs out of gas at exactly its estimate.
    //
    // Use only one of gas_price and max_fee_per_gas: some nodes reject a call object
    // carrying both, even when estimating.
    //
    // Send the one that gives a non-zero price. The server computes
    // min(tip + basefee, max_fee_per_gas), so a zero or missing cap means zero whatever
    // the tip is, and gas_price is the better choice then.
    let has_fee_cap = transaction
        .max_fee_per_gas
        .is_some_and(|cap| !cap.is_zero());
    if let Value::Object(ref mut map) = data {
        if !has_fee_cap && !transaction.gas_price.is_zero() {
            map.insert(
                "gasPrice".to_owned(),
                json!(format!("{:#x}", transaction.gas_price)),
            );
        } else {
            if let Some(max_fee_per_gas) = transaction.max_fee_per_gas {
                map.insert(
                    "maxFeePerGas".to_owned(),
                    json!(format!("{max_fee_per_gas:#x}")),
                );
            }
            if let Some(max_priority_fee_per_gas) = transaction.max_priority_fee_per_gas {
                map.insert(
                    "maxPriorityFeePerGas".to_owned(),
                    json!(format!("{max_priority_fee_per_gas:#x}")),
                );
            }
        }

        if let Some(max_fee_per_blob_gas) = transaction.max_fee_per_blob_gas {
            map.insert(
                "maxFeePerBlobGas".to_owned(),
                json!(format!("{max_fee_per_blob_gas:#x}")),
            );
        }
    }

    Ok(data)
}

impl EthClient {
    pub fn new(url: Url) -> Result<EthClient, EthClientError> {
        Self::new_with_config(
            vec![url],
            MAX_NUMBER_OF_RETRIES,
            BACKOFF_FACTOR,
            MIN_RETRY_DELAY,
            MAX_RETRY_DELAY,
            None,
            None,
        )
    }

    pub fn new_with_config(
        urls: Vec<Url>,
        max_number_of_retries: u64,
        backoff_factor: u64,
        min_retry_delay: u64,
        max_retry_delay: u64,
        maximum_allowed_max_fee_per_gas: Option<u64>,
        maximum_allowed_max_fee_per_blob_gas: Option<u64>,
    ) -> Result<Self, EthClientError> {
        Ok(Self {
            client: Client::new(),
            urls,
            max_number_of_retries,
            backoff_factor,
            min_retry_delay,
            max_retry_delay,
            maximum_allowed_max_fee_per_gas,
            maximum_allowed_max_fee_per_blob_gas,
        })
    }

    pub fn new_with_multiple_urls(urls: Vec<Url>) -> Result<EthClient, EthClientError> {
        Self::new_with_config(
            urls,
            MAX_NUMBER_OF_RETRIES,
            BACKOFF_FACTOR,
            MIN_RETRY_DELAY,
            MAX_RETRY_DELAY,
            None,
            None,
        )
    }

    /// Send a request to the RPC. Tries each URL until one succeeds.
    pub async fn send_request(&self, request: RpcRequest) -> Result<RpcResponse, EthClientError> {
        let mut response = Err(EthClientError::FailedAllRPC);

        for url in self.urls.iter() {
            response = self.send_request_to_url(url, &request).await;
            // Some RPC servers don't implement all the endpoints or don't implement them completely/correctly
            // so if the server returns Ok(RpcResponse::Error) we retry with the others
            match &response {
                Ok(RpcResponse::Success(_)) => {
                    debug!(endpoint = %url, "RPC request successful");
                    return response;
                }
                Ok(RpcResponse::Error(err)) => {
                    debug!(endpoint = %url, error = ?err.error, "RPC server returned an error");
                }
                Err(error) => {
                    warn!(endpoint = %url, %error, "Could not request RPC server");
                }
            }
        }

        response
    }

    /// Send a request to **all** RPC URLs.
    ///
    /// Return the first successful response, or the last error if all fail.
    async fn send_request_to_all(
        &self,
        request: RpcRequest,
    ) -> Result<RpcResponse, EthClientError> {
        let mut response = Err(EthClientError::FailedAllRPC);

        for url in self.urls.iter() {
            let maybe_response = self.send_request_to_url(url, &request).await;

            match &maybe_response {
                Ok(RpcResponse::Success(_)) => {
                    debug!(endpoint = %url, "RPC request successful");
                }
                Ok(RpcResponse::Error(err)) => {
                    debug!(endpoint = %url, error = ?err.error, "RPC server returned an error");
                }
                Err(error) => {
                    warn!(endpoint = %url, %error, "Could not request RPC server");
                }
            };

            response = response.or(maybe_response);
        }

        response
    }

    /// Send a request to a specific URL.
    async fn send_request_to_url(
        &self,
        rpc_url: &Url,
        request: &RpcRequest,
    ) -> Result<RpcResponse, EthClientError> {
        let id = uuid::Uuid::new_v4();
        trace!(endpoint = %rpc_url, ?request, %id, "Sending RPC request");

        self.client
            .post(rpc_url.as_str())
            .header("content-type", "application/json")
            .body(serde_json::ser::to_string(&request).map_err(|error| {
                EthClientError::FailedToSerializeRequestBody(format!("{error}: {request:?}"))
            })?)
            .send()
            .await
            .inspect(|_| trace!(endpoint = %rpc_url, %id, "Request finished successfully"))?
            .json::<RpcResponse>()
            .await
            .inspect(|body| trace!(endpoint = %rpc_url, %id, ?body, "Response deserialized successfully"))
            .inspect_err(|err| trace!(endpoint = %rpc_url, %id, %err, "Failed to deserialize response"))
            .map_err(EthClientError::from)
    }

    /// Helper to send a request and parse the response, handling errors uniformly.
    /// Extracts the method name from the request for error reporting.
    pub async fn send_request_parsed<T: serde::de::DeserializeOwned>(
        &self,
        request: RpcRequest,
    ) -> Result<T, EthClientError> {
        let method = request.method.clone();
        match self.send_request(request).await? {
            RpcResponse::Success(result) => serde_json::from_value(result.result)
                .map_err(|e| RpcRequestError::SerdeJSONError { method, source: e })
                .map_err(EthClientError::from),
            RpcResponse::Error(error_response) => Err(RpcRequestError::RPCError {
                method,
                message: error_response.error.message,
                data: error_response.error.data,
            }
            .into()),
        }
    }

    /// Helper to send a request to all URLs and parse the response.
    async fn send_request_to_all_parsed<T: serde::de::DeserializeOwned>(
        &self,
        request: RpcRequest,
    ) -> Result<T, EthClientError> {
        let method = request.method.clone();
        match self.send_request_to_all(request).await? {
            RpcResponse::Success(result) => serde_json::from_value(result.result)
                .map_err(|e| RpcRequestError::SerdeJSONError { method, source: e })
                .map_err(EthClientError::from),
            RpcResponse::Error(error_response) => Err(RpcRequestError::RPCError {
                method,
                message: error_response.error.message,
                data: error_response.error.data,
            }
            .into()),
        }
    }

    pub async fn send_raw_transaction(&self, data: &[u8]) -> Result<H256, EthClientError> {
        let params = Some(vec![json!("0x".to_string() + &hex::encode(data))]);
        let request = RpcRequest::new("eth_sendRawTransaction", params);
        self.send_request_to_all_parsed(request).await
    }

    pub async fn estimate_gas(
        &self,
        transaction: GenericTransaction,
    ) -> Result<u64, EthClientError> {
        let data = estimate_gas_call_object(transaction)?;
        let request = RpcRequest::new("eth_estimateGas", Some(vec![data, json!("latest")]));

        match self.send_request(request).await? {
            RpcResponse::Success(result) => {
                let res = serde_json::from_value::<String>(result.result).map_err(|e| {
                    RpcRequestError::SerdeJSONError {
                        method: "eth_estimateGas".to_string(),
                        source: e,
                    }
                })?;
                let res = res.get(2..).ok_or(RpcRequestError::Custom(
                    "Failed to slice index response in estimate_gas".to_owned(),
                ))?;
                u64::from_str_radix(res, 16)
            }
            .map_err(|e| RpcRequestError::ParseIntError {
                method: "eth_estimateGas".to_string(),
                source: e,
            })
            .map_err(EthClientError::from),
            RpcResponse::Error(error_response) => Err(RpcRequestError::RPCError {
                method: "eth_estimateGas".to_string(),
                message: error_response.error.message,
                data: error_response.error.data,
            }
            .into()),
        }
    }

    pub async fn call(
        &self,
        to: Address,
        calldata: Bytes,
        overrides: Overrides,
    ) -> Result<String, EthClientError> {
        let tx = GenericTransaction {
            to: TxKind::Call(to),
            input: calldata,
            value: overrides.value.unwrap_or_default(),
            from: overrides.from.unwrap_or_default(),
            gas: overrides.gas_limit,
            gas_price: overrides.max_fee_per_gas.unwrap_or_default(),
            ..Default::default()
        };
        let mut tx_json = json!({
            "to": match tx.to {
                TxKind::Call(addr) => format!("{addr:#x}"),
                TxKind::Create => format!("{:#x}", Address::zero()),
            },
            "input": format!("0x{:#x}", tx.input),
            "value": format!("{:#x}", tx.value),
            "from": format!("{:#x}", tx.from),
        });
        if let Some(nonce) = overrides.nonce {
            tx_json["nonce"] = json!(format!("{nonce:#x}"));
        }
        let params = Some(vec![
            tx_json,
            overrides
                .block
                .map(Into::into)
                .unwrap_or(serde_json::Value::String("latest".to_string())),
        ]);

        let request = RpcRequest::new("eth_call", params);
        self.send_request_parsed(request).await
    }

    pub async fn get_max_priority_fee(&self) -> Result<U256, EthClientError> {
        let request = RpcRequest::new("eth_maxPriorityFeePerGas", None);
        self.send_request_parsed(request).await
    }

    pub async fn get_gas_price(&self) -> Result<U256, EthClientError> {
        let request = RpcRequest::new("eth_gasPrice", None);
        self.send_request_parsed(request).await
    }

    /// The node's gas price raised by `bump_percent`. An error if that does not fit in 256
    /// bits.
    pub async fn get_gas_price_with_extra(
        &self,
        bump_percent: u64,
    ) -> Result<U256, EthClientError> {
        let gas_price = self.get_gas_price().await?;

        // In 512 bits, since the product can overflow 256 when the raised price does not.
        let raised =
            U512::from(gas_price) * (U512::from(100) + U512::from(bump_percent)) / U512::from(100);
        U256::try_from(raised).map_err(|_| {
            EthClientError::Custom(format!(
                "gas price {gas_price} raised by {bump_percent}% overflows 256 bits"
            ))
        })
    }

    pub async fn get_nonce(
        &self,
        address: Address,
        block: BlockIdentifier,
    ) -> Result<u64, EthClientError> {
        let params = Some(vec![json!(format!("{address:#x}")), block.into()]);
        let request = RpcRequest::new("eth_getTransactionCount", params);

        match self.send_request(request).await? {
            RpcResponse::Success(result) => u64::from_str_radix(
                serde_json::from_value::<String>(result.result)
                    .map_err(|e| RpcRequestError::SerdeJSONError {
                        method: "eth_getTransactionCount".to_string(),
                        source: e,
                    })?
                    .get(2..)
                    .ok_or(EthClientError::Custom(
                        "Failed to deserialize get_nonce request".to_owned(),
                    ))?,
                16,
            )
            .map_err(|e| RpcRequestError::ParseIntError {
                method: "eth_getTransactionCount".to_string(),
                source: e,
            })
            .map_err(EthClientError::from),
            RpcResponse::Error(error_response) => Err(RpcRequestError::RPCError {
                method: "eth_getTransactionCount".to_string(),
                message: error_response.error.message,
                data: error_response.error.data,
            }
            .into()),
        }
    }

    pub async fn get_block_number(&self) -> Result<u64, EthClientError> {
        let request = RpcRequest::new("eth_blockNumber", None);
        let block_number: U256 = self.send_request_parsed(request).await?;
        u64::try_from(block_number)
            .map_err(|_| EthClientError::Custom("block number overflows u64".to_owned()))
    }

    pub async fn get_block_by_hash(&self, block_hash: H256) -> Result<RpcBlock, EthClientError> {
        let params = Some(vec![json!(block_hash), json!(true)]);
        let request = RpcRequest::new("eth_getBlockByHash", params);
        self.send_request_parsed(request).await
    }

    pub async fn peer_count(&self) -> Result<U256, EthClientError> {
        let request = RpcRequest::new("net_peerCount", Some(vec![]));
        self.send_request_parsed(request).await
    }

    /// Fetches a block from the Ethereum blockchain by its number or the latest/earliest/pending block.
    /// If no `block_number` is provided, get the latest.
    pub async fn get_block_by_number(
        &self,
        block: BlockIdentifier,
        hydrated: bool,
    ) -> Result<RpcBlock, EthClientError> {
        let params = Some(vec![block.into(), json!(hydrated)]);
        let request = RpcRequest::new("eth_getBlockByNumber", params);
        self.send_request_parsed(request).await
    }

    pub async fn get_raw_block(&self, block: BlockIdentifier) -> Result<Block, EthClientError> {
        let request = RpcRequest::new("debug_getRawBlock", Some(vec![block.into()]));

        let encoded_block: Result<String, _> = match self.send_request(request).await? {
            RpcResponse::Success(result) => {
                serde_json::from_value(result.result).map_err(|e| RpcRequestError::SerdeJSONError {
                    method: "debug_getRawBlock".to_string(),
                    source: e,
                })
            }
            RpcResponse::Error(error_response) => Err(RpcRequestError::RPCError {
                method: "debug_getRawBlock".to_string(),
                message: error_response.error.message,
                data: error_response.error.data,
            }),
        };

        let encoded_block = decode_hex(&encoded_block?)
            .map_err(|e| EthClientError::Custom(format!("Failed to decode hex: {e}")))?;

        let block = Block::decode_unfinished(&encoded_block).map_err(|e| {
            RpcRequestError::RLPDecodeError {
                method: "debug_getRawBlock".to_string(),
                message: e.to_string(),
            }
        })?;
        Ok(block.0)
    }

    pub async fn get_logs(
        &self,
        from_block: U256,
        to_block: U256,
        address: Address,
        topics: Vec<H256>,
    ) -> Result<Vec<RpcLog>, EthClientError> {
        let params = Some(vec![serde_json::json!(
            {
                "fromBlock": format!("{:#x}", from_block),
                "toBlock": format!("{:#x}", to_block),
                "address": format!("{:#x}", address),
                "topics": topics.iter().map(|topic| format!("{topic:#x}")).collect::<Vec<_>>()
            }
        )]);
        let request = RpcRequest::new("eth_getLogs", params);
        self.send_request_parsed(request).await
    }

    pub async fn get_transaction_receipt(
        &self,
        tx_hash: H256,
    ) -> Result<Option<RpcReceipt>, EthClientError> {
        let params = Some(vec![json!(format!("{:#x}", tx_hash))]);
        let request = RpcRequest::new("eth_getTransactionReceipt", params);
        self.send_request_parsed(request).await
    }

    pub async fn get_balance(
        &self,
        address: Address,
        block: BlockIdentifier,
    ) -> Result<U256, EthClientError> {
        let params = Some(vec![json!(format!("{:#x}", address)), block.into()]);
        let request = RpcRequest::new("eth_getBalance", params);
        self.send_request_parsed(request).await
    }

    pub async fn get_storage_at(
        &self,
        address: Address,
        slot: U256,
        block: BlockIdentifier,
    ) -> Result<U256, EthClientError> {
        let params = Some(vec![
            json!(format!("{:#x}", address)),
            json!(format!("{:#x}", slot)),
            block.into(),
        ]);
        let request = RpcRequest::new("eth_getStorageAt", params);
        self.send_request_parsed(request).await
    }

    pub async fn get_chain_id(&self) -> Result<U256, EthClientError> {
        let request = RpcRequest::new("eth_chainId", None);
        self.send_request_parsed(request).await
    }

    pub async fn get_eth_config(&self) -> Result<EthConfigResponse, EthClientError> {
        let request = RpcRequest::new("eth_config", None);
        self.send_request_parsed(request).await
    }

    pub async fn get_code(
        &self,
        address: Address,
        block: BlockIdentifier,
    ) -> Result<Bytes, EthClientError> {
        let params = Some(vec![json!(format!("{:#x}", address)), block.into()]);
        let request = RpcRequest::new("eth_getCode", params);

        match self.send_request(request).await? {
            RpcResponse::Success(result) => hex::decode(
                &serde_json::from_value::<String>(result.result)
                    .map(|hex_str| {
                        hex_str
                            .strip_prefix("0x")
                            .map(ToString::to_string)
                            .unwrap_or(hex_str)
                    })
                    .map_err(|e| RpcRequestError::SerdeJSONError {
                        method: "eth_getCode".to_string(),
                        source: e,
                    })
                    .map_err(EthClientError::from)?,
            )
            .map(Into::into)
            .map_err(|e| RpcRequestError::HexError {
                method: "eth_getCode".to_string(),
                source: e,
            })
            .map_err(EthClientError::from),
            RpcResponse::Error(error_response) => Err(RpcRequestError::RPCError {
                method: "eth_getCode".to_string(),
                message: error_response.error.message,
                data: error_response.error.data,
            }
            .into()),
        }
    }

    pub async fn get_transaction_by_hash(
        &self,
        tx_hash: H256,
    ) -> Result<Option<RpcTransaction>, EthClientError> {
        let params = Some(vec![json!(format!("{tx_hash:#x}"))]);
        let request = RpcRequest::new("eth_getTransactionByHash", params);
        self.send_request_parsed(request).await
    }

    /// Fethches the execution witnes for a given block or range of blocks.
    /// WARNNING: This method is only compatible with ethrex and not with other debug_executionWitness implementations.
    pub async fn get_witness(
        &self,
        from: BlockIdentifier,
        to: Option<BlockIdentifier>,
    ) -> Result<RpcExecutionWitness, EthClientError> {
        let params = if let Some(to_block) = to {
            Some(vec![from.into(), to_block.into()])
        } else {
            Some(vec![from.into()])
        };

        let request = RpcRequest::new("debug_executionWitness", params);
        self.send_request_parsed(request).await
    }

    pub async fn tx_pool_content(&self) -> Result<MempoolContent, EthClientError> {
        let request = RpcRequest::new("txpool_content", None);
        self.send_request_parsed(request).await
    }

    pub async fn get_blob_base_fee(&self, block: BlockIdentifier) -> Result<u64, EthClientError> {
        let params = Some(vec![block.into()]);
        let request = RpcRequest::new("eth_blobBaseFee", params);

        match self.send_request(request).await? {
            RpcResponse::Success(result) => Ok(u64::from_str_radix(
                serde_json::from_value::<String>(result.result)
                    .map_err(|e| RpcRequestError::SerdeJSONError {
                        method: "eth_blobBaseFee".to_string(),
                        source: e,
                    })?
                    .trim_start_matches("0x"),
                16,
            )
            .map_err(|e| RpcRequestError::ParseIntError {
                method: "eth_blobBaseFee".to_string(),
                source: e,
            })?),
            RpcResponse::Error(error_response) => Err(RpcRequestError::RPCError {
                method: "eth_blobBaseFee".to_string(),
                message: error_response.error.message,
                data: error_response.error.data,
            }
            .into()),
        }
    }

    /// Smoke test the all the urls by calling eth_blockNumber
    pub async fn test_urls(&self) -> BTreeMap<String, serde_json::Value> {
        let mut map = BTreeMap::new();
        for url in self.urls.iter() {
            let response = match self
                .send_request_to_url(url, &RpcRequest::new("eth_blockNumber", None))
                .await
            {
                Ok(RpcResponse::Success(ok)) => serde_json::to_value(ok).unwrap_or_else(|e| {
                    serde_json::Value::String(format!("Failed to serialize success response: {e}"))
                }),
                Ok(RpcResponse::Error(e)) => serde_json::to_value(e).unwrap_or_else(|e| {
                    serde_json::Value::String(format!("Failed to serialize error response: {e}"))
                }),
                Err(e) => serde_json::Value::String(format!("Request error: {e}")),
            };
            map.insert(url.to_string(), response);
        }
        map
    }
}

#[cfg(test)]
mod gas_price_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::test_utils::spawn_fixed_result_server;

    /// The largest gas price that a 20% raise keeps within 256 bits.
    fn highest_raisable_by_20_percent() -> U256 {
        U256::try_from((U512::from(U256::MAX) * 5 + 4) / 6).unwrap()
    }

    async fn raised(gas_price: U256, bump_percent: u64) -> Result<U256, EthClientError> {
        let url =
            spawn_fixed_result_server(&[("eth_gasPrice", json!(format!("{gas_price:#x}")))]).await;
        EthClient::new(url)
            .unwrap()
            .get_gas_price_with_extra(bump_percent)
            .await
    }

    #[tokio::test]
    async fn a_raised_gas_price_that_fits_in_256_bits_is_exact() {
        let highest = highest_raisable_by_20_percent();
        for (gas_price, bump_percent, expected) in [
            (U256::from(1_000_000_000), 20, U256::from(1_200_000_000)),
            // 1.2 wei, rounded down.
            (U256::one(), 20, U256::one()),
            // Multiplying these by 120 before dividing by 100 takes more than 256 bits.
            (U256::one() << 255, 20, (U256::one() << 255) / 5 * 6 + 3),
            (highest, 20, U256::MAX),
            (U256::MAX, 0, U256::MAX),
            // Nor does the percentage overflow.
            (U256::from(100), u64::MAX, U256::from(u64::MAX) + 100),
        ] {
            assert_eq!(
                raised(gas_price, bump_percent).await.unwrap(),
                expected,
                "{gas_price} + {bump_percent}%"
            );
        }
    }

    #[tokio::test]
    async fn a_raised_gas_price_above_256_bits_is_an_error() {
        let highest = highest_raisable_by_20_percent();
        for (gas_price, bump_percent) in [(highest + 1, 20), (U256::MAX, 20), (U256::MAX, 1)] {
            let result = raised(gas_price, bump_percent).await;
            assert!(
                matches!(&result, Err(EthClientError::Custom(message)) if message.contains("overflows 256 bits")),
                "{gas_price} + {bump_percent}%: {result:?}"
            );
        }
    }
}

#[cfg(test)]
mod estimate_gas_call_object_tests {
    //! The call object `eth_estimateGas` is asked about must carry the fees the
    //! transaction will actually pay.
    //!
    //! Omitting them leaves the server simulating at a zero gas price, and on an L2 a
    //! zero gas price disables the fee configs outright
    //! (`adjust_disabled_l2_fees`), so the estimate comes back with no L1 data fee gas
    //! at all. Since the SDK submits the estimate verbatim, the transaction then runs
    //! out of gas at exactly its own estimate — which is how the L2 fee-token
    //! integration test failed.
    use super::*;

    fn eip1559_tx() -> GenericTransaction {
        GenericTransaction {
            to: TxKind::Create,
            from: Address::repeat_byte(0xaa),
            max_fee_per_gas: Some(U256::from(2_000_000_000u64)),
            max_priority_fee_per_gas: Some(U256::from(1_000_000_000u64)),
            ..Default::default()
        }
    }

    #[test]
    fn carries_the_fees_the_transaction_will_pay() {
        let data = estimate_gas_call_object(eip1559_tx()).expect("call object should build");
        let object = data.as_object().expect("call object is a JSON object");

        assert_eq!(
            object.get("maxFeePerGas").and_then(|v| v.as_str()),
            Some("0x77359400"),
            "maxFeePerGas must be sent, or the server simulates at a zero gas price: {data}"
        );
        assert_eq!(
            object.get("maxPriorityFeePerGas").and_then(|v| v.as_str()),
            Some("0x3b9aca00"),
            "maxPriorityFeePerGas must be sent: {data}"
        );
    }

    /// A legacy transaction carries `gasPrice` instead, and a zero one is left out so a
    /// genuinely fee-less call still reaches the relaxed path.
    #[test]
    fn carries_gas_price_only_when_set() {
        let legacy = GenericTransaction {
            to: TxKind::Create,
            from: Address::repeat_byte(0xaa),
            gas_price: U256::from(7u64),
            ..Default::default()
        };
        let data = estimate_gas_call_object(legacy.clone()).expect("call object should build");
        assert_eq!(
            data.as_object()
                .and_then(|o| o.get("gasPrice"))
                .and_then(|v| v.as_str()),
            Some("0x7"),
        );

        let data = estimate_gas_call_object(GenericTransaction {
            gas_price: U256::zero(),
            ..legacy
        })
        .expect("call object should build");
        assert!(
            data.as_object().expect("object").get("gasPrice").is_none(),
            "a zero gasPrice must be omitted rather than sent as 0x0: {data}"
        );
    }

    /// `build_generic_tx` mirrors the fee cap into `gas_price` for the legacy fallback in
    /// `TryFrom<GenericTransaction>`, so every 1559 transaction reaches the call object
    /// with both fields populated. A node holding to geth's rule rejects a call object
    /// naming both fee modes — "both gasPrice and (maxFeePerGas or maxPriorityFeePerGas)
    /// specified" — even when it is only being asked to estimate, which is how the
    /// committer's estimate started failing against such a node.
    #[test]
    fn never_names_both_fee_modes() {
        let mirrored = GenericTransaction {
            gas_price: U256::from(2_000_000_000u64),
            ..eip1559_tx()
        };
        let data = estimate_gas_call_object(mirrored).expect("call object should build");
        let object = data.as_object().expect("call object is a JSON object");

        assert_eq!(
            object.get("maxFeePerGas").and_then(|v| v.as_str()),
            Some("0x77359400"),
            "the fees the transaction will pay are still sent: {data}"
        );
        // Without this, dropping the tip insert would still pass the asserts above.
        assert_eq!(
            object.get("maxPriorityFeePerGas").and_then(|v| v.as_str()),
            Some("0x3b9aca00"),
            "the tip is half of the price the server resolves: {data}"
        );
        assert!(
            object.get("gasPrice").is_none(),
            "gasPrice must not accompany the 1559 fee fields: {data}"
        );
    }

    /// `estimate_gas` is public, so check every combination, not just the ones
    /// `build_generic_tx` produces.
    #[test]
    fn no_fee_combination_names_both_modes() {
        for cap in [None, Some(0), Some(2_000_000_000)] {
            for tip in [None, Some(0), Some(1_000_000_000)] {
                for gas_price in [U256::zero(), U256::from(7u64)] {
                    let data = estimate_gas_call_object(GenericTransaction {
                        max_fee_per_gas: cap.map(U256::from),
                        max_priority_fee_per_gas: tip.map(U256::from),
                        gas_price,
                        ..eip1559_tx()
                    })
                    .expect("call object should build");
                    let object = data.as_object().expect("call object is a JSON object");

                    let legacy = object.contains_key("gasPrice");
                    let dynamic = object.contains_key("maxFeePerGas")
                        || object.contains_key("maxPriorityFeePerGas");
                    assert!(
                        !(legacy && dynamic),
                        "cap {cap:?}, tip {tip:?}, gas_price {gas_price} named both: {data}"
                    );
                }
            }
        }
    }

    /// A zero cap gives a zero price, so `gas_price` is sent instead.
    #[test]
    fn an_unusable_cap_yields_to_a_usable_gas_price() {
        let zero_cap = GenericTransaction {
            max_fee_per_gas: Some(U256::zero()),
            gas_price: U256::from(7u64),
            ..eip1559_tx()
        };
        let data = estimate_gas_call_object(zero_cap).expect("call object should build");
        let object = data.as_object().expect("call object is a JSON object");

        assert_eq!(
            object.get("gasPrice").and_then(|v| v.as_str()),
            Some("0x7"),
            "the only fee that prices the call must survive: {data}"
        );
        assert!(
            !object.contains_key("maxFeePerGas") && !object.contains_key("maxPriorityFeePerGas"),
            "a zero cap must not accompany gasPrice: {data}"
        );
    }

    /// A tip with no cap gives a zero price too.
    #[test]
    fn a_capless_tip_yields_to_a_usable_gas_price() {
        let capless = GenericTransaction {
            max_fee_per_gas: None,
            gas_price: U256::from(7u64),
            ..eip1559_tx()
        };
        let data = estimate_gas_call_object(capless).expect("call object should build");
        let object = data.as_object().expect("call object is a JSON object");

        assert_eq!(
            object.get("gasPrice").and_then(|v| v.as_str()),
            Some("0x7"),
            "a tip alone cannot lift min(tip + basefee, 0) off zero: {data}"
        );
        assert!(
            !object.contains_key("maxPriorityFeePerGas"),
            "the tip must not accompany gasPrice: {data}"
        );
    }

    /// With no `gas_price` either, send the 1559 fields anyway: there is nothing better,
    /// and `gasPrice` still cannot appear next to them.
    #[test]
    fn an_unusable_cap_is_still_sent_when_nothing_better_exists() {
        let data = estimate_gas_call_object(GenericTransaction {
            max_fee_per_gas: None,
            gas_price: U256::zero(),
            ..eip1559_tx()
        })
        .expect("call object should build");
        let object = data.as_object().expect("call object is a JSON object");

        assert_eq!(
            object.get("maxPriorityFeePerGas").and_then(|v| v.as_str()),
            Some("0x3b9aca00"),
        );
        assert!(!object.contains_key("gasPrice"), "{data}");
    }

    /// Checks the pairing only, not which of the two fields survives, so it holds
    /// whichever way the branch resolves a tip without a cap.
    #[test]
    fn a_tip_alone_never_pairs_with_gas_price() {
        let tip_only = GenericTransaction {
            max_fee_per_gas: None,
            gas_price: U256::from(7u64),
            ..eip1559_tx()
        };
        let data = estimate_gas_call_object(tip_only).expect("call object should build");
        let object = data.as_object().expect("call object is a JSON object");

        assert!(
            !(object.contains_key("gasPrice") && object.contains_key("maxPriorityFeePerGas")),
            "gasPrice and maxPriorityFeePerGas must never both be named: {data}"
        );
        assert!(
            object.contains_key("gasPrice") || object.contains_key("maxPriorityFeePerGas"),
            "naming neither is not the way to avoid naming both: {data}"
        );
    }
}
