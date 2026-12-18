use std::collections::{BTreeMap, HashMap};

use bytes::Bytes;
use serde_json::{Value, value::RawValue};
use tracing::debug;

use crate::eth::block::run_build;
use crate::response::{HexQuantity, RpcOutput};
use crate::rpc::{RawRpcHandler, RpcApiContext, RpcHandler, TypedRpcHandler};
use crate::types::account_proof::{AccountProof, StorageProof};
use crate::types::block_identifier::{BlockIdentifier, BlockIdentifierOrHash, BlockTag};
use crate::utils::RpcErr;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::types::{AccountState, BlockHeader, BlockNumber};
use ethrex_common::{Address, BigEndianHash, H256, U256, serde_utils};
use ethrex_storage::StateView;
use ethrex_vm::VmDatabase;

/// Fast-path resolver for active Instant Sync (`--syncmode witness`) live head reads.
/// Returns `None` in a single `OnceLock::get()` load under `--syncmode full`/`snap` or once
/// witness sync has handed off to local storage.
///
/// While in stateless witness mode (background Snap Sync active, local mempool block building
/// disabled), both `latest` and `pending` resolve to the verified witness head snapshot, along
/// with explicit queries targeting the exact witness head block number or block hash. Historical
/// selectors below the witness head fall through to local storage.
#[inline]
pub(crate) fn resolve_witness_head_db(
    context: &RpcApiContext,
    block: &BlockIdentifierOrHash,
) -> Option<ethrex_blockchain::witness_sync::WitnessOverlayVmDb> {
    let ws = context.blockchain.active_witness_sync()?;
    let snap = ws.head_snapshot()?;
    let matches = match block {
        BlockIdentifierOrHash::Identifier(BlockIdentifier::Tag(
            BlockTag::Latest | BlockTag::Pending,
        )) => true,
        BlockIdentifierOrHash::Identifier(BlockIdentifier::Number(num)) => {
            *num == snap.block_number()
        }
        BlockIdentifierOrHash::Hash(hash) => *hash == snap.block_hash(),
        _ => false,
    };
    matches.then(|| snap.vm_db())
}

pub struct GetBalanceRequest {
    pub address: Address,
    pub block: BlockIdentifierOrHash,
}

pub struct GetCodeRequest {
    pub address: Address,
    pub block: BlockIdentifierOrHash,
}

pub struct GetStorageAtRequest {
    pub address: Address,
    pub storage_slot: H256,
    pub block: BlockIdentifierOrHash,
}

pub struct GetTransactionCountRequest {
    pub address: Address,
    pub block: BlockIdentifierOrHash,
}

pub struct GetProofRequest {
    pub address: Address,
    pub storage_keys: Vec<H256>,
    /// The form of each requested key that the response echoes, by index.
    pub storage_key_echoes: Vec<String>,
    pub block: BlockIdentifierOrHash,
}

/// Parses an `eth_getProof` storage key into its slot and its echo form.
/// A key with 63 or 64 hex digits echoes as 32 bytes; any other key echoes
/// as a minimal quantity.
fn parse_storage_key(key: &str) -> Result<(H256, String), RpcErr> {
    let invalid = || RpcErr::InvalidParams(format!("invalid storage key: {key}"));
    let digits = key.strip_prefix("0x").ok_or_else(invalid)?;
    if digits.len() > 64 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let value = if digits.is_empty() {
        U256::zero()
    } else {
        U256::from_str_radix(digits, 16).map_err(|_| invalid())?
    };
    let slot = H256::from_uint(&value);
    let echo = if digits.len() >= 63 {
        format!("{slot:#x}")
    } else {
        format!("{value:#x}")
    };
    Ok((slot, echo))
}

/// A missing state root means the node does not keep that state only once it is
/// synced, holds the state of its head, and the block is not above that head;
/// before that, the state may still arrive.
fn state_is_caught_up(context: &RpcApiContext, block_number: u64) -> Result<bool, RpcErr> {
    if !context.blockchain.is_synced() {
        return Ok(false);
    }
    let latest = context.storage.get_latest_block_number()?;
    // A block above the head has not been executed yet, so its state is not
    // pruned: a node that fell behind its consensus client can hold such blocks.
    if block_number > latest {
        return Ok(false);
    }
    match context.storage.get_block_header(latest)? {
        Some(header) => Ok(context.storage.has_state_root(header.state_root)?),
        None => Ok(false),
    }
}

/// Resolves the block a state read is answered from, and a view of its state
/// to read through. A block the node does not know, and a known block whose
/// state it does not hold, are errors: reading on would answer with default
/// values or another block's state, which look like real data. The view pins
/// the state it was checked against, so a commit landing mid-request cannot
/// swap it for newer state.
async fn resolve_state(
    context: &RpcApiContext,
    block: &BlockIdentifierOrHash,
) -> Result<(BlockHeader, StateView), RpcErr> {
    let storage = &context.storage;
    // A hash must resolve to its own header. Going through the block number
    // would return the canonical header at that height for a fork block.
    let header = match block {
        BlockIdentifierOrHash::Hash(hash) => storage.get_block_header_by_hash(*hash)?,
        BlockIdentifierOrHash::Identifier(id) => id.resolve_block_header(storage).await?,
    };
    let Some(header) = header else {
        return Err(block.not_found());
    };
    let Some(state) = storage.state_view(header.state_root)? else {
        if state_is_caught_up(context, header.number)? {
            return Err(RpcErr::PrunedHistoryUnavailable(format!(
                "state for block {:#x} is unavailable",
                header.hash()
            )));
        }
        return Err(RpcErr::Internal(format!(
            "state for block {:#x} is not available yet: the node is syncing",
            header.hash()
        )));
    };
    Ok((header, state))
}

/// Target resolved by [`resolve_state_root`]: keeps the `Arc<BlockHeader>` on `"latest"`
/// (zero header clone, and preserves the exact header/hash if the state root is unavailable)
/// or the resolved [`BlockHeader`] for any other selector.
enum ResolvedStateTarget {
    Latest(std::sync::Arc<BlockHeader>),
    Header(Box<BlockHeader>),
}

impl ResolvedStateTarget {
    fn number(&self) -> BlockNumber {
        match self {
            Self::Latest(h) => h.number,
            Self::Header(h) => h.number,
        }
    }

    fn state_root(&self) -> H256 {
        match self {
            Self::Latest(h) => h.state_root,
            Self::Header(h) => h.state_root,
        }
    }

    fn hash(&self) -> H256 {
        match self {
            Self::Latest(h) => h.hash(),
            Self::Header(h) => h.hash(),
        }
    }
}

/// Resolves the target block for a single-key state read without cloning the full
/// [`BlockHeader`] on the `"latest"` fast path, while preserving the exact resolved
/// header so unavailable-state errors always name the same block.
async fn resolve_state_root(
    context: &RpcApiContext,
    block: &BlockIdentifierOrHash,
) -> Result<ResolvedStateTarget, RpcErr> {
    let storage = &context.storage;
    if matches!(
        block,
        BlockIdentifierOrHash::Identifier(BlockIdentifier::Tag(BlockTag::Latest))
    ) {
        return Ok(ResolvedStateTarget::Latest(
            storage.try_get_latest_block_header()?,
        ));
    }
    let header = match block {
        BlockIdentifierOrHash::Hash(hash) => storage.get_block_header_by_hash(*hash)?,
        BlockIdentifierOrHash::Identifier(id) => id.resolve_block_header(storage).await?,
    };
    let Some(header) = header else {
        return Err(block.not_found());
    };
    Ok(ResolvedStateTarget::Header(Box::new(header)))
}

/// Formats the state-unavailable error matching [`resolve_state`] when a pinned state root
/// is not held by the node, using the exact resolved target header (never re-querying).
fn state_unavailable_err(context: &RpcApiContext, target: &ResolvedStateTarget) -> RpcErr {
    match state_is_caught_up(context, target.number()) {
        Ok(true) => RpcErr::PrunedHistoryUnavailable(format!(
            "state for block {:#x} is unavailable",
            target.hash()
        )),
        Ok(false) => RpcErr::Internal(format!(
            "state for block {:#x} is not available yet: the node is syncing",
            target.hash()
        )),
        Err(err) => err,
    }
}

/// Encodes `code` directly into a JSON string `"0x..."` in a single allocation.
fn encode_hex_json_bytes(bytes: &[u8]) -> Bytes {
    if bytes.is_empty() {
        return Bytes::from_static(b"\"0x\"");
    }
    let hex_len = bytes.len().saturating_mul(2);
    let mut out = vec![0u8; hex_len + 4];
    out[0] = b'"';
    out[1] = b'0';
    out[2] = b'x';
    // Exact length guaranteed: `out[3..3 + hex_len]` has length `bytes.len() * 2`.
    let _ = hex::encode_to_slice(bytes, &mut out[3..3 + hex_len]);
    out[3 + hex_len] = b'"';
    Bytes::from(out)
}

/// Encodes a 32-byte storage value directly into a JSON string `"0x<64 hex>"` on the stack.
fn encode_h256_json_bytes(value: H256) -> Bytes {
    let mut buf = [0u8; 68];
    buf[0] = b'"';
    buf[1] = b'0';
    buf[2] = b'x';
    let _ = hex::encode_to_slice(value.as_bytes(), &mut buf[3..67]);
    buf[67] = b'"';
    Bytes::copy_from_slice(&buf)
}

impl RpcHandler for GetBalanceRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetBalanceRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        // The block parameter is optional and defaults to "latest" (per execution-apis).
        if params.len() != 1 && params.len() != 2 {
            return Err(RpcErr::BadParams("Expected 1 or 2 params".to_owned()));
        };
        Ok(GetBalanceRequest {
            address: serde_json::from_str(params[0].get())?,
            block: params
                .get(1)
                .map(|param| BlockIdentifierOrHash::parse_param(param, 1))
                .transpose()?
                .unwrap_or_default(),
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let balance = self.handle_typed(&context).await?;
        Ok(Value::String(format!("{:#x}", balance.0)))
    }
}

impl TypedRpcHandler for GetBalanceRequest {
    type Output = HexQuantity<U256>;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<HexQuantity<U256>, RpcErr> {
        debug!(
            "Requested balance of account {} at block {}",
            self.address, self.block
        );

        if let Some(witness_db) = resolve_witness_head_db(context, &self.block) {
            let account = witness_db
                .get_account_state(self.address)
                .map_err(|err| RpcErr::Internal(err.to_string()))?;
            let balance = account.map(|acc| acc.balance).unwrap_or_default();
            return Ok(HexQuantity(balance));
        }

        let target = resolve_state_root(context, &self.block).await?;
        let Some(account) = context
            .storage
            .pinned_account_state(target.state_root(), self.address)?
        else {
            return Err(state_unavailable_err(context, &target));
        };
        let balance = account.map(|acc| acc.balance).unwrap_or_default();
        Ok(HexQuantity(balance))
    }
}

impl RpcHandler for GetCodeRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetCodeRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        // The block parameter is optional and defaults to "latest" (per execution-apis).
        if params.len() != 1 && params.len() != 2 {
            return Err(RpcErr::BadParams("Expected 1 or 2 params".to_owned()));
        };
        Ok(GetCodeRequest {
            address: serde_json::from_str(params[0].get())?,
            block: params
                .get(1)
                .map(|param| BlockIdentifierOrHash::parse_param(param, 1))
                .transpose()?
                .unwrap_or_default(),
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_typed(&context).await.map(Value::String)
    }
}

impl TypedRpcHandler for GetCodeRequest {
    type Output = String;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<String, RpcErr> {
        debug!(
            "Requested code of account {} at block {}",
            self.address, self.block
        );

        if let Some(witness_db) = resolve_witness_head_db(context, &self.block) {
            let account = witness_db
                .get_account_state(self.address)
                .map_err(|err| RpcErr::Internal(err.to_string()))?;
            let code = match account {
                Some(account) if account.code_hash != *EMPTY_KECCAK_HASH => witness_db
                    .get_account_code(account.code_hash)
                    .map_err(|err| RpcErr::Internal(err.to_string()))?
                    .code_bytes(),
                _ => Default::default(),
            };
            return Ok(format!("0x{}", hex::encode(&code)));
        }

        let target = resolve_state_root(context, &self.block).await?;
        let Some(account) = context
            .storage
            .pinned_account_state(target.state_root(), self.address)?
        else {
            return Err(state_unavailable_err(context, &target));
        };
        let code = match account {
            Some(account) if account.code_hash != *EMPTY_KECCAK_HASH => context
                .storage
                .get_account_code(account.code_hash)?
                .map(|c| c.code_bytes())
                .unwrap_or_default(),
            _ => Default::default(),
        };

        Ok(format!("0x{}", hex::encode(&code)))
    }
}

impl RawRpcHandler for GetCodeRequest {
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        debug!(
            "Requested code of account {} at block {}",
            self.address, self.block
        );

        if let Some(witness_db) = resolve_witness_head_db(context, &self.block) {
            let account = witness_db
                .get_account_state(self.address)
                .map_err(|err| RpcErr::Internal(err.to_string()))?;
            let encoded = match account {
                Some(account) if account.code_hash != *EMPTY_KECCAK_HASH => {
                    let code = witness_db
                        .get_account_code(account.code_hash)
                        .map_err(|err| RpcErr::Internal(err.to_string()))?;
                    encode_hex_json_bytes(&code.code_bytes())
                }
                _ => Bytes::from_static(b"\"0x\""),
            };
            return Ok(RpcOutput::Raw(encoded));
        }

        let target = resolve_state_root(context, &self.block).await?;
        let Some(account) = context
            .storage
            .pinned_account_state(target.state_root(), self.address)?
        else {
            return Err(state_unavailable_err(context, &target));
        };
        let encoded = match account {
            Some(account) if account.code_hash != *EMPTY_KECCAK_HASH => {
                match context.storage.get_account_code(account.code_hash)? {
                    Some(code) => encode_hex_json_bytes(&code.code_bytes()),
                    None => Bytes::from_static(b"\"0x\""),
                }
            }
            _ => Bytes::from_static(b"\"0x\""),
        };
        Ok(RpcOutput::Raw(encoded))
    }
}

impl RpcHandler for GetStorageAtRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetStorageAtRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        // The block parameter is optional and defaults to "latest" (per execution-apis).
        if params.len() != 2 && params.len() != 3 {
            return Err(RpcErr::BadParams("Expected 2 or 3 params".to_owned()));
        };
        let storage_slot_u256 = serde_utils::u256::deser_hex_or_dec_str(&*params[1])?;
        Ok(GetStorageAtRequest {
            address: serde_json::from_str(params[0].get())?,
            storage_slot: H256::from_uint(&storage_slot_u256),
            block: params
                .get(2)
                .map(|param| BlockIdentifierOrHash::parse_param(param, 2))
                .transpose()?
                .unwrap_or_default(),
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_typed(&context).await.map(Value::String)
    }
}

impl TypedRpcHandler for GetStorageAtRequest {
    type Output = String;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<String, RpcErr> {
        debug!(
            "Requested storage slot {} of account {} at block {}",
            self.storage_slot, self.address, self.block
        );

        if let Some(witness_db) = resolve_witness_head_db(context, &self.block) {
            let slot = witness_db
                .get_storage_slot(self.address, self.storage_slot)
                .map_err(|err| RpcErr::Internal(err.to_string()))?;
            let storage_value = H256::from_uint(&slot.unwrap_or_default());
            return Ok(format!("{storage_value:#x}"));
        }

        let target = resolve_state_root(context, &self.block).await?;
        let Some(slot) = context.storage.pinned_storage_at(
            target.state_root(),
            self.address,
            self.storage_slot,
        )?
        else {
            return Err(state_unavailable_err(context, &target));
        };
        let storage_value = H256::from_uint(&slot.unwrap_or_default());
        Ok(format!("{storage_value:#x}"))
    }
}

impl RawRpcHandler for GetStorageAtRequest {
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        debug!(
            "Requested storage slot {} of account {} at block {}",
            self.storage_slot, self.address, self.block
        );

        if let Some(witness_db) = resolve_witness_head_db(context, &self.block) {
            let slot = witness_db
                .get_storage_slot(self.address, self.storage_slot)
                .map_err(|err| RpcErr::Internal(err.to_string()))?;
            let storage_value = H256::from_uint(&slot.unwrap_or_default());
            return Ok(RpcOutput::Raw(encode_h256_json_bytes(storage_value)));
        }

        let target = resolve_state_root(context, &self.block).await?;
        let Some(slot) = context.storage.pinned_storage_at(
            target.state_root(),
            self.address,
            self.storage_slot,
        )?
        else {
            return Err(state_unavailable_err(context, &target));
        };
        let storage_value = H256::from_uint(&slot.unwrap_or_default());
        Ok(RpcOutput::Raw(encode_h256_json_bytes(storage_value)))
    }
}

impl RpcHandler for GetTransactionCountRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<GetTransactionCountRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        // The block parameter is optional and defaults to "latest" (per execution-apis).
        if params.len() != 1 && params.len() != 2 {
            return Err(RpcErr::BadParams("Expected 1 or 2 params".to_owned()));
        };
        Ok(GetTransactionCountRequest {
            address: serde_json::from_str(params[0].get())?,
            block: params
                .get(1)
                .map(|param| BlockIdentifierOrHash::parse_param(param, 1))
                .transpose()?
                .unwrap_or_default(),
        })
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let nonce = self.handle_typed(&context).await?;
        Ok(Value::String(format!("0x{:x}", nonce.0)))
    }
}

impl TypedRpcHandler for GetTransactionCountRequest {
    type Output = HexQuantity;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<HexQuantity, RpcErr> {
        debug!(
            "Requested nonce of account {} at block {}",
            self.address, self.block
        );

        // Resolve the nonce for the requested block first. Under active witness mode, return the
        // verified witness nonce directly (do NOT mix with the local mempool, which tracks local
        // storage while Snap Sync is still in progress).
        if let Some(witness_db) = resolve_witness_head_db(context, &self.block) {
            let nonce = witness_db
                .get_account_state(self.address)
                .map_err(|err| RpcErr::Internal(err.to_string()))?
                .map(|acc| acc.nonce)
                .unwrap_or_default();
            return Ok(HexQuantity(nonce));
        }

        let target = resolve_state_root(context, &self.block).await?;
        let Some(account) = context
            .storage
            .pinned_account_state(target.state_root(), self.address)?
        else {
            return Err(state_unavailable_err(context, &target));
        };
        let account_nonce = account.map(|acc| acc.nonce).unwrap_or_default();

        // For `Pending`, the mempool may advance the nonce past the on-chain
        // value, but it must never report a value below it. Stale txs left in
        // the pool can otherwise yield a pending nonce lower than `latest`.
        let nonce = if self.block == BlockTag::Pending {
            match context.blockchain.mempool.get_nonce(&self.address)? {
                Some(mempool_nonce) => mempool_nonce.max(account_nonce),
                None => account_nonce,
            }
        } else {
            account_nonce
        };
        Ok(HexQuantity(nonce))
    }
}

/// Maximum number of storage keys accepted in a single `eth_getProof` call, the same
/// bound `eth_getStorageValues` puts on its slots. Every key costs a storage-trie
/// walk and a multi-kilobyte proof in the response, and a key can be as short as
/// `"0x"`, so without a cap one request body could ask for hundreds of thousands
/// of proofs and have them all held in memory at once.
pub(crate) const MAX_PROOF_STORAGE_KEYS: usize = 1024;

/// The storage keys an `eth_getProof` request asks for, 0 for any other method or
/// for keys that do not parse (the call itself then fails). Batches use it to hold
/// all their proofs to [`MAX_PROOF_STORAGE_KEYS`] together, not just each call.
pub(crate) fn proof_storage_key_count(req: &crate::utils::RpcRequest) -> usize {
    if req.method != "eth_getProof" {
        return 0;
    }
    req.params
        .as_deref()
        .and_then(|params| params.get(1))
        .and_then(|keys| serde_json::from_str::<Vec<serde::de::IgnoredAny>>(keys.get()).ok())
        .map_or(0, |keys| keys.len())
}

impl RpcHandler for GetProofRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        // The block parameter is optional and defaults to "latest" (per execution-apis).
        if params.len() != 2 && params.len() != 3 {
            return Err(RpcErr::BadParams("Expected 2 or 3 params".to_owned()));
        };
        let raw_keys: Vec<String> = serde_json::from_str(params[1].get())
            .map_err(|error| RpcErr::InvalidParams(format!("invalid storage keys: {error}")))?;
        if raw_keys.len() > MAX_PROOF_STORAGE_KEYS {
            return Err(RpcErr::LimitExceeded(format!(
                "too many storage keys (max {MAX_PROOF_STORAGE_KEYS})"
            )));
        }
        let (storage_keys, storage_key_echoes) = raw_keys
            .iter()
            .map(|key| parse_storage_key(key))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .unzip();
        Ok(GetProofRequest {
            address: serde_json::from_str(params[0].get())?,
            storage_keys,
            storage_key_echoes,
            block: params
                .get(2)
                .map(|param| BlockIdentifierOrHash::parse_param(param, 2))
                .transpose()?
                .unwrap_or_default(),
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.prove(&context, |account_proof| {
            serde_json::to_value(account_proof).map_err(|error| RpcErr::Internal(error.to_string()))
        })
        .await
    }
}

impl RawRpcHandler for GetProofRequest {
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        self.prove(context, RpcOutput::serialize).await
    }
}

impl GetProofRequest {
    /// The requested proofs, handed to `finish`. The trie walks, one per storage key and
    /// one for the account, each node of which may be a database read, run with `finish`
    /// on a blocking thread once a build permit is free, never on the async workers.
    async fn prove<T: Send + 'static>(
        &self,
        context: &RpcApiContext,
        finish: fn(&AccountProof) -> Result<T, RpcErr>,
    ) -> Result<T, RpcErr> {
        debug!(
            "Requested proof for account {} at block {} with storage keys: {:?}",
            self.address, self.block, self.storage_keys
        );
        let (header, _) = resolve_state(context, &self.block).await?;
        let storage = context.storage.clone();
        let address = self.address;
        let storage_keys = self.storage_keys.clone();
        let storage_key_echoes = self.storage_key_echoes.clone();
        run_build(context, false, move || {
            let Some(account_proof) =
                storage.get_account_proof_sync(header.state_root, address, &storage_keys)?
            else {
                return Err(RpcErr::Internal("Could not get account proof".to_owned()));
            };
            let storage_proof = account_proof
                .storage_proof
                .into_iter()
                .zip(storage_key_echoes)
                .map(|(slot_proof, key)| StorageProof {
                    key,
                    value: slot_proof.value,
                    proof: slot_proof.proof,
                })
                .collect();
            // The spec reports zero hashes for an absent account.
            let account = account_proof.account.unwrap_or(AccountState {
                nonce: 0,
                balance: U256::zero(),
                code_hash: H256::zero(),
                storage_root: H256::zero(),
            });
            finish(&AccountProof {
                account_proof: account_proof.proof,
                address,
                balance: account.balance,
                code_hash: account.code_hash,
                nonce: account.nonce,
                storage_hash: account.storage_root,
                storage_proof,
            })
        })
        .await
    }
}

/// Maximum number of storage slots that can be requested across all accounts in a
/// single `eth_getStorageValues` call (matches go-ethereum's limit).
const MAX_STORAGE_VALUES_SLOTS: usize = 1024;

pub struct GetStorageValuesRequest {
    pub requests: HashMap<Address, Vec<H256>>,
    pub block: BlockIdentifierOrHash,
}

/// Parses a storage slot as the spec's `bytesMax32`: `0x` and at most 64 hex
/// digits, where `0x` alone is slot 0.
fn parse_storage_slot(slot: &str) -> Result<H256, RpcErr> {
    let invalid =
        || RpcErr::InvalidParams("storage slot must be 0x and at most 64 hex digits".to_owned());
    let digits = slot.strip_prefix("0x").ok_or_else(invalid)?;
    if digits.len() > 64 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    if digits.is_empty() {
        return Ok(H256::zero());
    }
    let slot = U256::from_str_radix(digits, 16).map_err(|_| invalid())?;
    Ok(H256::from_uint(&slot))
}

impl RpcHandler for GetStorageValuesRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        // The block parameter is optional and defaults to "latest" (per execution-apis).
        if params.len() != 1 && params.len() != 2 {
            return Err(RpcErr::BadParams("Expected 1 or 2 params".to_owned()));
        };
        // params[0] is an object mapping address -> array of storage slots. A
        // BTreeMap reads it in a fixed order, so when two keys spell the same
        // address the same one wins on every call.
        let raw: BTreeMap<String, Vec<String>> = serde_json::from_str(params[0].get())?;
        let mut requests = HashMap::with_capacity(raw.len());
        let mut total_slots = 0usize;
        for (address, slots) in raw {
            total_slots += slots.len();
            if total_slots > MAX_STORAGE_VALUES_SLOTS {
                return Err(RpcErr::LimitExceeded(format!(
                    "too many slots (max {MAX_STORAGE_VALUES_SLOTS})"
                )));
            }
            let address: Address = serde_json::from_value(Value::String(address))?;
            let slots = slots
                .iter()
                .map(|slot| parse_storage_slot(slot))
                .collect::<Result<_, _>>()?;
            requests.insert(address, slots);
        }
        if total_slots == 0 {
            return Err(RpcErr::InvalidParams("empty request".to_owned()));
        }
        Ok(GetStorageValuesRequest {
            requests,
            block: params
                .get(1)
                .map(|param| BlockIdentifierOrHash::parse_param(param, 1))
                .transpose()?
                .unwrap_or_default(),
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let result = self.handle_typed(&context).await?;
        serde_json::to_value(result).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl TypedRpcHandler for GetStorageValuesRequest {
    /// Keyed by address in sorted order, the order a `Value` object writes its keys in.
    type Output = BTreeMap<String, Vec<String>>;

    async fn handle_typed(
        &self,
        context: &RpcApiContext,
    ) -> Result<BTreeMap<String, Vec<String>>, RpcErr> {
        debug!(
            "Requested storage values for {} accounts at block {}",
            self.requests.len(),
            self.block
        );
        // Resolve the block once and read every slot through one view of its state.
        // Going through the block number for each slot could read two blocks' states
        // if the chain reorged mid-request, read the canonical block instead of the
        // one a hash names, and answer zeros for a block above the head or whose
        // state is not held.
        let (_, state) = resolve_state(context, &self.block).await?;
        let mut result = BTreeMap::new();
        for (address, slots) in &self.requests {
            let mut values = Vec::with_capacity(slots.len());
            for slot in slots {
                let value = state.storage_at(*address, *slot)?.unwrap_or_default();
                values.push(format!("{:#x}", H256::from_uint(&value)));
            }
            result.insert(format!("{address:#x}"), values);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{TestContext, raw_params};
    use serde_json::json;

    #[test]
    fn test_get_storage_at_request_parse_hex_slot() {
        let params = Some(vec![
            json!("0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
            // Storage slot can be provided as hex string
            json!("0x1"),
            json!("latest"),
        ]);
        let request = GetStorageAtRequest::parse(&raw_params(&params)).unwrap();

        let expected_address = "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
            .parse()
            .unwrap();
        assert_eq!(request.address, expected_address);
        assert_eq!(request.storage_slot, H256::from_uint(&U256::from(1u64)));
        assert_eq!(request.block, BlockTag::Latest);
    }

    #[test]
    fn test_get_storage_at_request_parse_number_slot() {
        let params = Some(vec![
            json!("0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
            // Storage slot can be provided as number
            json!("1"),
            json!("latest"),
        ]);
        let request = GetStorageAtRequest::parse(&raw_params(&params)).unwrap();

        let expected_address = "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
            .parse()
            .unwrap();
        assert_eq!(request.address, expected_address);
        assert_eq!(request.storage_slot, H256::from_uint(&U256::from(1u64)));
        assert_eq!(request.block, BlockTag::Latest);
    }

    #[test]
    fn test_state_methods_default_block_to_latest_when_omitted() {
        // Per execution-apis the Block parameter is optional and defaults to
        // "latest". Each state method must parse a request with the block omitted
        // and resolve it to the latest tag.
        let addr = json!("0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
        assert_eq!(
            GetBalanceRequest::parse(&raw_params(&Some(vec![addr.clone()])))
                .unwrap()
                .block,
            BlockTag::Latest
        );
        assert_eq!(
            GetCodeRequest::parse(&raw_params(&Some(vec![addr.clone()])))
                .unwrap()
                .block,
            BlockTag::Latest
        );
        assert_eq!(
            GetTransactionCountRequest::parse(&raw_params(&Some(vec![addr.clone()])))
                .unwrap()
                .block,
            BlockTag::Latest
        );
        assert_eq!(
            GetStorageAtRequest::parse(&raw_params(&Some(vec![addr.clone(), json!("0x0")])))
                .unwrap()
                .block,
            BlockTag::Latest
        );
        assert_eq!(
            GetProofRequest::parse(&raw_params(&Some(vec![addr, json!([])])))
                .unwrap()
                .block,
            BlockTag::Latest
        );
    }

    #[test]
    fn test_get_storage_values_request_parse_defaults_to_latest() {
        let params = Some(vec![json!({
            "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef": ["0x1"]
        })]);
        let request = GetStorageValuesRequest::parse(&raw_params(&params)).unwrap();
        assert_eq!(request.block, BlockTag::Latest);
        let addr: Address = "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
            .parse()
            .unwrap();
        assert_eq!(
            request.requests.get(&addr).unwrap(),
            &vec![H256::from_uint(&U256::from(1u64))]
        );
    }

    #[test]
    fn test_get_storage_values_request_rejects_empty() {
        for requests in [
            json!({}),
            json!({"0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef": []}),
        ] {
            assert!(matches!(
                GetStorageValuesRequest::parse(&raw_params(&Some(vec![requests]))),
                Err(RpcErr::InvalidParams(ref msg)) if msg == "empty request"
            ));
        }
    }

    #[test]
    fn test_get_storage_values_request_slot_format() {
        let parse = |slot: &str| {
            GetStorageValuesRequest::parse(&raw_params(&Some(vec![json!({
                "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef": [slot]
            })])))
        };
        let addr: Address = "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
            .parse()
            .unwrap();
        for (slot, expected) in [
            ("0x", U256::zero()),
            ("0x10", U256::from(16u64)),
            (
                "0x0100000000000000000000000000000000000000000000000000000000000000",
                U256::one() << 248,
            ),
        ] {
            let request = parse(slot).unwrap();
            assert_eq!(
                request.requests.get(&addr).unwrap(),
                &vec![H256::from_uint(&expected)],
                "{slot}"
            );
        }
        // Without 0x, `10` would read slot 16 where eth_getStorageAt reads slot 10.
        let too_long = format!("0x{}", "0".repeat(65));
        for slot in ["10", "0xzz", too_long.as_str()] {
            assert!(
                matches!(parse(slot), Err(RpcErr::InvalidParams(_))),
                "{slot} must be rejected"
            );
        }
    }

    #[test]
    fn test_get_storage_values_request_accepts_the_cap() {
        let slots: Vec<_> = (0..MAX_STORAGE_VALUES_SLOTS)
            .map(|slot| format!("{slot:#x}"))
            .collect();
        let params = Some(vec![json!({
            "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef": slots
        })]);
        assert!(GetStorageValuesRequest::parse(&raw_params(&params)).is_ok());
    }

    #[test]
    fn test_get_storage_values_request_rejects_single_account_over_cap() {
        let slots: Vec<_> = (0..=MAX_STORAGE_VALUES_SLOTS)
            .map(|slot| format!("{slot:#x}"))
            .collect();
        let params = Some(vec![json!({
            "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef": slots
        })]);

        assert!(matches!(
            GetStorageValuesRequest::parse(&raw_params(&params)),
            Err(RpcErr::LimitExceeded(ref msg)) if msg.contains("too many slots")
        ));
    }

    #[test]
    fn test_get_storage_values_request_rejects_multi_account_over_cap() {
        let first_slots: Vec<_> = (0..600).map(|slot| format!("{slot:#x}")).collect();
        let second_slots: Vec<_> = (600..1200).map(|slot| format!("{slot:#x}")).collect();
        let params = Some(vec![json!({
            "0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef": first_slots,
            "0xfeedfeedfeedfeedfeedfeedfeedfeedfeedfeed": second_slots,
        })]);

        assert!(matches!(
            GetStorageValuesRequest::parse(&raw_params(&params)),
            Err(RpcErr::LimitExceeded(ref msg)) if msg.contains("too many slots")
        ));
    }

    /// Values come from the requested block's state, keyed by the lowercase
    /// address, with zeros for an absent account or slot. A block the node does
    /// not have is an error rather than zeros.
    #[tokio::test]
    async fn test_get_storage_values_handle() {
        use crate::test_utils::{TEST_GENESIS, default_context_with_storage};
        use crate::types::block_identifier::BlockIdentifier;
        use ethrex_common::types::{Genesis, GenesisAccount};
        use ethrex_storage::{EngineType, Store};

        let contract = Address::from_low_u64_be(0xabcd);
        let mut genesis: Genesis = serde_json::from_str(TEST_GENESIS).unwrap();
        genesis.alloc.insert(
            contract,
            GenesisAccount {
                code: Default::default(),
                storage: [(U256::from(1u64), U256::from(0x33u64))].into(),
                balance: U256::zero(),
                nonce: 1,
            },
        );
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let context = default_context_with_storage(store).await;
        let genesis_hash = context.storage.get_block_header(0).unwrap().unwrap().hash();

        let absent = Address::from_low_u64_be(0xdead);
        let requests: HashMap<Address, Vec<H256>> = [
            (
                contract,
                vec![H256::from_low_u64_be(1), H256::from_low_u64_be(2)],
            ),
            (absent, vec![H256::from_low_u64_be(1)]),
        ]
        .into();
        let word = |value: u64| format!("{:#x}", H256::from_low_u64_be(value));
        let expected = json!({
            format!("{contract:#x}"): [word(0x33), word(0)],
            format!("{absent:#x}"): [word(0)],
        });
        for block in [
            BlockIdentifierOrHash::default(),
            BlockIdentifierOrHash::Hash(genesis_hash),
        ] {
            let result = GetStorageValuesRequest {
                requests: requests.clone(),
                block,
            }
            .handle(context.clone())
            .await
            .unwrap();
            assert_eq!(result, expected);
        }

        let above_head = GetStorageValuesRequest {
            requests,
            block: BlockIdentifierOrHash::Identifier(BlockIdentifier::Number(5)),
        }
        .handle(context.clone())
        .await;
        assert!(matches!(above_head, Err(RpcErr::ResourceNotFound(_))));
    }

    /// Builds an in-memory store whose genesis pre-sets `address`'s nonce, and a
    /// context over it. Mirrors `setup_store` but lets the test fix the on-chain
    /// nonce without executing blocks.
    async fn context_with_account_nonce(address: Address, nonce: u64) -> TestContext {
        use crate::test_utils::{TEST_GENESIS, default_context_with_storage};
        use ethrex_common::types::{Genesis, GenesisAccount};
        use ethrex_storage::{EngineType, Store};

        let mut genesis: Genesis = serde_json::from_str(TEST_GENESIS).unwrap();
        genesis.alloc.insert(
            address,
            GenesisAccount {
                code: Default::default(),
                storage: Default::default(),
                balance: U256::from(10u64).pow(U256::from(20u64)),
                nonce,
            },
        );
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        default_context_with_storage(store).await
    }

    fn nonce_request(address: Address, tag: BlockTag) -> GetTransactionCountRequest {
        use crate::types::block_identifier::BlockIdentifier;
        GetTransactionCountRequest {
            address,
            block: BlockIdentifierOrHash::Identifier(BlockIdentifier::Tag(tag)),
        }
    }

    fn stale_mempool_tx(address: Address, nonce: u64, context: &RpcApiContext) {
        use ethrex_common::types::{LegacyTransaction, MempoolTransaction, Transaction, TxKind};
        let tx = Transaction::LegacyTransaction(LegacyTransaction {
            nonce,
            gas: 21000,
            to: TxKind::Create,
            ..Default::default()
        });
        context
            .blockchain
            .mempool
            .add_transaction(
                H256::random(),
                address,
                MempoolTransaction::new(tx, address),
                None,
                None,
            )
            .unwrap();
    }

    /// Regression: a stale tx left in the pool with a nonce below the account's
    /// on-chain nonce must not make `pending` report a value lower than `latest`.
    #[tokio::test]
    async fn pending_nonce_is_clamped_to_latest() {
        let address = Address::from_low_u64_be(0xabcd);
        let context = context_with_account_nonce(address, 0x59).await;
        stale_mempool_tx(address, 0x50, &context);

        let latest = nonce_request(address, BlockTag::Latest)
            .handle(context.clone())
            .await
            .unwrap();
        let pending = nonce_request(address, BlockTag::Pending)
            .handle(context.clone())
            .await
            .unwrap();

        assert_eq!(latest, json!("0x59"));
        assert_eq!(pending, json!("0x59"));
    }

    /// A pending tx above the on-chain nonce still advances `pending`.
    #[tokio::test]
    async fn pending_nonce_advances_past_latest() {
        let address = Address::from_low_u64_be(0xabcd);
        let context = context_with_account_nonce(address, 0x59).await;
        // Highest pending nonce is 0x59, so the next usable nonce is 0x5a.
        stale_mempool_tx(address, 0x59, &context);

        let pending = nonce_request(address, BlockTag::Pending)
            .handle(context.clone())
            .await
            .unwrap();

        assert_eq!(pending, json!("0x5a"));
    }

    fn proof_params(keys: Value) -> Option<Vec<Box<RawValue>>> {
        raw_params(&Some(vec![
            json!("0xdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
            keys,
            json!("latest"),
        ]))
    }

    fn proof_request(
        address: Address,
        keys: &[&str],
        block: BlockIdentifierOrHash,
    ) -> GetProofRequest {
        let (storage_keys, storage_key_echoes) = keys
            .iter()
            .map(|key| parse_storage_key(key).unwrap())
            .unzip();
        GetProofRequest {
            address,
            storage_keys,
            storage_key_echoes,
            block,
        }
    }

    fn latest() -> BlockIdentifierOrHash {
        use crate::types::block_identifier::BlockIdentifier;
        BlockIdentifierOrHash::Identifier(BlockIdentifier::Tag(BlockTag::Latest))
    }

    #[test]
    fn get_proof_parse_echoes_storage_keys() {
        let key_64 = "0x00000000000000000000000000000000000000000000000000000000000000AB";
        let key_63 = "0x0000000000000000000000000000000000000000000000000000000000000ab";
        let key_62 = "0x00000000000000000000000000000000000000000000000000000000000ab";
        let request = GetProofRequest::parse(&proof_params(json!([
            key_64, key_63, key_62, "0x", "0x0001", key_64
        ])))
        .unwrap();

        let slot_ab = H256::from_low_u64_be(0xab);
        assert_eq!(
            request.storage_keys,
            vec![
                slot_ab,
                slot_ab,
                slot_ab,
                H256::zero(),
                H256::from_low_u64_be(1),
                slot_ab
            ]
        );
        let padded_ab = format!("{slot_ab:#x}");
        assert_eq!(
            request.storage_key_echoes,
            vec![
                padded_ab.clone(),
                padded_ab.clone(),
                "0xab".to_string(),
                "0x0".to_string(),
                "0x1".to_string(),
                padded_ab
            ]
        );
    }

    #[test]
    fn get_proof_parse_accepts_the_storage_key_cap() {
        let keys = vec!["0x"; MAX_PROOF_STORAGE_KEYS];
        let request = GetProofRequest::parse(&proof_params(json!(keys))).unwrap();
        assert_eq!(request.storage_keys.len(), MAX_PROOF_STORAGE_KEYS);
    }

    #[test]
    fn get_proof_parse_rejects_more_storage_keys_than_the_cap() {
        // `"0x"` is a valid key, so a request body this size could otherwise
        // carry hundreds of thousands of them.
        let keys = vec!["0x"; MAX_PROOF_STORAGE_KEYS + 1];
        assert!(matches!(
            GetProofRequest::parse(&proof_params(json!(keys))),
            Err(RpcErr::LimitExceeded(ref msg)) if msg.contains("too many storage keys")
        ));
    }

    #[test]
    fn get_proof_parse_rejects_invalid_storage_keys() {
        let key_66 = format!("0x{}", "0".repeat(66));
        for keys in [
            json!(["0xzz"]),
            json!([key_66]),
            json!(["01"]),
            json!([1]),
            json!("0x1"),
        ] {
            let err = GetProofRequest::parse(&proof_params(keys.clone())).err();
            assert!(
                matches!(err, Some(RpcErr::InvalidParams(_))),
                "keys {keys} gave {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn get_proof_existing_account_echoes_keys_in_order() {
        let address = Address::from_low_u64_be(0xabcd);
        let context = context_with_account_nonce(address, 0x59).await;
        let key_64 = "0x0000000000000000000000000000000000000000000000000000000000000001";

        let response = proof_request(address, &[key_64, "0x", "0x01", key_64], latest())
            .handle(context.clone())
            .await
            .unwrap();

        assert_eq!(response["nonce"], json!("0x59"));
        assert_eq!(
            response["codeHash"],
            json!(format!(
                "{:#x}",
                *ethrex_common::constants::EMPTY_KECCAK_HASH
            ))
        );
        assert_eq!(
            response["storageHash"],
            json!(format!("{:#x}", *ethrex_common::constants::EMPTY_TRIE_HASH))
        );
        let keys: Vec<&Value> = response["storageProof"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| &entry["key"])
            .collect();
        assert_eq!(keys, vec![key_64, "0x0", "0x1", key_64]);
    }

    #[tokio::test]
    async fn get_proof_absent_account_has_zero_hashes() {
        let address = Address::from_low_u64_be(0xabcd);
        let context = context_with_account_nonce(address, 1).await;
        let absent = Address::from_low_u64_be(0xdead);

        let response = proof_request(absent, &["0x5", "0x5"], latest())
            .handle(context.clone())
            .await
            .unwrap();

        assert_eq!(response["codeHash"], json!(format!("{:#x}", H256::zero())));
        assert_eq!(
            response["storageHash"],
            json!(format!("{:#x}", H256::zero()))
        );
        assert_eq!(response["balance"], json!("0x0"));
        assert_eq!(response["nonce"], json!("0x0"));
        assert!(!response["accountProof"].as_array().unwrap().is_empty());
        let entry = json!({"key": "0x5", "value": "0x0", "proof": []});
        assert_eq!(response["storageProof"], json!([entry, entry]));
    }

    /// A context whose canonical block 1 has a state root the store does not
    /// hold, under a head (block 2) whose state it does. Returns block 1's header
    /// and the head's hash.
    async fn context_with_stateless_block(
        address: Address,
    ) -> (TestContext, ethrex_common::types::BlockHeader, H256) {
        use crate::test_utils::add_empty_blocks;
        let context = context_with_account_nonce(address, 1).await;
        let genesis = context.storage.get_block_header(0).unwrap().unwrap();
        // Test blocks carry a state root that the store does not hold.
        add_empty_blocks(&context.storage, 1).await;
        let block_one = context.storage.get_block_header(1).unwrap().unwrap();
        let mut head = genesis.clone();
        // The clone carries the cached hash of the header it was made from: reset, so this
        // header is stored under its own hash rather than over that header.
        head.hash = Default::default();
        head.number = 2;
        head.parent_hash = block_one.hash();
        let head_hash = head.hash();
        context
            .storage
            .add_block(ethrex_common::types::Block::new(
                head,
                ethrex_common::types::BlockBody::default(),
            ))
            .await
            .unwrap();
        context
            .storage
            .forkchoice_update(vec![], 2, head_hash, None, None)
            .await
            .unwrap();
        (context, block_one, head_hash)
    }

    #[tokio::test]
    async fn get_proof_missing_state_error_depends_on_sync() {
        let address = Address::from_low_u64_be(0xabcd);
        let (context, block_one, head_hash) = context_with_stateless_block(address).await;

        let syncing = proof_request(address, &[], BlockIdentifierOrHash::Hash(block_one.hash()))
            .handle(context.clone())
            .await
            .unwrap_err();
        assert!(matches!(syncing, RpcErr::Internal(_)));

        context.blockchain.set_synced();
        let pruned = proof_request(address, &[], BlockIdentifierOrHash::Hash(block_one.hash()))
            .handle(context.clone())
            .await
            .unwrap_err();
        assert!(matches!(pruned, RpcErr::PrunedHistoryUnavailable(_)));

        // A stored block above the head has not been executed yet, so its state
        // can still arrive, even on a synced node.
        let mut above_head = block_one.clone();
        // The clone carries the cached hash of the header it was made from: reset, so this
        // header is stored under its own hash rather than over that header.
        above_head.hash = Default::default();
        above_head.number = 3;
        above_head.parent_hash = head_hash;
        let above_head_hash = above_head.hash();
        context
            .storage
            .add_block(ethrex_common::types::Block::new(
                above_head,
                ethrex_common::types::BlockBody::default(),
            ))
            .await
            .unwrap();
        let not_executed =
            proof_request(address, &[], BlockIdentifierOrHash::Hash(above_head_hash))
                .handle(context.clone())
                .await
                .unwrap_err();
        assert!(matches!(not_executed, RpcErr::Internal(_)));
    }

    #[tokio::test]
    async fn get_proof_by_hash_uses_that_block_not_the_canonical_one() {
        use crate::test_utils::add_empty_blocks;
        let address = Address::from_low_u64_be(0xabcd);
        let context = context_with_account_nonce(address, 0x59).await;
        let genesis = context.storage.get_block_header(0).unwrap().unwrap();
        add_empty_blocks(&context.storage, 1).await;
        let canonical = context.storage.get_block_header(1).unwrap().unwrap();
        let mut fork = genesis.clone();
        // The clone carries the cached hash of the header it was made from: reset, so this
        // header is stored under its own hash rather than over that header.
        fork.hash = Default::default();
        fork.number = 1;
        fork.parent_hash = genesis.hash();
        fork.extra_data = vec![0xf0].into();
        let fork_hash = fork.hash();
        assert_ne!(fork_hash, canonical.hash());
        context.storage.add_block_headers(vec![fork]).await.unwrap();

        let fork_response = proof_request(address, &[], BlockIdentifierOrHash::Hash(fork_hash))
            .handle(context.clone())
            .await
            .unwrap();
        assert_eq!(fork_response["nonce"], json!("0x59"));

        let canonical_err =
            proof_request(address, &[], BlockIdentifierOrHash::Hash(canonical.hash()))
                .handle(context.clone())
                .await
                .unwrap_err();
        assert!(matches!(canonical_err, RpcErr::Internal(_)));
    }

    /// Sends `method` with `params` through the JSON-RPC dispatch.
    async fn dispatch(
        context: &RpcApiContext,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcErr> {
        let request: crate::utils::RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .unwrap();
        crate::rpc::map_http_requests(&request, context.clone()).await
    }

    /// The methods that read an account's state, each with `block` as its block
    /// parameter. The first six read the state directly, the rest execute on it.
    fn state_reads(address: Address, block: Value) -> Vec<(&'static str, Value)> {
        let address = format!("{address:#x}");
        let call = json!({"from": address, "to": address});
        vec![
            ("eth_getBalance", json!([address, block])),
            ("eth_getCode", json!([address, block])),
            ("eth_getStorageAt", json!([address, "0x0", block])),
            ("eth_getTransactionCount", json!([address, block])),
            ("eth_getProof", json!([address, [], block])),
            (
                "eth_getStorageValues",
                json!([{ address.as_str(): ["0x0"] }, block]),
            ),
            ("eth_call", json!([call, block])),
            ("eth_estimateGas", json!([call, block])),
            ("eth_createAccessList", json!([call, block])),
        ]
    }

    #[tokio::test]
    async fn state_reads_of_an_unknown_block_are_not_found() {
        let address = Address::from_low_u64_be(0xabcd);
        let context = context_with_account_nonce(address, 1).await;
        let unknown_hash = format!("{:#x}", H256::from_low_u64_be(0xbad));
        for block in [
            json!("0x5"),
            json!("0xffffffffffffffff"),
            json!(unknown_hash),
            json!({"blockHash": unknown_hash}),
        ] {
            for (method, params) in state_reads(address, block.clone()) {
                let result = dispatch(&context, method, params).await;
                assert!(
                    matches!(result, Err(RpcErr::ResourceNotFound(_))),
                    "{method} at {block} gave {result:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn state_reads_of_a_block_without_state_are_errors() {
        let address = Address::from_low_u64_be(0xabcd);
        let (context, block_one, _) = context_with_stateless_block(address).await;
        let block = json!(format!("{:#x}", block_one.number));

        for (method, params) in state_reads(address, block.clone()).into_iter().take(6) {
            let result = dispatch(&context, method, params).await;
            assert!(
                matches!(result, Err(RpcErr::Internal(_))),
                "{method} while syncing gave {result:?}"
            );
        }
        context.blockchain.set_synced();
        for (method, params) in state_reads(address, block.clone()).into_iter().take(6) {
            let result = dispatch(&context, method, params).await;
            assert!(
                matches!(result, Err(RpcErr::PrunedHistoryUnavailable(_))),
                "{method} when synced gave {result:?}"
            );
        }
        // The head's state is held, so it still answers.
        for (method, params) in state_reads(address, json!("latest")).into_iter().take(6) {
            let result = dispatch(&context, method, params).await;
            assert!(result.is_ok(), "{method} at latest gave {result:?}");
        }
    }

    /// `eth_getProof` SHALL answer, serialized, the proofs the store builds for the
    /// account and each key, with each key echoed as it was asked for, present account or
    /// absent.
    #[tokio::test]
    async fn served_proofs_are_the_stored_ones() {
        let storage = crate::test_utils::setup_store().await;
        let genesis = storage.get_block_header(0).unwrap().unwrap();
        let context = crate::test_utils::context_without_p2p(storage.clone());
        let funded =
            Address::from_slice(&hex::decode("3f1eae7d46d88f08fc2f8ed27fcb2ab183eb2d0e").unwrap());
        for address in [funded, Address::repeat_byte(0x5a)] {
            let request = proof_request(
                address,
                &["0x0", "0x01", &format!("{:#x}", H256::repeat_byte(3))],
                BlockIdentifierOrHash::Identifier(
                    crate::types::block_identifier::BlockIdentifier::Number(0),
                ),
            );
            let RpcOutput::Raw(raw) = request.handle_raw(&context).await.unwrap() else {
                panic!("expected a serialized result");
            };
            let served: Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(served, request.handle(context.clone()).await.unwrap());
            let stored = storage
                .get_account_proof(genesis.state_root, address, &request.storage_keys)
                .await
                .unwrap()
                .unwrap();
            let hex_nodes = |nodes: &[Vec<u8>]| -> Vec<String> {
                nodes
                    .iter()
                    .map(|node| format!("0x{}", hex::encode(node)))
                    .collect()
            };
            assert_eq!(
                served["accountProof"],
                serde_json::json!(hex_nodes(&stored.proof))
            );
            let balance = stored
                .account
                .map(|account| account.balance)
                .unwrap_or_default();
            assert_eq!(served["balance"], serde_json::json!(balance));
            for (index, slot) in stored.storage_proof.iter().enumerate() {
                let entry = &served["storageProof"][index];
                assert_eq!(entry["key"], request.storage_key_echoes[index]);
                assert_eq!(entry["proof"], serde_json::json!(hex_nodes(&slot.proof)));
                assert_eq!(entry["value"], serde_json::json!(slot.value));
            }
        }
    }

    #[tokio::test]
    async fn raw_code_and_storage_match_typed_handlers() {
        let storage = crate::test_utils::setup_store().await;
        let context = crate::test_utils::context_without_p2p(storage);
        let funded =
            Address::from_slice(&hex::decode("3f1eae7d46d88f08fc2f8ed27fcb2ab183eb2d0e").unwrap());
        for address in [funded, Address::repeat_byte(0x5a)] {
            let code_req = GetCodeRequest {
                address,
                block: BlockIdentifierOrHash::default(),
            };
            let RpcOutput::Raw(raw_code) = code_req.handle_raw(&context).await.unwrap() else {
                panic!("expected raw code output");
            };
            let parsed_code: Value = serde_json::from_slice(&raw_code).unwrap();
            assert_eq!(parsed_code, code_req.handle(context.clone()).await.unwrap());

            let stor_req = GetStorageAtRequest {
                address,
                storage_slot: H256::zero(),
                block: BlockIdentifierOrHash::default(),
            };
            let RpcOutput::Raw(raw_stor) = stor_req.handle_raw(&context).await.unwrap() else {
                panic!("expected raw storage output");
            };
            let parsed_stor: Value = serde_json::from_slice(&raw_stor).unwrap();
            assert_eq!(parsed_stor, stor_req.handle(context.clone()).await.unwrap());
        }
        assert_eq!(encode_hex_json_bytes(&[]).as_ref(), b"\"0x\"");
        assert_eq!(
            encode_hex_json_bytes(&[0x60, 0x00, 0xde, 0xad]).as_ref(),
            b"\"0x6000dead\""
        );
        assert_eq!(
            encode_h256_json_bytes(H256::from_low_u64_be(0x2a)).as_ref(),
            format!("\"{:#x}\"", H256::from_low_u64_be(0x2a)).as_bytes()
        );
    }

    #[tokio::test]
    async fn witness_sync_serves_live_head_rpcs_and_hands_off_cleanly_to_local_store() {
        use crate::eth::block::BlockNumberRequest;
        use crate::eth::transaction::CallRequest;
        use ethrex_blockchain::Blockchain;
        use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
        use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
        use ethrex_blockchain::witness_sync::{WitnessSyncConfig, WitnessSyncCoordinator};
        use ethrex_common::types::{
            DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, ELASTICITY_MULTIPLIER,
            GenericTransaction, Genesis, GenesisAccount, Transaction, TxKind, TxType,
        };
        use ethrex_common::utils::keccak;
        use ethrex_rlp::encode::PayloadRLPEncode;
        use ethrex_storage::{EngineType, Store};
        use secp256k1::SecretKey;
        use std::sync::Arc;

        let sk = SecretKey::from_slice(&[0x33; 32]).unwrap();
        let public = sk.public_key(secp256k1::SECP256K1);
        let sender = Address::from(keccak(&public.serialize_uncompressed()[1..]));
        let contract = Address::repeat_byte(0x44);
        let recipient = Address::repeat_byte(0x88);
        // Empty calldata -> increment slot 1; non-empty calldata -> return 96 bytes:
        // [slot 1 (32B), NUMBER (32B), TIMESTAMP (32B)].
        let code = Bytes::from_static(&[
            0x36, 0x60, 0x0f, 0x57, 0x60, 0x01, 0x54, 0x60, 0x01, 0x01, 0x60, 0x01, 0x55, 0x00,
            0xfe, 0x5b, 0x60, 0x01, 0x54, 0x60, 0x00, 0x52, 0x43, 0x60, 0x20, 0x52, 0x42, 0x60,
            0x40, 0x52, 0x60, 0x60, 0x60, 0x00, 0xf3,
        ]);

        let mut genesis = Genesis::default();
        genesis.config.chain_id = 1;
        genesis.config.london_block = Some(0);
        genesis.config.shanghai_time = Some(0);
        genesis.config.cancun_time = Some(0);
        genesis.gas_limit = 30_000_000;
        genesis.timestamp = 1_700_000_000;
        genesis.base_fee_per_gas = Some(1_000_000_000);
        genesis.alloc.insert(
            sender,
            GenesisAccount {
                balance: U256::from(100u64) * U256::exp10(18),
                nonce: 0,
                code: Bytes::new(),
                storage: BTreeMap::new(),
            },
        );
        genesis.alloc.insert(
            contract,
            GenesisAccount {
                balance: U256::zero(),
                nonce: 1,
                code: code.clone(),
                storage: BTreeMap::new(),
            },
        );

        // Seed untouched funded accounts across many trie branches so `b2`'s witness prunes
        // untouched subtrees to `Node::Hash`, allowing us to assert fail-closed behavior.
        let untouched_addrs: Vec<Address> = (0u64..48)
            .map(|i| Address::from_low_u64_be(0x10_0000 + i))
            .collect();
        for &addr in &untouched_addrs {
            genesis.alloc.insert(
                addr,
                GenesisAccount {
                    balance: U256::from(999_999u64),
                    nonce: 1,
                    code: Bytes::new(),
                    storage: BTreeMap::new(),
                },
            );
        }

        let mut producer_store = Store::new("", EngineType::InMemory).unwrap();
        producer_store
            .add_initial_state(genesis.clone())
            .await
            .unwrap();
        let producer_bc = Arc::new(Blockchain::default_with_store(producer_store.clone()));

        let sign = |nonce: u64, to: Address, value: u64| {
            let mut tx = EIP1559Transaction {
                chain_id: 1,
                nonce,
                max_priority_fee_per_gas: 1_000_000_000,
                max_fee_per_gas: 5_000_000_000,
                gas_limit: 100_000,
                to: TxKind::Call(to),
                value: U256::from(value),
                ..Default::default()
            };
            let mut payload = vec![TxType::EIP1559 as u8];
            payload.extend(tx.encode_payload_to_vec());
            let message = secp256k1::Message::from_digest(keccak(payload).0);
            let (rec_id, sig) = secp256k1::SECP256K1
                .sign_ecdsa_recoverable(&message, &sk)
                .serialize_compact();
            tx.signature_r = U256::from_big_endian(&sig[..32]);
            tx.signature_s = U256::from_big_endian(&sig[32..]);
            tx.signature_y_parity = U256::from(i32::from(rec_id));
            Transaction::EIP1559Transaction(tx)
        };

        let g0 = producer_store.get_block_header(0).unwrap().unwrap();
        let build_blk = |parent: &BlockHeader, ts: u64, txs: Vec<Transaction>| {
            let args = BuildPayloadArgs {
                parent: parent.hash(),
                timestamp: ts,
                fee_recipient: Address::repeat_byte(0x01),
                random: H256::zero(),
                withdrawals: Some(Vec::new()),
                beacon_root: Some(H256::zero()),
                slot_number: None,
                version: 3,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
            };
            let template = create_payload(&args, &producer_store, Bytes::new()).unwrap();
            producer_bc
                .build_payload_with_transactions(template, txs)
                .unwrap()
                .payload
        };

        let b1 = build_blk(&g0, g0.timestamp + 12, vec![sign(0, contract, 0)]);
        producer_bc.add_block(b1.clone()).unwrap();
        apply_fork_choice_with_deep_reorg(&producer_bc, b1.hash(), H256::zero(), H256::zero())
            .await
            .unwrap();
        let w1 = producer_bc
            .generate_witness_for_blocks(std::slice::from_ref(&b1))
            .await
            .unwrap();

        let b2 = build_blk(
            &b1.header,
            b1.header.timestamp + 12,
            vec![sign(1, recipient, 77_777)],
        );
        producer_bc.add_block(b2.clone()).unwrap();
        apply_fork_choice_with_deep_reorg(&producer_bc, b2.hash(), H256::zero(), H256::zero())
            .await
            .unwrap();
        let w2 = producer_bc
            .generate_witness_for_blocks(std::slice::from_ref(&b2))
            .await
            .unwrap();

        // Follower node is still at genesis locally (Snap Sync in progress), with witness sync active!
        let mut follower_store = Store::new("", EngineType::InMemory).unwrap();
        let chain_config = genesis.config;
        follower_store.add_initial_state(genesis).await.unwrap();
        let context = crate::test_utils::context_without_p2p(follower_store.clone());
        let ws = Arc::new(WitnessSyncCoordinator::new(
            chain_config,
            WitnessSyncConfig::default(),
        ));
        context
            .blockchain
            .enable_witness_sync(Arc::clone(&ws))
            .unwrap();

        let crypto = ethrex_crypto::native_crypto_arc();
        ws.validate_and_apply_witness_block(&b1, w1, crypto.clone())
            .unwrap();
        ws.validate_and_apply_witness_block(&b2, w2, crypto)
            .unwrap();

        // Local store is STILL at genesis (#0), yet live RPCs serve verified witness head #2!
        assert_eq!(follower_store.get_latest_block_number().unwrap(), 0);

        let blk_num = BlockNumberRequest.handle_typed(&context).await.unwrap();
        assert_eq!(blk_num.0, 2);

        let bal = GetBalanceRequest {
            address: recipient,
            block: BlockIdentifierOrHash::default(),
        }
        .handle_typed(&context)
        .await
        .unwrap();
        assert_eq!(bal.0, U256::from(77_777u64));

        let slot = GetStorageAtRequest {
            address: contract,
            storage_slot: H256::from_low_u64_be(1),
            block: BlockIdentifierOrHash::default(),
        }
        .handle_typed(&context)
        .await
        .unwrap();
        assert_eq!(slot, format!("{:#x}", H256::from_low_u64_be(1)));

        let code_hex = GetCodeRequest {
            address: contract,
            block: BlockIdentifierOrHash::default(),
        }
        .handle_typed(&context)
        .await
        .unwrap();
        assert_eq!(code_hex, format!("0x{}", hex::encode(&code)));

        let nonce = GetTransactionCountRequest {
            address: sender,
            block: BlockIdentifierOrHash::default(),
        }
        .handle_typed(&context)
        .await
        .unwrap();
        assert_eq!(nonce.0, 2);

        // Exercise explicit block selectors (`pending`, exact witness block number, exact witness
        // block hash) AND raw handlers (`handle_raw`), historical fallback (`#0`), and fail-closed
        // rejection on unproven addresses!
        for selector in [
            BlockIdentifierOrHash::Identifier(BlockIdentifier::Tag(BlockTag::Pending)),
            BlockIdentifierOrHash::Identifier(BlockIdentifier::Number(2)),
            BlockIdentifierOrHash::Hash(b2.hash()),
        ] {
            let bal_sel = GetBalanceRequest {
                address: recipient,
                block: selector.clone(),
            }
            .handle_typed(&context)
            .await
            .unwrap();
            assert_eq!(bal_sel.0, U256::from(77_777u64));

            let raw_slot = GetStorageAtRequest {
                address: contract,
                storage_slot: H256::from_low_u64_be(1),
                block: selector.clone(),
            }
            .handle_raw(&context)
            .await
            .unwrap();
            let RpcOutput::Raw(raw_slot_bytes) = raw_slot else {
                panic!("expected Raw output for GetStorageAtRequest");
            };
            assert_eq!(
                serde_json::from_slice::<String>(&raw_slot_bytes).unwrap(),
                format!("{:#x}", H256::from_low_u64_be(1))
            );

            let raw_code = GetCodeRequest {
                address: contract,
                block: selector,
            }
            .handle_raw(&context)
            .await
            .unwrap();
            let RpcOutput::Raw(raw_code_bytes) = raw_code else {
                panic!("expected Raw output for GetCodeRequest");
            };
            assert_eq!(
                serde_json::from_slice::<String>(&raw_code_bytes).unwrap(),
                format!("0x{}", hex::encode(&code))
            );
        }

        // Historical selector (#0) falls through to local store (genesis balance of recipient = 0).
        let genesis_bal = GetBalanceRequest {
            address: recipient,
            block: BlockIdentifierOrHash::Identifier(BlockIdentifier::Number(0)),
        }
        .handle_typed(&context)
        .await
        .unwrap();
        assert_eq!(genesis_bal.0, U256::zero());

        // Untouched accounts in pruned witness subtrees MUST fail closed (Err), never fabricate 0!
        let mut pruned_fail_closed_count = 0usize;
        for &addr in &untouched_addrs {
            let res = GetBalanceRequest {
                address: addr,
                block: BlockIdentifierOrHash::default(),
            }
            .handle_typed(&context)
            .await;
            match res {
                Err(_) => pruned_fail_closed_count += 1,
                Ok(val) => assert_eq!(
                    val.0,
                    U256::from(999_999u64),
                    "untouched funded account must either be proven at 999_999 or fail closed, never return 0"
                ),
            }
        }
        assert!(
            pruned_fail_closed_count > 0,
            "expected at least one untouched account in a pruned witness subtree to fail closed"
        );

        // `eth_call` on verified witness head #2 executes real LEVM against `contract`!
        let expected_96 = |slot1: u64, number: u64, ts: u64| {
            let mut buf = Vec::with_capacity(96);
            buf.extend_from_slice(H256::from_low_u64_be(slot1).as_bytes());
            buf.extend_from_slice(H256::from_low_u64_be(number).as_bytes());
            buf.extend_from_slice(H256::from_low_u64_be(ts).as_bytes());
            format!("0x{}", hex::encode(buf))
        };
        let call_req = CallRequest {
            transaction: GenericTransaction {
                from: sender,
                to: TxKind::Call(contract),
                input: Bytes::from_static(&[0x01]),
                ..Default::default()
            },
            block: Some(BlockIdentifierOrHash::default()),
            state_overrides: None,
            block_overrides: None,
        };
        let call_out = call_req.handle_typed(&context).await.unwrap();
        assert_eq!(call_out, expected_96(1, 2, b2.header.timestamp));

        // Exercise owned public `RpcHandler::handle` dispatch AND assert BOTH `StateOverride`
        // AND `BlockOverride` (`number` + `time`) genuinely take effect on the witness head!
        let state_overrides: crate::types::state_override::StateOverrideSet =
            serde_json::from_value(serde_json::json!({
                format!("{contract:#x}"): {
                    "stateDiff": {
                        format!("{:#x}", H256::from_low_u64_be(1)): format!("{:#x}", H256::from_low_u64_be(0x42))
                    }
                }
            }))
            .unwrap();
        let block_overrides: crate::types::block_override::BlockOverrideSet =
            serde_json::from_value(serde_json::json!({
                "number": "0x2a",
                "time": "0x6553f120"
            }))
            .unwrap();
        let call_override_req = CallRequest {
            transaction: GenericTransaction {
                from: sender,
                to: TxKind::Call(contract),
                input: Bytes::from_static(&[0x01]),
                ..Default::default()
            },
            block: Some(BlockIdentifierOrHash::Identifier(BlockIdentifier::Number(
                2,
            ))),
            state_overrides: Some(state_overrides),
            block_overrides: Some(block_overrides),
        };
        let call_override_val = call_override_req.handle(context.clone()).await.unwrap();
        assert_eq!(
            call_override_val,
            Value::String(expected_96(0x42, 0x2a, 0x6553_f120))
        );

        // Verify `rpc_gas_cap` is enforced on witness-backed `eth_call`!
        let mut capped_ctx = context.clone();
        capped_ctx.rpc_gas_cap = 21_500;
        let capped_err = call_req.handle_typed(&capped_ctx).await;
        assert!(
            capped_err.is_err(),
            "rpc_gas_cap must bound gas on witness-backed eth_call"
        );

        // Now complete local DB sync through block #2 and atomically hand off!
        for blk in [&b1, &b2] {
            context.blockchain.add_block(blk.clone()).unwrap();
            apply_fork_choice_with_deep_reorg(
                &context.blockchain,
                blk.hash(),
                H256::zero(),
                H256::zero(),
            )
            .await
            .unwrap();
        }
        ws.complete_handoff_to_local_store(&follower_store)
            .await
            .unwrap();
        assert!(context.blockchain.active_witness_sync().is_none());

        // Post-handoff RPCs serve identical values strictly from local Store!
        assert_eq!(
            BlockNumberRequest.handle_typed(&context).await.unwrap().0,
            2
        );
        assert_eq!(
            GetBalanceRequest {
                address: recipient,
                block: BlockIdentifierOrHash::default(),
            }
            .handle_typed(&context)
            .await
            .unwrap()
            .0,
            U256::from(77_777u64)
        );
        assert_eq!(
            call_req.handle_typed(&context).await.unwrap(),
            expected_96(1, 2, b2.header.timestamp)
        );
    }
}
