use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use bytes::Bytes;
use serde_json::{Value, value::RawValue};
use tokio::sync::OwnedSemaphorePermit;
use tracing::debug;

use crate::eth::block::on_blocking_thread;
use crate::response::{HexQuantity, RpcOutput};
use crate::rpc::{RawRpcHandler, RpcApiContext, RpcHandler, TypedRpcHandler};
use crate::types::account_proof::{AccountProof, StorageProof};
use crate::types::block_identifier::{BlockIdentifier, BlockIdentifierOrHash, BlockTag};
use crate::utils::{RpcErr, RpcRequest};
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::warm_start::ForegroundGuard;
use ethrex_common::constants::EMPTY_KECCAK_HASH;
use ethrex_common::types::{AccountState, BlockHeader, BlockNumber};
use ethrex_common::{Address, BigEndianHash, H256, U256, serde_utils};
use ethrex_storage::{StateView, Store, error::StoreError};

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

#[derive(Clone)]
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
fn state_is_caught_up(
    storage: &Store,
    blockchain: &Blockchain,
    block_number: u64,
) -> Result<bool, RpcErr> {
    if !blockchain.is_synced() {
        return Ok(false);
    }
    let latest = storage.get_latest_block_number()?;
    // A block above the head has not been executed yet, so its state is not
    // pruned: a node that fell behind its consensus client can hold such blocks.
    if block_number > latest {
        return Ok(false);
    }
    match storage.get_block_header(latest)? {
        Some(header) => Ok(storage.has_state_root(header.state_root)?),
        None => Ok(false),
    }
}

/// Resolves `block`, the block a state read is answered from, to its header and gives a view of
/// its state to read through. A block the node does not know, and a known block whose state it
/// does not hold, are errors: reading on would answer with default values or another block's
/// state, which look like real data. The view pins the state it was checked against, so a
/// commit landing mid-request cannot swap it for newer state. Reads the database and may wait
/// for a commit, so call it on a blocking thread, and only once nothing is left to wait for:
/// a block resolved before a wait may not be the one its tag or number names after it.
fn resolve_state(
    storage: &Store,
    blockchain: &Blockchain,
    block: &BlockIdentifierOrHash,
) -> Result<StateView, RpcErr> {
    let header = block
        .resolve_block_header_sync(storage)?
        .ok_or_else(|| block.not_found())?;
    pin_state(storage, blockchain, &header)
}

/// Pauses speculative warm-start, if this node runs it, until the returned guard drops.
fn pause_warm_start(context: &RpcApiContext) -> Option<ForegroundGuard> {
    context
        .blockchain
        .has_warm_start_worker()
        .then(|| context.blockchain.enter_foreground_activity())
}

/// Runs `read` on a blocking thread once a build permit is free, with a view of the state of
/// `block`, which is resolved and pinned there too: a request waiting for its turn pins no
/// state, and reads the block its tag or number names once that turn comes. The permit and a
/// pause of speculative warm-start are held until `read` ends, even if the returned future is
/// dropped before, as when the request is abandoned. The flag `read` is given is raised then,
/// for it to stop early.
async fn read_state<T: Send + 'static>(
    context: &RpcApiContext,
    block: &BlockIdentifierOrHash,
    read: impl FnOnce(&StateView, &AtomicBool) -> Result<T, RpcErr> + Send + 'static,
) -> Result<T, RpcErr> {
    let permit = context.result_cache.build_permit().await?;
    let foreground = pause_warm_start(context);
    let storage = context.storage.clone();
    let blockchain = Arc::clone(&context.blockchain);
    let block = block.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = super::CancelOnDrop(Arc::clone(&cancelled));
    on_blocking_thread(permit, move || {
        let _foreground = foreground;
        if cancelled.load(Ordering::Acquire) {
            return Err(state_read_cancelled());
        }
        let state = resolve_state(&storage, &blockchain, &block)?;
        read(&state, &cancelled)
    })
    .await
}

/// The error of a state read whose request was dropped, which no one reads.
fn state_read_cancelled() -> RpcErr {
    RpcErr::Internal("State read cancelled".to_owned())
}

/// A view of `header`'s state, pinned so that neither a commit nor a durable checkpoint landing
/// mid-request can swap or prune it. A state the node does not hold is an error, told apart by
/// whether it was pruned or has not arrived yet.
pub(crate) fn pin_state(
    storage: &Store,
    blockchain: &Blockchain,
    header: &BlockHeader,
) -> Result<StateView, RpcErr> {
    let state = match storage.state_view(header.state_root) {
        Ok(state) => state,
        // Sealed away by a durable checkpoint while it was being opened.
        Err(StoreError::StateUnavailable(_)) => None,
        Err(err) => return Err(err.into()),
    };
    let Some(state) = state else {
        if state_is_caught_up(storage, blockchain, header.number)? {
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
    Ok(state)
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
    match state_is_caught_up(&context.storage, &context.blockchain, target.number()) {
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

/// `code` as `eth_getCode` answers it: `"0x"` for an account without code, and for a code the
/// node does not hold.
fn encode_code_json(code: Option<&[u8]>) -> Bytes {
    encode_hex_json_bytes(code.unwrap_or_default())
}

/// A storage slot's value as `eth_getStorageAt` answers it, zero for an unset one.
fn encode_slot_json(value: Option<U256>) -> Bytes {
    encode_h256_json_bytes(H256::from_uint(&value.unwrap_or_default()))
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

/// What one request asks of the state of a block, for the methods whose reads a batch shares.
#[derive(Clone, Copy)]
enum StateRead {
    Balance(Address),
    Nonce(Address),
    Code(Address),
    Slot(Address, H256),
}

/// What `request` reads and the block it reads it at, when its batch may share the read: an
/// `eth_getBalance`, `eth_getTransactionCount`, `eth_getCode` or `eth_getStorageAt` whose params
/// parse and whose block is not `pending`, which the mempool can change.
fn shared_state_read(request: &RpcRequest) -> Option<(StateRead, BlockIdentifierOrHash)> {
    let params = &request.params;
    let (read, block) = match request.method.as_str() {
        "eth_getBalance" => {
            let parsed = GetBalanceRequest::parse(params).ok()?;
            (StateRead::Balance(parsed.address), parsed.block)
        }
        "eth_getTransactionCount" => {
            let parsed = GetTransactionCountRequest::parse(params).ok()?;
            (StateRead::Nonce(parsed.address), parsed.block)
        }
        "eth_getCode" => {
            let parsed = GetCodeRequest::parse(params).ok()?;
            (StateRead::Code(parsed.address), parsed.block)
        }
        "eth_getStorageAt" => {
            let parsed = GetStorageAtRequest::parse(params).ok()?;
            let read = StateRead::Slot(parsed.address, parsed.storage_slot);
            (read, parsed.block)
        }
        _ => return None,
    };
    (block != BlockTag::Pending).then_some((read, block))
}

/// Most accounts, storage slots or codes a request or a batch reads at once, between checks
/// that it is still awaited.
const STATE_READ_CHUNK: usize = 64;

/// A read made for a batch: its value, or the error it, or resolving its block's state, failed
/// with.
type SharedRead<T> = Result<T, RpcErr>;

/// What the requests of a batch read at one block, each account and slot once.
#[derive(Default)]
struct StateQueries {
    /// Every account a request asks a field or the code of.
    accounts: Vec<Address>,
    /// The ones it asks the code of.
    code_accounts: Vec<Address>,
    slots: Vec<(Address, H256)>,
}

impl StateQueries {
    fn of(reads: Vec<StateRead>) -> Self {
        let mut queries = Self::default();
        for read in reads {
            match read {
                StateRead::Balance(address) | StateRead::Nonce(address) => {
                    queries.accounts.push(address)
                }
                StateRead::Code(address) => {
                    queries.accounts.push(address);
                    queries.code_accounts.push(address);
                }
                StateRead::Slot(address, slot) => queries.slots.push((address, slot)),
            }
        }
        for addresses in [&mut queries.accounts, &mut queries.code_accounts] {
            addresses.sort_unstable();
            addresses.dedup();
        }
        queries.slots.sort_unstable();
        queries.slots.dedup();
        queries
    }

    /// Reads everything asked from `state`, until `cancelled` is raised: the accounts, the
    /// slots, and then the codes the accounts have.
    fn read(self, state: &StateView, cancelled: &AtomicBool) -> StateReads {
        let accounts = read_in_chunks(
            &self.accounts,
            cancelled,
            |chunk| state.accounts_at(chunk),
            |address| state.account_state(address),
        );
        let slots = read_in_chunks(
            &self.slots,
            cancelled,
            |chunk| state.storage_slots_at(chunk),
            |(address, slot)| state.storage_at(address, slot),
        );
        let mut code_hashes: Vec<H256> = self
            .code_accounts
            .iter()
            .filter_map(|address| account_code_hash(accounts.get(address)?.as_ref().ok()?))
            .collect();
        code_hashes.sort_unstable();
        code_hashes.dedup();
        let codes = read_in_chunks(
            &code_hashes,
            cancelled,
            |chunk| state.code_bytes_batch(chunk),
            |hash| state.code_bytes(hash),
        );
        StateReads {
            accounts,
            slots,
            // Serialized here, once for every request that asks for the code.
            codes: codes
                .into_iter()
                .map(|(hash, code)| (hash, code.map(|code| encode_code_json(code.as_deref()))))
                .collect(),
        }
    }

    /// Everything asked, failed with `error`.
    fn fail(self, error: &RpcErr) -> StateReads {
        let accounts = self.accounts.into_iter();
        let slots = self.slots.into_iter();
        StateReads {
            accounts: accounts.map(|key| (key, Err(error.clone()))).collect(),
            slots: slots.map(|key| (key, Err(error.clone()))).collect(),
            codes: HashMap::new(),
        }
    }
}

/// The hash of `account`'s code, `None` for an absent account and one without code.
fn account_code_hash(account: &Option<AccountState>) -> Option<H256> {
    account
        .map(|account| account.code_hash)
        .filter(|hash| *hash != *EMPTY_KECCAK_HASH)
}

/// The values of `keys`, read [`STATE_READ_CHUNK`] at a time by `read_chunk`, which gives one
/// for each key of its chunk in their order. Where it fails, `read_one` reads that chunk key by
/// key, so that a key that cannot be read fails alone. The keys left once `cancelled` is raised
/// are missing from the result.
fn read_in_chunks<K, V>(
    keys: &[K],
    cancelled: &AtomicBool,
    read_chunk: impl Fn(&[K]) -> Result<Vec<V>, StoreError>,
    read_one: impl Fn(K) -> Result<V, StoreError>,
) -> HashMap<K, SharedRead<V>>
where
    K: Copy + Eq + std::hash::Hash,
{
    let mut values = HashMap::with_capacity(keys.len());
    for chunk in keys.chunks(STATE_READ_CHUNK) {
        if cancelled.load(Ordering::Acquire) {
            break;
        }
        match read_chunk(chunk) {
            Ok(read) => values.extend(chunk.iter().copied().zip(read.into_iter().map(Ok))),
            Err(_) => values.extend(
                chunk
                    .iter()
                    .map(|&key| (key, read_one(key).map_err(RpcErr::from))),
            ),
        }
    }
    values
}

/// What a batch read from the state of one block.
#[derive(Default)]
struct StateReads {
    accounts: HashMap<Address, SharedRead<Option<AccountState>>>,
    slots: HashMap<(Address, H256), SharedRead<Option<U256>>>,
    /// The codes as `eth_getCode` answers them, by hash.
    codes: HashMap<H256, SharedRead<Bytes>>,
}

impl StateReads {
    /// The result of a request that asks for `read`, as its method serializes it on its own, or
    /// `None` if it was not read.
    fn answer(&self, read: StateRead) -> Option<Result<RpcOutput, RpcErr>> {
        let account = |address| self.accounts.get(&address);
        Some(match read {
            StateRead::Balance(address) => account(address)?.clone().and_then(|account| {
                let balance = account.map(|account| account.balance).unwrap_or_default();
                RpcOutput::serialize(&HexQuantity(balance))
            }),
            StateRead::Nonce(address) => account(address)?.clone().and_then(|account| {
                let nonce = account.map(|account| account.nonce).unwrap_or_default();
                RpcOutput::serialize(&HexQuantity(nonce))
            }),
            StateRead::Code(address) => match account(address)? {
                Ok(account) => match account_code_hash(account) {
                    Some(hash) => self.codes.get(&hash)?.clone().map(RpcOutput::Raw),
                    None => Ok(RpcOutput::Raw(encode_code_json(None))),
                },
                Err(error) => Err(error.clone()),
            },
            StateRead::Slot(address, slot) => {
                let value = self.slots.get(&(address, slot))?.clone();
                value.map(|value| RpcOutput::Raw(encode_slot_json(value)))
            }
        })
    }
}

/// The accounts, codes and storage slots the `eth_getBalance`, `eth_getTransactionCount`,
/// `eth_getCode` and `eth_getStorageAt` requests of one batch ask for, at each block two or more
/// of them name: the block's state resolved once for all of them, and each account, code and
/// slot read from it once, many at a time, whichever method and however many requests ask for
/// it. Each request is then answered from here with what it would answer on its own: the same
/// result, or the same error, as the state resolved for the block, which is also the one state
/// they all read, even for a tag such as `latest` that a new block can move. A request this
/// holds nothing for is served on its own.
#[derive(Default)]
pub(crate) struct BatchAccountReads {
    blocks: HashMap<BlockIdentifierOrHash, StateReads>,
    /// When the reads began: each request answered from them has waited since then.
    started: Option<Instant>,
}

impl BatchAccountReads {
    /// Reads what `requests` ask for at blocks two or more of them name. Call only for requests
    /// whose answers do not depend on the ones before them in the batch: the state is read
    /// before any request runs. Each block's state is resolved only once a build permit is free,
    /// so batches waiting for one pin no state. The block is resolved, its state pinned and read
    /// on Tokio's blocking pool, holding that permit until the reads end, so reading a header
    /// from the database, opening a state snapshot or waiting for a commit never blocks an async
    /// worker. A batch dropped meanwhile, as when its client goes away or times out, stops the
    /// reads within [`STATE_READ_CHUNK`] of them.
    pub(crate) async fn read<'a>(
        requests: impl IntoIterator<Item = &'a RpcRequest>,
        context: &RpcApiContext,
    ) -> Self {
        let started = Instant::now();
        let mut by_block: HashMap<BlockIdentifierOrHash, Vec<StateRead>> = HashMap::new();
        for request in requests {
            if let Some((read, block)) = shared_state_read(request) {
                by_block.entry(block).or_default().push(read);
            }
        }
        let mut blocks = HashMap::new();
        for (block, reads) in by_block {
            if reads.len() < 2 {
                continue;
            }
            // Without a permit nothing is read, and the requests are served on their own.
            let Ok(permit) = context.result_cache.build_permit().await else {
                continue;
            };
            // Paused while the state is read, as for each of these requests on its own.
            let foreground = pause_warm_start(context);
            let storage = context.storage.clone();
            let blockchain = Arc::clone(&context.blockchain);
            let named = block.clone();
            let reads = read_shared(permit, foreground, move |cancelled| {
                let queries = StateQueries::of(reads);
                match resolve_state(&storage, &blockchain, &named) {
                    Ok(state) => queries.read(&state, cancelled),
                    Err(error) => queries.fail(&error),
                }
            })
            .await;
            blocks.extend(reads.map(|reads| (block, reads)));
        }
        Self {
            blocks,
            started: Some(started),
        }
    }

    /// The result of `request` from the state read, as its method serializes it on its own, with
    /// when the reads began, or `None` for a request whose state was not read.
    pub(crate) fn answer(
        &self,
        request: &RpcRequest,
    ) -> Option<(Result<RpcOutput, RpcErr>, Instant)> {
        if self.blocks.is_empty() {
            return None;
        }
        let started = self.started?;
        let (read, block) = shared_state_read(request)?;
        Some((self.blocks.get(&block)?.answer(read)?, started))
    }
}

/// Runs `read` on Tokio's blocking pool, giving it the flag raised once the returned future is
/// dropped. `permit` and `foreground` are held until `read` ends and what it holds, such as a
/// pinned state, is gone, even then: a dropped batch cannot read more at once than the permits
/// allow. `None` if it was dropped before `read` began, or if `read` failed to run: its requests
/// are then served on their own.
async fn read_shared<T: Send + 'static>(
    permit: OwnedSemaphorePermit,
    foreground: Option<ForegroundGuard>,
    read: impl FnOnce(&AtomicBool) -> T + Send + 'static,
) -> Option<T> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = super::CancelOnDrop(Arc::clone(&cancelled));
    on_blocking_thread(permit, move || {
        let _foreground = foreground;
        Ok((!cancelled.load(Ordering::Acquire)).then(|| read(&cancelled)))
    })
    .await
    .unwrap_or_default()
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

        let target = resolve_state_root(context, &self.block).await?;
        let Some(account) = context
            .storage
            .pinned_account_state(target.state_root(), self.address)?
        else {
            return Err(state_unavailable_err(context, &target));
        };
        // Returned, not executed: the raw bytes, without the `JUMPDEST` analysis a VM read
        // computes on a cache miss.
        let code = match account {
            Some(account) if account.code_hash != *EMPTY_KECCAK_HASH => context
                .storage
                .get_account_code_bytes(account.code_hash)?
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

        let target = resolve_state_root(context, &self.block).await?;
        let Some(account) = context
            .storage
            .pinned_account_state(target.state_root(), self.address)?
        else {
            return Err(state_unavailable_err(context, &target));
        };
        let encoded = match account {
            // Raw bytes, as for the typed read above.
            Some(account) if account.code_hash != *EMPTY_KECCAK_HASH => {
                let code = context.storage.get_account_code_bytes(account.code_hash)?;
                encode_code_json(code.as_deref())
            }
            _ => encode_code_json(None),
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

        let target = resolve_state_root(context, &self.block).await?;
        let Some(slot) = context.storage.pinned_storage_at(
            target.state_root(),
            self.address,
            self.storage_slot,
        )?
        else {
            return Err(state_unavailable_err(context, &target));
        };
        Ok(RpcOutput::Raw(encode_slot_json(slot)))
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

        // Resolve the nonce for the requested block first. `Pending` counts from the latest
        // block: the stored pending height can lag behind the head, and its state would give
        // a nonce that a canonical transaction already used.
        let is_pending = self.block == BlockTag::Pending;
        let target = if is_pending {
            ResolvedStateTarget::Latest(context.storage.try_get_latest_block_header()?)
        } else {
            resolve_state_root(context, &self.block).await?
        };
        let Some(account) = context
            .storage
            .pinned_account_state(target.state_root(), self.address)?
        else {
            return Err(state_unavailable_err(context, &target));
        };
        let account_nonce = account.map(|acc| acc.nonce).unwrap_or_default();

        // For `Pending`, the mempool advances the nonce past the on-chain value
        // by the sender's transactions with consecutive nonces from it. Stale
        // txs below it and txs after a nonce gap do not count: a pending block
        // could not include them.
        let nonce = if is_pending {
            context
                .blockchain
                .mempool
                .get_nonce(&self.address, account_nonce)?
                .unwrap_or(account_nonce)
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

/// Reads the storage keys of an `eth_getProof` request. The cap of
/// [`MAX_PROOF_STORAGE_KEYS`] is applied while the list is read: a list that goes past
/// it is refused at the first element over the cap, which is skipped without being
/// allocated, so an oversized request never has all its keys held in memory.
fn read_storage_keys(raw: &RawValue) -> Result<Vec<String>, serde_json::Error> {
    struct StorageKeys;

    impl<'de> serde::de::Visitor<'de> for StorageKeys {
        type Value = Vec<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("an array of storage keys")
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Vec<String>, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut keys = Vec::new();
            while keys.len() < MAX_PROOF_STORAGE_KEYS {
                match seq.next_element()? {
                    Some(key) => keys.push(key),
                    None => return Ok(keys),
                }
            }
            match seq.next_element::<serde::de::IgnoredAny>()? {
                Some(_) => Err(serde::de::Error::custom(format_args!(
                    "too many storage keys (max {MAX_PROOF_STORAGE_KEYS})"
                ))),
                None => Ok(keys),
            }
        }
    }

    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    let keys = serde::Deserializer::deserialize_seq(&mut deserializer, StorageKeys)?;
    deserializer.end()?;
    Ok(keys)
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
        // execution-apis: a request over the client's key limit gets -32602, like any
        // other key list that does not parse.
        let raw_keys = read_storage_keys(&params[1])
            .map_err(|error| RpcErr::InvalidParams(format!("invalid storage keys: {error}")))?;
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
        self.clone()
            .prove(&context, |account_proof| {
                serde_json::to_value(account_proof)
                    .map_err(|error| RpcErr::Internal(error.to_string()))
            })
            .await
    }
}

impl GetProofRequest {
    /// Serves the request with its proof serialized on the blocking thread that built it. The
    /// parsed keys are handed to that thread rather than copied for it.
    pub(crate) async fn call_owned(
        req: &RpcRequest,
        context: &RpcApiContext,
    ) -> Result<RpcOutput, RpcErr> {
        let request = Self::parse(&req.params)?;
        crate::rpc::record_rpc_call(req, Box::pin(request.prove_raw(context))).await
    }

    /// The requested proofs as JSON.
    async fn prove_raw(self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        self.prove(context, |account_proof| {
            let mut json = Vec::with_capacity(account_proof.json_capacity());
            account_proof
                .write_json_to(&mut json)
                .map_err(|error| RpcErr::Internal(error.to_string()))?;
            Ok(RpcOutput::Raw(json.into()))
        })
        .await
    }

    /// The requested proofs, handed to `finish`. The trie walks, one per storage key and
    /// one for the account, each node of which may be a database read, run with `finish`
    /// on a blocking thread once a build permit is free, never on the async workers.
    async fn prove<T: Send + 'static>(
        self,
        context: &RpcApiContext,
        finish: fn(&AccountProof) -> Result<T, RpcErr>,
    ) -> Result<T, RpcErr> {
        debug!(
            "Requested proof for account {} at block {} with storage keys: {:?}",
            self.address, self.block, self.storage_keys
        );
        let Self {
            address,
            storage_keys,
            storage_key_echoes,
            block,
        } = self;
        // The proofs are read through the view of the state the block resolved to, which
        // pins that state: it is not opened again, and a checkpoint landing meanwhile cannot
        // take it away.
        read_state(context, &block, move |state, _| {
            let Some(account_proof) = state.account_proof(address, &storage_keys)? else {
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
        // state is not held. All of it may read the database, so it runs on a blocking
        // thread once a build permit is free, as proofs do.
        let requests = self.requests.clone();
        read_state(context, &self.block, move |state, cancelled| {
            read_storage_values(state, requests, cancelled)
        })
        .await
    }
}

/// The values in `state` of the slots `requests` names, by account. Fails once `cancelled` is
/// raised, which is asked before each read, of [`STATE_READ_CHUNK`] slots where the state is
/// read in batches and of one where it is not, and before each account too, as an account may
/// name no slots.
fn read_storage_values(
    state: &StateView,
    requests: impl IntoIterator<Item = (Address, Vec<H256>)>,
    cancelled: &AtomicBool,
) -> Result<BTreeMap<String, Vec<String>>, RpcErr> {
    let ensure_awaited = || match cancelled.load(Ordering::Acquire) {
        true => Err(state_read_cancelled()),
        false => Ok(()),
    };
    let mut slot_counts = Vec::new();
    let mut slots = Vec::new();
    for (address, keys) in requests {
        ensure_awaited()?;
        slot_counts.push((address, keys.len()));
        slots.extend(keys.into_iter().map(|key| (address, key)));
    }
    // Slots read one by one are not held back for a chunk to fill.
    let chunk_len = match state.reads_in_batches() {
        true => STATE_READ_CHUNK,
        false => 1,
    };
    let mut values = Vec::with_capacity(slots.len());
    for chunk in slots.chunks(chunk_len) {
        ensure_awaited()?;
        for value in state.storage_slots_at(chunk)? {
            values.push(format!(
                "{:#x}",
                H256::from_uint(&value.unwrap_or_default())
            ));
        }
    }
    let mut values = values.into_iter();
    Ok(slot_counts
        .into_iter()
        .map(|(address, count)| {
            let values = values.by_ref().take(count).collect();
            (format!("{address:#x}"), values)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{TestContext, raw_params};
    use ethrex_storage::api::tables::{
        CANONICAL_BLOCK_HASHES, HEADERS, STORAGE_FLATKEYVALUE, STORAGE_TRIE_NODES,
    };
    use ethrex_storage::api::{
        PrefixResult, StorageBackend, StorageLockedView, StorageReadView, StorageWriteBatch,
    };
    use ethrex_storage::backend::in_memory::InMemoryBackend;
    use serde_json::json;
    use std::sync::Mutex;
    use std::thread::ThreadId;

    /// A JSON-RPC 2.0 request for `method` with `params` and id `id`.
    fn rpc_request(id: u64, method: &str, params: Value) -> RpcRequest {
        serde_json::from_str(
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        )
        .unwrap()
    }

    /// `context` with a blockchain that has a warm-start worker, kept in `dir`: without one,
    /// reads pause nothing.
    fn with_warm_start_worker(context: &RpcApiContext, dir: &std::path::Path) -> RpcApiContext {
        let blockchain = Arc::new(
            Blockchain::default_with_store(context.storage.clone()).with_flat_state_cache(
                ethrex_storage::FlatStateCacheBudget {
                    slot_bytes: 1024 * 1024,
                    account_bytes: 1024 * 1024,
                },
            ),
        );
        blockchain.configure_warm_start(dir.to_path_buf());
        assert!(blockchain.has_warm_start_worker());
        RpcApiContext {
            blockchain,
            ..context.clone()
        }
    }

    /// A batch's shared account reads SHALL hold the `eth_getBalance`,
    /// `eth_getTransactionCount` and `eth_getCode` requests naming a block, other than `pending`, that two or
    /// more of them name, and only those, and SHALL answer each byte for byte as it is
    /// answered on its own, errors included.
    #[tokio::test]
    async fn batch_account_reads_cover_the_blocks_requests_share() {
        let storage = crate::test_utils::setup_store().await;
        crate::test_utils::add_legacy_tx_blocks(&storage, 2, 2).await;
        let genesis_hash = format!(
            "{:#x}",
            storage.get_block_header(0).unwrap().unwrap().hash()
        );
        let context = crate::test_utils::default_context_with_storage(storage).await;
        let funded = "0x0000000000000000000000000000000000000000";
        let with_nonce = "0x00000961ef480eb55e80d19ad83579a64c007002";
        let missing = "0x00000000000000000000000000000000000000aa";
        let requests = vec![
            rpc_request(1, "eth_getBalance", json!([funded, "earliest"])),
            rpc_request(
                2,
                "eth_getTransactionCount",
                json!([with_nonce, "earliest"]),
            ),
            rpc_request(3, "eth_getBalance", json!([funded, "earliest"])),
            rpc_request(4, "eth_getTransactionCount", json!([funded, "earliest"])),
            rpc_request(5, "eth_getBalance", json!([missing, "earliest"])),
            // Alone at its block.
            rpc_request(6, "eth_getBalance", json!([funded, "0x0"])),
            rpc_request(7, "eth_getBalance", json!([funded, genesis_hash])),
            rpc_request(8, "eth_getBalance", json!([with_nonce, genesis_hash])),
            rpc_request(9, "eth_getBalance", json!([funded])),
            rpc_request(10, "eth_getTransactionCount", json!([with_nonce, "latest"])),
            rpc_request(
                11,
                "eth_getTransactionCount",
                json!([with_nonce, "pending"]),
            ),
            rpc_request(12, "eth_getBalance", json!([funded, "pending"])),
            rpc_request(13, "eth_getBalance", json!([funded, "0x99"])),
            rpc_request(14, "eth_getTransactionCount", json!([with_nonce, "0x99"])),
            rpc_request(15, "eth_getCode", json!([funded, "earliest"])),
            rpc_request(16, "eth_getBalance", json!(["0x12", "earliest"])),
            rpc_request(17, "eth_getBalance", json!([])),
        ];
        let reads = BatchAccountReads::read(&requests, &context).await;
        let mut shared = Vec::new();
        for request in &requests {
            let alone = crate::rpc::serve_public_request(request, &context)
                .await
                .into_vec();
            let Some((answer, _)) = reads.answer(request) else {
                continue;
            };
            let crate::utils::RpcRequestId::Number(id) = request.id else {
                unreachable!("numeric ids only");
            };
            shared.push(id);
            assert_eq!(
                crate::response::response_parts(&request.id, answer).into_vec(),
                alone,
                "request {id}"
            );
        }
        assert_eq!(shared, vec![1, 2, 3, 4, 5, 7, 8, 9, 10, 13, 14, 15]);
        // Each account read once per block: 12 requests, 9 accounts.
        let accounts = reads.blocks.values().map(|reads| reads.accounts.len());
        assert_eq!(accounts.sum::<usize>(), 9);
        // The reads hold real accounts: the funded balance and the nonce of genesis.
        let balance = reads.answer(&requests[0]).unwrap().0.unwrap();
        let nonce = reads.answer(&requests[1]).unwrap().0.unwrap();
        let text = |output: RpcOutput| match output {
            RpcOutput::Raw(raw) => String::from_utf8(raw.to_vec()).unwrap(),
            other => panic!("{other:?}"),
        };
        assert_eq!(text(balance), r#""0x33b2e3c9fd0803ce8000000""#);
        assert_eq!(text(nonce), r#""0x1""#);
    }

    /// A batch's shared account reads SHALL wait for a build permit before they resolve a
    /// block or pause background work, so a block added while they wait is the one they
    /// read, and each request answered from them SHALL be timed from the start of the
    /// batch's reads, before that wait.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn batch_account_reads_resolve_their_blocks_once_a_build_permit_is_free() {
        use ethrex_common::types::{Block, BlockBody};
        use std::time::Duration;
        let storage = crate::test_utils::setup_store().await;
        let test_context = crate::test_utils::context_without_p2p(storage.clone());
        let warm_start_dir = tempfile::tempdir().unwrap();
        let context = with_warm_start_worker(&test_context, warm_start_dir.path());
        let funded = "0x0000000000000000000000000000000000000000";
        // Block 1 is added only while the reads wait.
        let requests = vec![
            rpc_request(1, "eth_getBalance", json!([funded, "0x1"])),
            rpc_request(2, "eth_getTransactionCount", json!([funded, "0x1"])),
        ];
        assert!(!context.blockchain.is_foreground_busy());
        let all_permits = context.result_cache.take_all_build_permits();
        let reads = tokio::spawn({
            let context = context.clone();
            let requests = requests.clone();
            async move { BatchAccountReads::read(&requests, &context).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!reads.is_finished(), "the reads wait for a permit");
        assert!(
            !context.blockchain.is_foreground_busy(),
            "nothing is paused while they wait"
        );
        let genesis = storage.get_block_header(0).unwrap().unwrap();
        let header = BlockHeader {
            parent_hash: genesis.hash(),
            number: 1,
            state_root: genesis.state_root,
            ..Default::default()
        };
        let hash = header.hash();
        storage
            .add_block(Block::new(header, BlockBody::default()))
            .await
            .unwrap();
        storage
            .forkchoice_update(vec![], 1, hash, None, None)
            .await
            .unwrap();
        let released = Instant::now();
        drop(all_permits);
        let reads = tokio::time::timeout(Duration::from_secs(10), reads)
            .await
            .unwrap()
            .unwrap();
        for request in &requests {
            let alone = crate::rpc::serve_public_request(request, &context)
                .await
                .into_vec();
            let (answer, started) = reads.answer(request).unwrap();
            assert!(answer.is_ok(), "{:?}", answer.as_ref().err());
            assert_eq!(
                crate::response::response_parts(&request.id, answer).into_vec(),
                alone
            );
            assert!(
                started < released,
                "timed from before the wait for a permit"
            );
        }
    }

    const CONTRACT: Address = Address::repeat_byte(0xc0);
    const TWIN: Address = Address::repeat_byte(0xc1);
    const CODELESS: Address = Address::repeat_byte(0xe0);
    const ABSENT: Address = Address::repeat_byte(0xab);

    /// A genesis with two contracts of the same code, slots `1..=slots` of the first set to
    /// three times their number, and a funded account without code.
    fn genesis_with_contracts(slots: u64) -> ethrex_common::types::Genesis {
        use ethrex_common::types::{Genesis, GenesisAccount};
        let mut genesis: Genesis = serde_json::from_str(crate::test_utils::TEST_GENESIS).unwrap();
        let code = Bytes::from_static(&[0x60, 0x5b, 0x5b, 0x00]);
        let account = |code: &Bytes, slots| GenesisAccount {
            code: code.clone(),
            storage: (1..=slots)
                .map(|slot| (U256::from(slot), U256::from(slot * 3)))
                .collect(),
            balance: U256::from(5),
            nonce: 1,
        };
        genesis.alloc.insert(CONTRACT, account(&code, slots));
        genesis.alloc.insert(TWIN, account(&code, 0));
        genesis.alloc.insert(CODELESS, account(&Bytes::new(), 0));
        genesis
    }

    /// Every shared method for a contract, its twin, an account without code and an absent one,
    /// at `block`, with more slots than one chunk holds, some of them unset and one repeated.
    fn state_read_batch(block: &str) -> Vec<RpcRequest> {
        let mut calls = Vec::new();
        for address in [CONTRACT, TWIN, CODELESS, ABSENT] {
            for method in ["eth_getBalance", "eth_getTransactionCount", "eth_getCode"] {
                calls.push((method, json!([address, block])));
            }
            calls.push(("eth_getStorageAt", json!([address, "0x2", block])));
        }
        for slot in 0..2 * STATE_READ_CHUNK {
            let params = json!([CONTRACT, format!("{slot:#x}"), block]);
            calls.push(("eth_getStorageAt", params));
        }
        let calls = calls.into_iter().enumerate();
        calls
            .map(|(id, (method, params))| rpc_request(id as u64, method, params))
            .collect()
    }

    /// Asserts that `reads` answers each of `requests` with the bytes it is answered with on its
    /// own, and gives how many of the answers are errors.
    async fn assert_answered_as_alone(
        reads: &BatchAccountReads,
        requests: &[RpcRequest],
        context: &RpcApiContext,
    ) -> usize {
        let mut errors = 0;
        for request in requests {
            let alone = crate::rpc::serve_public_request(request, context)
                .await
                .into_vec();
            let (answer, _) = reads.answer(request).expect("the batch read it");
            errors += usize::from(answer.is_err());
            assert_eq!(
                String::from_utf8(crate::response::response_parts(&request.id, answer).into_vec()),
                String::from_utf8(alone),
                "{} {:?}",
                request.method,
                request.params
            );
        }
        errors
    }

    /// A batch mixing `eth_getBalance`, `eth_getTransactionCount`, `eth_getCode` and
    /// `eth_getStorageAt` SHALL answer each request byte for byte as it is answered on its own:
    /// for contracts, accounts without code, absent accounts and unset slots, at a block the
    /// node has and at one it does not. Each account, slot and code SHALL be read once, and
    /// requests at `pending` SHALL be served on their own.
    async fn mixed_batches_answer_as_their_requests_alone(mut store: Store) {
        const SLOTS: u64 = 80;
        store
            .add_initial_state(genesis_with_contracts(SLOTS))
            .await
            .unwrap();
        let context = crate::test_utils::context_without_p2p(store);
        for (block, failed) in [("latest", false), ("0x0", false), ("0x99", true)] {
            let requests = state_read_batch(block);
            let reads = BatchAccountReads::read(&requests, &context).await;
            let errors = assert_answered_as_alone(&reads, &requests, &context).await;
            assert_eq!(errors, if failed { requests.len() } else { 0 }, "{block}");
            let state = reads.blocks.values().next().unwrap();
            assert_eq!(state.accounts.len(), 4);
            // The contract's chunks hold its slot 2, asked again among the four accounts'.
            assert_eq!(state.slots.len(), 2 * STATE_READ_CHUNK + 3);
            assert_eq!(state.codes.len(), usize::from(!failed), "one code for both");
        }
        let pending = state_read_batch("pending");
        let reads = BatchAccountReads::read(&pending, &context).await;
        assert!(
            pending
                .iter()
                .all(|request| reads.answer(request).is_none())
        );
    }

    #[tokio::test]
    async fn mixed_batches_answer_as_their_requests_alone_in_memory() {
        let store = Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
        mixed_batches_answer_as_their_requests_alone(store).await;
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn mixed_batches_answer_as_their_requests_alone_on_ethrexdb() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ethrex_storage::EngineType::EthrexDbHybrid;
        let store = Store::new(dir.path(), engine).unwrap();
        assert!(store.is_inline_merkle_v2());
        mixed_batches_answer_as_their_requests_alone(store).await;
    }

    /// An account that cannot be read SHALL fail the requests that ask for it, as each fails on
    /// its own, and no other request of its batch.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn an_unreadable_account_fails_its_own_requests_only() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ethrex_storage::EngineType::EthrexDbHybrid;
        let mut store = Store::new(dir.path(), engine).unwrap();
        store
            .add_initial_state(genesis_with_contracts(3))
            .await
            .unwrap();
        let context = crate::test_utils::context_without_p2p(store.clone());
        store.fail_account_state_reads(TWIN);
        let requests = state_read_batch("latest");
        let reads = BatchAccountReads::read(&requests, &context).await;
        // Its balance, nonce and code. Its slot is read without the account.
        let errors = assert_answered_as_alone(&reads, &requests, &context).await;
        assert_eq!(errors, 3);
        store.clear_account_state_read_failure();
    }

    /// Where a chunk cannot be read at once, its keys SHALL be read one by one, each with its
    /// own value or error, and the other chunks SHALL not be.
    #[test]
    fn a_failed_chunk_is_read_key_by_key() {
        let chunk = STATE_READ_CHUNK as u64;
        let keys: Vec<u64> = (0..2 * chunk).collect();
        let bad = chunk + 3;
        let failure = || StoreError::Custom("unreadable".to_owned());
        let alone = std::cell::Cell::new(0);
        let values = read_in_chunks(
            &keys,
            &AtomicBool::new(false),
            |chunk| match chunk.contains(&bad) {
                true => Err(failure()),
                false => Ok(chunk.iter().map(|key| key * 2).collect()),
            },
            |key| {
                alone.set(alone.get() + 1);
                if key == bad {
                    Err(failure())
                } else {
                    Ok(key * 2)
                }
            },
        );
        assert_eq!(alone.get(), STATE_READ_CHUNK);
        assert_eq!(values.len(), keys.len());
        for key in keys {
            match &values[&key] {
                Ok(value) => assert_eq!(*value, key * 2),
                Err(error) => {
                    assert_eq!(key, bad);
                    assert_eq!(error.to_string(), RpcErr::from(failure()).to_string());
                }
            }
        }
    }

    /// `eth_getStorageValues` SHALL give, in the order the slots were asked for, the values
    /// `eth_getStorageAt` gives for each: over several chunks, for accounts whose slots cross
    /// from one into the next, repeated, unset and absent ones included.
    async fn storage_values_are_the_single_ones(mut store: Store) {
        store
            .add_initial_state(genesis_with_contracts(100))
            .await
            .unwrap();
        let context = crate::test_utils::context_without_p2p(store);
        let slot = |number: u64| format!("{number:#x}");
        let mut asked: Vec<String> = (0..150).rev().map(slot).collect();
        asked.push(slot(7));
        let asked = json!({
            format!("{CONTRACT:#x}"): asked,
            format!("{TWIN:#x}"): [],
            format!("{ABSENT:#x}"): (0..70).map(slot).collect::<Vec<_>>(),
            format!("{CODELESS:#x}"): ["0x1"],
        });
        let request = rpc_request(1, "eth_getStorageValues", json!([asked, "latest"]));
        let answer = crate::rpc::serve_public_request(&request, &context).await;
        let answer: Value = serde_json::from_slice(&answer.into_vec()).unwrap();
        let mut expected = serde_json::Map::new();
        for (address, slots) in asked.as_object().unwrap() {
            let mut values = Vec::new();
            for slot in slots.as_array().unwrap() {
                let params = json!([address, slot, "latest"]);
                values.push(
                    dispatch(&context, "eth_getStorageAt", params)
                        .await
                        .unwrap(),
                );
            }
            expected.insert(address.clone(), Value::Array(values));
        }
        assert_eq!(answer["result"], Value::Object(expected));
        assert_eq!(
            answer["result"][format!("{CONTRACT:#x}")][149 - 100],
            json!(format!("{:#x}", H256::from_low_u64_be(300)))
        );
    }

    #[tokio::test]
    async fn storage_values_are_the_single_ones_in_memory() {
        let store = Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
        storage_values_are_the_single_ones(store).await;
    }

    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn storage_values_are_the_single_ones_on_ethrexdb() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ethrex_storage::EngineType::EthrexDbHybrid;
        storage_values_are_the_single_ones(Store::new(dir.path(), engine).unwrap()).await;
    }

    /// Shared account reads whose batch is dropped mid-chunk SHALL keep their build permit
    /// and their pause of background work until that chunk ends, and SHALL read no chunk
    /// after it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropped_batch_account_reads_stop_after_their_chunk_holding_their_permit() {
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;
        let storage = crate::test_utils::setup_store().await;
        let context = crate::test_utils::context_without_p2p(storage);
        let permits = || context.result_cache.available_build_permits();
        let before = permits();
        assert!(!context.blockchain.is_foreground_busy());
        let permit = context.result_cache.build_permit().await.unwrap();
        let foreground = context.blockchain.enter_foreground_activity();
        let keys: Vec<u64> = (0..3 * STATE_READ_CHUNK as u64).collect();
        let reads_run = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let read = {
            let reads_run = Arc::clone(&reads_run);
            // The first chunk blocks until it is released.
            move |cancelled: &AtomicBool| {
                let read_chunk = |chunk: &[u64]| {
                    if reads_run.fetch_add(chunk.len(), Ordering::SeqCst) == 0 {
                        entered_tx.send(()).unwrap();
                        let _ = release_rx.recv();
                    }
                    Ok(chunk.to_vec())
                };
                read_in_chunks(&keys, cancelled, read_chunk, Ok)
            }
        };
        let reads = tokio::spawn(read_shared(permit, Some(foreground), read));
        tokio::task::spawn_blocking(move || entered_rx.recv())
            .await
            .unwrap()
            .unwrap();
        reads.abort();
        assert!(reads.await.unwrap_err().is_cancelled());
        assert_eq!(permits(), before - 1, "the reads keep their permit");
        assert!(context.blockchain.is_foreground_busy(), "and their pause");

        release_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while permits() != before {
            assert!(Instant::now() < deadline, "the permit comes back");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !context.blockchain.is_foreground_busy(),
            "the pause ends with the reads"
        );
        assert_eq!(
            reads_run.load(Ordering::SeqCst),
            STATE_READ_CHUNK,
            "no chunk is read after the drop"
        );
    }

    /// A batch's shared account reads SHALL pin their block's state on Tokio's blocking pool:
    /// on a runtime of a single thread, other tasks SHALL run while the opening of that
    /// state's snapshot is held up, and the reads SHALL then answer each request as it is
    /// answered on its own.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test(flavor = "current_thread")]
    async fn batch_account_reads_pin_their_state_off_the_async_worker() {
        use ethrex_common::types::Genesis;
        use ethrex_storage::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(EthrexDbHybridBackend::open(dir.path(), 16 * 1024 * 1024).unwrap());
        let mut store = Store::from_backend_for_test(backend.clone(), dir.path()).unwrap();
        store.add_initial_state(Genesis::default()).await.unwrap();
        let mut head = store.get_block_header(0).unwrap().unwrap();
        for _ in 0..20 {
            head = crate::test_utils::add_ethrexdb_block(&store, &head).await;
        }
        // Old enough to be outside the recent heads' shared views, so its state is opened.
        let state_block = store.get_block_header(5).unwrap().unwrap();
        assert!(store.has_block_state(&state_block).unwrap());

        // The first opening of the block's state signals, then waits to be released, for long
        // enough that a release sent from the runtime's only thread arrives only if that thread
        // is free meanwhile.
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_tx = Mutex::new(Some(entered_tx));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let released_in_time = Arc::new(AtomicBool::new(false));
        let held_root = state_block.state_root;
        backend.set_snapshot_open_hook(Some(Arc::new({
            let released_in_time = Arc::clone(&released_in_time);
            move |root| {
                if root != held_root {
                    return;
                }
                let Some(entered_tx) = entered_tx.lock().unwrap().take() else {
                    return;
                };
                let _ = entered_tx.send(());
                let released = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5));
                released_in_time.store(released.is_ok(), Ordering::SeqCst);
            }
        })));

        let context = crate::test_utils::context_without_p2p(store.clone());
        let account = format!("{:#x}", Address::repeat_byte(0xe7));
        let missing = "0x00000000000000000000000000000000000000aa";
        let requests = vec![
            rpc_request(1, "eth_getBalance", json!([account, "0x5"])),
            rpc_request(2, "eth_getTransactionCount", json!([account, "0x5"])),
            rpc_request(3, "eth_getBalance", json!([missing, "0x5"])),
        ];
        let reads = tokio::spawn({
            let context = context.clone();
            let requests = requests.clone();
            async move { BatchAccountReads::read(&requests, &context).await }
        });
        entered_rx.await.unwrap();
        // Another task runs on the runtime's only thread while the state is being pinned.
        let other = tokio::spawn(async {
            tokio::task::yield_now().await;
            7
        });
        assert_eq!(other.await.unwrap(), 7);
        release_tx.send(()).unwrap();
        let reads = reads.await.unwrap();
        backend.set_snapshot_open_hook(None);
        assert!(
            released_in_time.load(Ordering::SeqCst),
            "the state was pinned off the runtime's only thread"
        );

        for request in &requests {
            let alone = crate::rpc::serve_public_request(request, &context)
                .await
                .into_vec();
            let (answer, _) = reads.answer(request).expect("the batch read the account");
            assert!(answer.is_ok(), "{:?}", answer.as_ref().err());
            assert_eq!(
                crate::response::response_parts(&request.id, answer).into_vec(),
                alone
            );
        }
        let balance = reads.answer(&requests[0]).unwrap().0.unwrap();
        let RpcOutput::Raw(balance) = balance else {
            panic!("a balance is served raw");
        };
        assert_eq!(&balance[..], br#""0x5""#);
    }

    /// Called on the reading thread with the table a read is about to read.
    type BeforeRead = Arc<dyn Fn(&'static str) + Send + Sync>;

    /// Which thread each read of a [`ReadThreadsBackend`] ran on, and the table read when the
    /// read names one.
    #[derive(Default)]
    struct ReadLog {
        reads: Mutex<Vec<(Option<&'static str>, ThreadId)>>,
        before_read: Mutex<Option<BeforeRead>>,
    }

    impl ReadLog {
        fn record(&self, table: Option<&'static str>) {
            let thread = std::thread::current().id();
            self.reads.lock().unwrap().push((table, thread));
            let before_read = self.before_read.lock().unwrap().clone();
            if let (Some(before_read), Some(table)) = (before_read, table) {
                before_read(table);
            }
        }

        /// The reads recorded since the last call.
        fn take(&self) -> Vec<(Option<&'static str>, ThreadId)> {
            std::mem::take(&mut *self.reads.lock().unwrap())
        }

        fn set_before_read(&self, before_read: Option<BeforeRead>) {
            *self.before_read.lock().unwrap() = before_read;
        }
    }

    /// An in-memory backend that records its reads, those of its read views included.
    struct ReadThreadsBackend {
        inner: InMemoryBackend,
        log: Arc<ReadLog>,
    }

    impl ReadThreadsBackend {
        fn open() -> Arc<Self> {
            Arc::new(Self {
                inner: InMemoryBackend::open().unwrap(),
                log: Arc::default(),
            })
        }
    }

    impl std::fmt::Debug for ReadThreadsBackend {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("ReadThreadsBackend")
        }
    }

    struct ReadThreadsView {
        inner: Arc<dyn StorageReadView>,
        log: Arc<ReadLog>,
    }

    impl StorageReadView for ReadThreadsView {
        fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
            self.log.record(Some(table));
            self.inner.get(table, key)
        }

        fn prefix_iterator(
            &self,
            table: &'static str,
            prefix: &[u8],
        ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
            self.log.record(Some(table));
            self.inner.prefix_iterator(table, prefix)
        }

        fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
            self.log.record(Some(table));
            self.inner.first_key(table)
        }

        fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
            self.log.record(Some(table));
            self.inner.last_key(table)
        }
    }

    impl StorageBackend for ReadThreadsBackend {
        fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
            self.inner.clear_table(table)
        }

        fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
            self.log.record(None);
            Ok(Arc::new(ReadThreadsView {
                inner: self.inner.begin_read()?,
                log: Arc::clone(&self.log),
            }))
        }

        fn get_pinned_with(
            &self,
            table: &'static str,
            key: &[u8],
            f: &mut dyn FnMut(&[u8]),
        ) -> Result<bool, StoreError> {
            self.log.record(Some(table));
            self.inner.get_pinned_with(table, key, f)
        }

        fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
            self.inner.begin_write()
        }

        fn begin_locked(
            &self,
            table_name: &'static str,
        ) -> Result<Box<dyn StorageLockedView + 'static>, StoreError> {
            self.inner.begin_locked(table_name)
        }

        fn create_checkpoint(&self, path: &std::path::Path) -> Result<(), StoreError> {
            self.inner.create_checkpoint(path)
        }
    }

    /// A batch's shared account reads, `eth_getStorageValues` and `eth_getProof` SHALL read
    /// nothing from the database on the async worker, the header of a block no longer in
    /// memory included, whether a hash or a number names it, and SHALL answer from that block.
    #[tokio::test(flavor = "current_thread")]
    async fn state_reads_read_their_block_header_off_the_async_worker() {
        use ethrex_common::types::{Block, BlockBody, Genesis};

        let backend = ReadThreadsBackend::open();
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::from_backend_for_test(backend.clone(), dir.path()).unwrap();
        let genesis: Genesis =
            serde_json::from_str(include_str!("../../../../fixtures/genesis/l1.json")).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        // Blocks that keep the genesis state, so every one of them has the same answers.
        let mut head = store.get_block_header(0).unwrap().unwrap();
        let mut hashes = vec![head.hash()];
        for number in 1..=3 {
            head = BlockHeader {
                hash: Default::default(),
                parent_hash: head.hash(),
                number,
                ..head
            };
            let hash = head.hash();
            store
                .add_block(Block::new(head.clone(), BlockBody::default()))
                .await
                .unwrap();
            store
                .forkchoice_update(vec![], number, hash, None, None)
                .await
                .unwrap();
            hashes.push(hash);
        }
        store.wait_for_persistence_idle().await.unwrap();
        drop(store);

        let funded = "0x0000000000000000000000000000000000000000";
        let hash = format!("{:#x}", hashes[1]);
        let account_reads = |block: &str| {
            vec![
                rpc_request(1, "eth_getBalance", json!([funded, block])),
                rpc_request(2, "eth_getTransactionCount", json!([funded, block])),
            ]
        };
        let storage_values = |block: &str| {
            let slots = json!({funded: ["0x0", "0x1"]});
            vec![rpc_request(
                1,
                "eth_getStorageValues",
                json!([slots, block]),
            )]
        };
        let proof = |block: &str| {
            vec![rpc_request(
                1,
                "eth_getProof",
                json!([funded, ["0x0"], block]),
            )]
        };
        for (requests, at_head) in [
            (account_reads(&hash), account_reads("latest")),
            (account_reads("0x1"), account_reads("latest")),
            (storage_values(&hash), storage_values("latest")),
            (storage_values("0x1"), storage_values("latest")),
            (proof(&hash), proof("latest")),
            (proof("0x1"), proof("latest")),
        ] {
            // A store opened anew holds no header but the head's in memory.
            let store = Store::from_backend_for_test(backend.clone(), dir.path()).unwrap();
            store.load_initial_state().await.unwrap();
            assert_eq!(store.get_latest_block_number().unwrap(), 3);
            let context = crate::test_utils::context_without_p2p(store);
            let label = format!("{} at {:?}", requests[0].method, requests[0].params);

            backend.log.take();
            let batch = BatchAccountReads::read(&requests, &context).await;
            let mut answers = Vec::new();
            for request in &requests {
                answers.push(match batch.answer(request) {
                    Some((answer, _)) => {
                        crate::response::response_parts(&request.id, answer).into_vec()
                    }
                    None => crate::rpc::serve_public_request(request, &context)
                        .await
                        .into_vec(),
                });
            }
            let reads = backend.log.take();
            assert!(
                reads.iter().any(|(table, _)| *table == Some(HEADERS)),
                "{label}: the header is read from the database"
            );
            let worker = std::thread::current().id();
            let on_worker: Vec<_> = reads
                .iter()
                .filter(|(_, thread)| *thread == worker)
                .collect();
            assert!(on_worker.is_empty(), "{label}: {on_worker:?}");

            assert_eq!(batch.blocks.is_empty(), requests.len() == 1, "{label}");
            for (request, answer) in at_head.iter().zip(answers) {
                let expected = crate::rpc::serve_public_request(request, &context)
                    .await
                    .into_vec();
                let answer = String::from_utf8(answer).unwrap();
                assert!(answer.contains("\"result\""), "{label}: {answer}");
                assert_eq!(answer, String::from_utf8(expected).unwrap(), "{label}");
            }
        }
    }

    /// `eth_getProof`, `eth_getStorageValues` and a batch's shared account reads SHALL resolve
    /// the block they name once their turn to run comes. When a reorg lands while they wait for
    /// it, they SHALL answer from the block that each tag, number or hash names after the reorg,
    /// never from the one that is now at the height a tag stood for before it.
    #[test]
    fn state_reads_resolve_their_block_once_their_turn_comes() {
        use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
        use ethrex_common::types::{
            Block, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis, Withdrawal,
        };
        use ethrex_storage::EngineType;
        use std::time::Duration;

        // The reads have a single blocking thread to run on. The chain moves on another runtime.
        let chain = tokio::runtime::Runtime::new().unwrap();
        let rpc = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();

        let genesis: Genesis = serde_json::from_str(crate::test_utils::TEST_GENESIS).unwrap();
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        chain.block_on(store.add_initial_state(genesis)).unwrap();
        let blockchain = Blockchain::default_with_store(store.clone());
        // Every block leaves a balance of `recipient` and a beacon root of its own.
        let recipient = Address::from_low_u64_be(0xfeed);
        let extend = |parent: &BlockHeader, amount: u64| {
            let args = BuildPayloadArgs {
                parent: parent.hash(),
                timestamp: parent.timestamp + 12,
                fee_recipient: Address::zero(),
                random: H256::zero(),
                withdrawals: Some(vec![Withdrawal {
                    index: parent.number,
                    validator_index: 0,
                    address: recipient,
                    amount,
                }]),
                beacon_root: Some(H256::from_low_u64_be(amount)),
                slot_number: None,
                version: 3,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
            };
            let template = create_payload(&args, &store, Bytes::new()).unwrap();
            let block: Block = blockchain.build_payload(template).unwrap().payload;
            blockchain.add_block(block.clone()).unwrap();
            block.header
        };
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let shared = extend(&genesis, 1);
        let old_2 = extend(&shared, 2);
        let old_3 = extend(&old_2, 3);
        let new_2 = extend(&shared, 12);
        let new_3 = extend(&new_2, 13);
        let new_4 = extend(&new_3, 14);
        let make_canonical =
            |blocks: &[&BlockHeader], safe: &BlockHeader, finalized: &BlockHeader| {
                let head = blocks.last().unwrap();
                let hashes = blocks.iter().map(|b| (b.number, b.hash())).collect();
                chain
                    .block_on(store.forkchoice_update(
                        hashes,
                        head.number,
                        head.hash(),
                        Some(safe.number),
                        Some(finalized.number),
                    ))
                    .unwrap();
            };
        make_canonical(&[&shared, &old_2, &old_3], &old_2, &genesis);

        let test_context = crate::test_utils::context_without_p2p(store.clone());
        let context = (*test_context).clone();
        let beacon_roots = "0x000f3df6d732807ef1319fb7b8bb8522d0beac02";
        let root_slots: Vec<String> = [&shared, &new_2, &new_3, &new_4]
            .iter()
            .map(|header| format!("{:#x}", header.timestamp % 8191 + 8191))
            .collect();
        let proof =
            |block: &str| rpc_request(1, "eth_getProof", json!([recipient, ["0x1"], block]));
        let storage_values = |block: &str| {
            let slots = json!({beacon_roots: root_slots});
            rpc_request(1, "eth_getStorageValues", json!([slots, block]))
        };
        let account_reads = |block: &str| {
            [
                rpc_request(1, "eth_getBalance", json!([recipient, block])),
                rpc_request(1, "eth_getTransactionCount", json!([recipient, block])),
            ]
        };
        let hash = |header: &BlockHeader| format!("{:#x}", header.hash());
        // What names a block, and the block it names after the reorg. `safe` comes first, for
        // its reads to be the first to have a permit.
        let named = [
            ("safe".to_owned(), &shared),
            ("finalized".to_owned(), &shared),
            ("earliest".to_owned(), &genesis),
            ("latest".to_owned(), &new_4),
            ("pending".to_owned(), &new_4),
            ("0x2".to_owned(), &new_2),
            (hash(&old_2), &old_2),
        ];

        let (running_tx, running_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        rpc.spawn_blocking(move || {
            running_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        running_rx.recv().unwrap();
        let mut batches = Vec::new();
        let mut alone = Vec::new();
        for (block, expected) in &named {
            // No batch shares reads of the pending block.
            if block != "pending" {
                let requests = account_reads(block);
                let context = context.clone();
                let reads =
                    rpc.spawn(async move { BatchAccountReads::read(&requests, &context).await });
                batches.push((block, expected, reads));
            }
            for (request, by_hash) in [
                (proof(block), proof(&hash(expected))),
                (storage_values(block), storage_values(&hash(expected))),
            ] {
                let context = context.clone();
                let served = rpc.spawn(async move {
                    crate::rpc::serve_public_request(&request, &context)
                        .await
                        .into_vec()
                });
                alone.push((block, by_hash, served));
            }
        }
        std::thread::sleep(Duration::from_millis(200));
        assert!(batches.iter().all(|(_, _, reads)| !reads.is_finished()));
        assert!(alone.iter().all(|(_, _, served)| !served.is_finished()));
        // The safe block moves back, and another block takes the height it was at.
        make_canonical(&[&new_2, &new_3, &new_4], &shared, &shared);
        release_tx.send(()).unwrap();

        let serve = |request: &RpcRequest| {
            let answer = rpc.block_on(crate::rpc::serve_public_request(request, &context));
            let answer = String::from_utf8(answer.into_vec()).unwrap();
            assert!(answer.contains("\"result\""), "{answer}");
            answer
        };
        for (block, by_hash, served) in alone {
            let answer = String::from_utf8(rpc.block_on(served).unwrap()).unwrap();
            assert_eq!(answer, serve(&by_hash), "{} at {block}", by_hash.method);
        }
        for (block, expected, reads) in batches {
            let reads = rpc.block_on(reads).unwrap();
            let by_hash = account_reads(&hash(expected));
            for (request, by_hash) in account_reads(block).iter().zip(&by_hash) {
                let (answer, _) = reads.answer(request).expect("the batch read the account");
                let answer = crate::response::response_parts(&request.id, answer).into_vec();
                assert_eq!(
                    String::from_utf8(answer).unwrap(),
                    serve(by_hash),
                    "{} at {block}",
                    request.method
                );
            }
        }
        // The answers tell the new safe block from the one now where the old one was.
        for request in [&proof as &dyn Fn(&str) -> RpcRequest, &storage_values] {
            assert_ne!(
                serve(&request(&hash(&shared))),
                serve(&request(&hash(&new_2)))
            );
        }
    }

    /// The number a tag stands for and the header at that number SHALL be read as of one
    /// forkchoice update: when a reorg that moves the safe block back commits between the two
    /// reads, the header SHALL be the new safe block's.
    #[test]
    fn a_tag_and_its_header_are_read_as_of_one_forkchoice_update() {
        use ethrex_common::types::{Block, BlockBody, Genesis};

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let backend = ReadThreadsBackend::open();
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::from_backend_for_test(backend.clone(), dir.path()).unwrap();
        let genesis: Genesis = serde_json::from_str(crate::test_utils::TEST_GENESIS).unwrap();
        runtime.block_on(store.add_initial_state(genesis)).unwrap();
        let extend = |parent: &BlockHeader, timestamp: u64| {
            let header = BlockHeader {
                hash: Default::default(),
                parent_hash: parent.hash(),
                number: parent.number + 1,
                timestamp,
                ..parent.clone()
            };
            let block = Block::new(header.clone(), BlockBody::default());
            runtime.block_on(store.add_block(block)).unwrap();
            header
        };
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let shared = extend(&genesis, genesis.timestamp + 1);
        let old_2 = extend(&shared, shared.timestamp + 1);
        let old_3 = extend(&old_2, old_2.timestamp + 1);
        let new_2 = extend(&shared, shared.timestamp + 2);
        let new_3 = extend(&new_2, new_2.timestamp + 1);
        let hashes =
            |blocks: &[&BlockHeader]| blocks.iter().map(|b| (b.number, b.hash())).collect();
        runtime
            .block_on(store.forkchoice_update(
                hashes(&[&shared, &old_2, &old_3]),
                3,
                old_3.hash(),
                Some(2),
                None,
            ))
            .unwrap();
        runtime.block_on(store.wait_for_persistence_idle()).unwrap();
        drop(store);

        // A store opened anew reads both the number and the canonical hash from the database.
        let store = Store::from_backend_for_test(backend.clone(), dir.path()).unwrap();
        runtime.block_on(store.load_initial_state()).unwrap();
        let reader = std::thread::current().id();
        let reorg = Mutex::new(Some((hashes(&[&new_2, &new_3]), new_3.hash())));
        let handle = runtime.handle().clone();
        backend.log.set_before_read(Some(Arc::new({
            let store = store.clone();
            move |table| {
                if table != CANONICAL_BLOCK_HASHES || std::thread::current().id() != reader {
                    return;
                }
                let Some((hashes, head)) = reorg.lock().unwrap().take() else {
                    return;
                };
                let update = store.forkchoice_update(hashes, 3, head, Some(1), None);
                std::thread::scope(|scope| {
                    scope.spawn(|| handle.block_on(update).unwrap());
                });
            }
        })));
        let safe = BlockIdentifierOrHash::Identifier(BlockIdentifier::Tag(BlockTag::Safe));
        let header = safe.resolve_block_header_sync(&store).unwrap().unwrap();
        backend.log.set_before_read(None);
        assert_eq!(store.get_latest_block_header().hash(), new_3.hash());
        assert_eq!((header.number, header.hash()), (1, shared.hash()));
    }

    /// `eth_getStorageValues` and `eth_getProof` requests abandoned mid-read SHALL keep their
    /// build permit and their pause of warm-start until the read ends, and
    /// `eth_getStorageValues` SHALL neither read the slots it has left nor go through the
    /// accounts it has left, those that name no slots included.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abandoned_state_reads_hold_their_permit_and_pause_until_they_end() {
        use ethrex_common::types::{Genesis, GenesisAccount};
        use std::time::Duration;

        const SLOTS: u64 = 64;
        let contract = Address::from_low_u64_be(0xabcd);
        let mut genesis: Genesis = serde_json::from_str(crate::test_utils::TEST_GENESIS).unwrap();
        genesis.alloc.insert(
            contract,
            GenesisAccount {
                code: Default::default(),
                storage: (0..SLOTS)
                    .map(|slot| (slot.into(), (slot + 1).into()))
                    .collect(),
                balance: U256::zero(),
                nonce: 1,
            },
        );
        let backend = ReadThreadsBackend::open();
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::from_backend_for_test(backend.clone(), dir.path()).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let test_context = crate::test_utils::context_without_p2p(store);
        let warm_start_dir = tempfile::tempdir().unwrap();
        let context = with_warm_start_worker(&test_context, warm_start_dir.path());

        // Reads of a slot made by a request: the store's own threads run on no runtime.
        let is_slot = |table| matches!(table, STORAGE_TRIE_NODES | STORAGE_FLATKEYVALUE);
        let permits = || context.result_cache.available_build_permits();
        let before = permits();
        let slots: Vec<String> = (0..SLOTS).map(|slot| format!("{slot:#x}")).collect();
        let contract = format!("{contract:#x}");
        let storage_values = rpc_request(1, "eth_getStorageValues", json!([{&contract: slots}]));
        let proof = rpc_request(1, "eth_getProof", json!([contract, slots]));
        for request in [&storage_values, &proof] {
            let method = &request.method;
            assert!(!context.blockchain.is_foreground_busy(), "{method}");
            // The first read of a slot waits to be released.
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let gate = Mutex::new(Some((entered_tx, release_rx)));
            backend.log.set_before_read(Some(Arc::new(move |table| {
                if !is_slot(table) || tokio::runtime::Handle::try_current().is_err() {
                    return;
                }
                let Some((entered_tx, release_rx)) = gate.lock().unwrap().take() else {
                    return;
                };
                entered_tx.send(std::thread::current().id()).unwrap();
                let _ = release_rx.recv();
            })));
            let mut served = tokio::spawn({
                let context = context.clone();
                let request = request.clone();
                async move { crate::rpc::serve_public_request(&request, &context).await }
            });
            let reader = tokio::select! {
                reader = entered_rx => reader.unwrap(),
                answer = &mut served => {
                    let answer = String::from_utf8(answer.unwrap().into_vec()).unwrap();
                    panic!("{method} answered before it read a slot: {answer}");
                }
                _ = tokio::time::sleep(Duration::from_secs(10)) => {
                    panic!("{method} neither read a slot nor answered");
                }
            };
            served.abort();
            assert!(served.await.unwrap_err().is_cancelled(), "{method}");
            assert_eq!(permits(), before - 1, "{method} keeps its permit");
            assert!(context.blockchain.is_foreground_busy(), "{method}: pause");

            backend.log.take();
            release_tx.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while permits() != before {
                assert!(Instant::now() < deadline, "{method}: the permit comes back");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(
                !context.blockchain.is_foreground_busy(),
                "{method}: the pause ends with the read"
            );
            backend.log.set_before_read(None);
            if std::ptr::eq(request, &storage_values) {
                let slot_reads = |reads: Vec<(Option<&'static str>, ThreadId)>| {
                    let reads = reads
                        .into_iter()
                        .filter(|(table, _)| table.is_some_and(is_slot));
                    reads.map(|(_, thread)| thread).collect::<Vec<_>>()
                };
                let abandoned = slot_reads(backend.log.take());
                let abandoned = abandoned.iter().filter(|&&thread| thread == reader).count();
                assert!((abandoned as u64) < SLOTS / 4, "{abandoned} reads");
                // Served in full, the request reads the database for nearly every slot.
                let answer = crate::rpc::serve_public_request(request, &context).await;
                let answer = String::from_utf8(answer.into_vec()).unwrap();
                assert!(answer.contains("\"result\""), "{answer}");
                let complete = slot_reads(backend.log.take()).len();
                assert!(complete as u64 >= SLOTS / 2, "{complete} reads");
            }
        }

        // Cancelled once past the only account that names a slot.
        let latest = BlockIdentifierOrHash::default();
        let state = resolve_state(&context.storage, &context.blockchain, &latest).unwrap();
        let cancelled = AtomicBool::new(false);
        let mut accounts = 0;
        let slots = [vec![H256::zero()], vec![], vec![], vec![]];
        let requests = slots.into_iter().map(|slots| {
            accounts += 1;
            cancelled.store(accounts > 1, Ordering::Release);
            (Address::from_low_u64_be(accounts), slots)
        });
        let error = read_storage_values(&state, requests, &cancelled).unwrap_err();
        assert_eq!(error.to_string(), state_read_cancelled().to_string());
        assert_eq!(accounts, 2, "no account is gone through once cancelled");
    }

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

    /// `eth_getCode` SHALL return a contract's bytecode exactly as deployed, read from disk
    /// and again once the executable code sits in the bytecode cache, and `0x` for an account
    /// without code and for an absent one, from the typed and the raw handler alike.
    #[tokio::test]
    async fn get_code_returns_the_deployed_bytes() {
        use crate::test_utils::{TEST_GENESIS, default_context_with_storage};
        use crate::types::block_identifier::BlockIdentifier;
        use ethrex_common::types::{Genesis, GenesisAccount};
        use ethrex_storage::{EngineType, Store};

        let contract = Address::repeat_byte(0xc0);
        let without_code = Address::repeat_byte(0xe0);
        let absent = Address::repeat_byte(0xab);
        // A `JUMPDEST` byte inside a `PUSH1` immediate, then a real one.
        let code = bytes::Bytes::from_static(&[0x60, 0x5b, 0x5b, 0x00]);
        let mut genesis: Genesis = serde_json::from_str(TEST_GENESIS).unwrap();
        genesis.alloc.insert(
            contract,
            GenesisAccount {
                code: code.clone(),
                storage: Default::default(),
                balance: U256::zero(),
                nonce: 1,
            },
        );
        genesis.alloc.insert(
            without_code,
            GenesisAccount {
                code: Default::default(),
                storage: Default::default(),
                balance: U256::one(),
                nonce: 0,
            },
        );
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let context = default_context_with_storage(store).await;
        async fn code_of(context: &RpcApiContext, address: Address) -> Value {
            let request = GetCodeRequest {
                address,
                block: BlockIdentifierOrHash::Identifier(BlockIdentifier::Tag(BlockTag::Latest)),
            };
            let typed = request.handle(context.clone()).await.unwrap();
            let RpcOutput::Raw(raw) = request.handle_raw(context).await.unwrap() else {
                panic!("expected raw code output");
            };
            assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), typed);
            typed
        }

        let deployed = json!(format!("0x{}", hex::encode(&code)));
        assert_eq!(code_of(&context, contract).await, deployed);
        context
            .storage
            .get_account_code(ethrex_common::utils::keccak(&code))
            .unwrap()
            .expect("the contract's code is stored");
        assert_eq!(code_of(&context, contract).await, deployed);
        for address in [without_code, absent] {
            assert_eq!(code_of(&context, address).await, json!("0x"));
        }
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

    /// A pending tx after a nonce gap cannot be in the pending block, so `pending` stops at
    /// the gap, and moves past it once the gap is filled.
    #[tokio::test]
    async fn pending_nonce_stops_at_a_nonce_gap() {
        let address = Address::from_low_u64_be(0xabcd);
        let context = context_with_account_nonce(address, 0x59).await;
        for (nonce, expected) in [
            (0x5b, "0x59"),
            (0x59, "0x5a"),
            (0x5d, "0x5a"),
            (0x5a, "0x5c"),
        ] {
            stale_mempool_tx(address, nonce, &context);
            let pending = nonce_request(address, BlockTag::Pending)
                .handle(context.clone())
                .await
                .unwrap();
            assert_eq!(pending, json!(expected), "after adding nonce {nonce:#x}");
        }
    }

    /// Makes canonical a block on top of `context`'s head whose state gives `address` the
    /// nonce `nonce`.
    async fn add_block_with_account_nonce(context: &RpcApiContext, address: Address, nonce: u64) {
        use ethrex_common::types::{AccountInfo, AccountUpdate, Block, BlockBody};
        use ethrex_storage::UpdateBatch;

        let storage = &context.storage;
        let parent = storage.get_latest_block_header();
        let update = AccountUpdate {
            address,
            info: Some(AccountInfo {
                nonce,
                ..Default::default()
            }),
            ..Default::default()
        };
        let state = storage
            .apply_account_updates_batch(parent.hash(), &[update])
            .unwrap()
            .unwrap();
        let header = BlockHeader {
            parent_hash: parent.hash(),
            number: parent.number + 1,
            state_root: state.state_trie_hash,
            timestamp: parent.timestamp + 12,
            ..Default::default()
        };
        let block = Block::new(header, BlockBody::default());
        let (number, hash) = (block.header.number, block.hash());
        storage
            .store_block_updates(UpdateBatch {
                account_updates: state.state_updates,
                storage_updates: state.storage_updates,
                wiped_storages: state.wiped_storages,
                receipts: vec![(hash, vec![])],
                blocks: vec![block],
                code_updates: state.code_updates,
                commit_depth: Some(0),
                wait_for_flush: true,
            })
            .unwrap();
        storage
            .forkchoice_update(vec![(number, hash)], number, hash, None, None)
            .await
            .unwrap();
    }

    /// A stored pending height that lags behind the head does not take `pending` back to that
    /// block's nonce: it counts from the latest block, and still moves past it with the pool.
    #[tokio::test]
    async fn pending_nonce_counts_from_latest_behind_a_stale_pending_height() {
        let address = Address::from_low_u64_be(0xabcd);
        let context = context_with_account_nonce(address, 5).await;
        add_block_with_account_nonce(&context, address, 7).await;
        context
            .storage
            .update_pending_block_number(0)
            .await
            .unwrap();
        let count = async |tag| {
            nonce_request(address, tag)
                .handle(context.clone())
                .await
                .unwrap()
        };
        assert_eq!(count(BlockTag::Earliest).await, json!("0x5"));
        assert_eq!(count(BlockTag::Latest).await, json!("0x7"));
        assert_eq!(count(BlockTag::Pending).await, json!("0x7"));

        // 5 is already in the chain and 10 is after a gap.
        for nonce in [5, 7, 8, 10] {
            stale_mempool_tx(address, nonce, &context);
        }
        assert_eq!(count(BlockTag::Pending).await, json!("0x9"));
        assert_eq!(count(BlockTag::Latest).await, json!("0x7"));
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
            Err(RpcErr::InvalidParams(ref msg)) if msg.contains("too many storage keys")
        ));
    }

    /// The cap is applied while the keys are read: a list that reaches it and goes on is
    /// refused at the next element, whatever that element is. A length check made after
    /// reading every key would answer this list's non-string element with "invalid type".
    #[test]
    fn get_proof_parse_refuses_keys_past_the_cap_while_reading_them() {
        let mut keys = vec![json!("0x"); MAX_PROOF_STORAGE_KEYS];
        keys.push(json!(1));
        assert!(matches!(
            GetProofRequest::parse(&proof_params(json!(keys))),
            Err(RpcErr::InvalidParams(ref msg)) if msg.contains("too many storage keys")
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
            let RpcOutput::Raw(raw) = request.clone().prove_raw(&context).await.unwrap() else {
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

    /// The raw JSON `eth_getProof` serves for `request`.
    #[cfg(feature = "ethrexdb")]
    async fn served_proof(request: &GetProofRequest, context: &RpcApiContext) -> Vec<u8> {
        let RpcOutput::Raw(raw) = request.clone().prove_raw(context).await.unwrap() else {
            panic!("expected a serialized result");
        };
        assert_eq!(
            serde_json::from_slice::<Value>(&raw).unwrap(),
            request.handle(context.clone()).await.unwrap(),
            "raw and tree answers agree"
        );
        raw.to_vec()
    }

    /// On EthrexDB, `eth_getProof` SHALL serve, byte for byte, the JSON a store holding the
    /// same state as trie nodes serves: for one slot, 64 slots, repeated slots, an absent
    /// account, an account asked for no slots, and the state of a block before the head.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn ethrexdb_proofs_are_the_json_of_trie_proofs() {
        use ethrex_blockchain::Blockchain;
        use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
        use ethrex_common::types::{
            DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis, GenesisAccount, Withdrawal,
        };
        use ethrex_storage::{EngineType, Store};

        let contract = Address::from_low_u64_be(0xc0de);
        let funded = Address::from_low_u64_be(0xfeed);
        let mut genesis: Genesis =
            serde_json::from_str(include_str!("../../../../fixtures/genesis/l1.json")).unwrap();
        genesis.alloc.insert(
            contract,
            GenesisAccount {
                code: bytes::Bytes::from_static(&[0x00]),
                // Slots 1..=80 set, so some of the 64 asked are present and some absent.
                storage: (1..=80u64)
                    .map(|slot| (U256::from(slot), U256::from(slot * 3)))
                    .collect(),
                balance: U256::from(5),
                nonce: 1,
            },
        );
        genesis.alloc.insert(
            funded,
            GenesisAccount {
                code: bytes::Bytes::new(),
                storage: Default::default(),
                balance: U256::from(10u64).pow(U256::from(18u64)),
                nonce: 0,
            },
        );
        let mut trie_store = Store::new("", EngineType::InMemory).unwrap();
        trie_store.add_initial_state(genesis.clone()).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut ethrexdb_store = Store::new(dir.path(), EngineType::EthrexDbHybrid).unwrap();
        assert!(ethrexdb_store.is_inline_merkle_v2());
        ethrexdb_store.add_initial_state(genesis).await.unwrap();

        // A block paying the contract a withdrawal moves the head's state past genesis.
        let genesis_header = trie_store.get_block_header(0).unwrap().unwrap();
        let args = BuildPayloadArgs {
            parent: genesis_header.hash(),
            timestamp: genesis_header.timestamp + 12,
            fee_recipient: Address::zero(),
            random: H256::zero(),
            withdrawals: Some(vec![Withdrawal {
                index: 0,
                validator_index: 0,
                address: contract,
                amount: 7,
            }]),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 3,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let template = create_payload(&args, &trie_store, bytes::Bytes::new()).unwrap();
        let block = Blockchain::default_with_store(trie_store.clone())
            .build_payload(template)
            .unwrap()
            .payload;
        assert_ne!(block.header.state_root, genesis_header.state_root);
        for store in [&trie_store, &ethrexdb_store] {
            Blockchain::default_with_store(store.clone())
                .add_block(block.clone())
                .unwrap();
            store
                .forkchoice_update(vec![], 1, block.hash(), None, None)
                .await
                .unwrap();
        }
        let trie_context = crate::test_utils::context_without_p2p(trie_store);
        let ethrexdb_context = crate::test_utils::context_without_p2p(ethrexdb_store);

        let genesis_block = || {
            BlockIdentifierOrHash::Identifier(
                crate::types::block_identifier::BlockIdentifier::Number(0),
            )
        };
        let sixty_four: Vec<String> = (0..64u64).map(|slot| format!("{:#x}", slot * 2)).collect();
        let sixty_four: Vec<&str> = sixty_four.iter().map(String::as_str).collect();
        let key_64 = "0x0000000000000000000000000000000000000000000000000000000000000003";
        let requests = [
            proof_request(contract, &["0x1"], latest()),
            proof_request(contract, &sixty_four, latest()),
            proof_request(contract, &[key_64, "0x3", "0x", key_64, "0x99"], latest()),
            proof_request(Address::from_low_u64_be(0xdead), &["0x5", "0x5"], latest()),
            proof_request(funded, &[], latest()),
            proof_request(contract, &[], latest()),
            proof_request(contract, &sixty_four, genesis_block()),
            proof_request(funded, &["0x1"], genesis_block()),
        ];
        for (index, request) in requests.iter().enumerate() {
            let served = served_proof(request, &ethrexdb_context).await;
            assert_eq!(
                served,
                served_proof(request, &trie_context).await,
                "request {index}"
            );
        }
        // The withdrawal changed the contract's account between the two states.
        let at = |block| proof_request(contract, &["0x1"], block);
        assert_ne!(
            served_proof(&at(latest()), &ethrexdb_context).await,
            served_proof(&at(genesis_block()), &ethrexdb_context).await
        );
    }

    /// On EthrexDB, `eth_getProof` SHALL open the state it proves only once it holds a build
    /// permit: a request waiting for one pins no state, so a checkpoint that takes the state
    /// out of the database meanwhile leaves the request to find it gone, where a view opened
    /// before the wait would still have proved it.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test(flavor = "multi_thread")]
    async fn ethrexdb_proof_requests_waiting_for_a_permit_pin_no_state() {
        use ethrex_blockchain::Blockchain;
        use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
        use ethrex_common::types::{
            DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis, Withdrawal,
        };
        use ethrex_storage::{EngineType, Store};
        use std::time::Duration;

        let genesis: Genesis =
            serde_json::from_str(include_str!("../../../../fixtures/genesis/l1.json")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let blockchain = Blockchain::default_with_store(store.clone());
        let recipient = Address::from_low_u64_be(0xfeed);
        let mut parent = store.get_block_header(0).unwrap().unwrap();
        let mut blocks = Vec::new();
        for number in 1..=2u64 {
            let args = BuildPayloadArgs {
                parent: parent.hash(),
                timestamp: parent.timestamp + 12,
                fee_recipient: Address::zero(),
                random: H256::zero(),
                withdrawals: Some(vec![Withdrawal {
                    index: number,
                    validator_index: 0,
                    address: recipient,
                    amount: 7,
                }]),
                beacon_root: Some(H256::zero()),
                slot_number: None,
                version: 3,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
            };
            let template = create_payload(&args, &store, bytes::Bytes::new()).unwrap();
            let block = blockchain.build_payload(template).unwrap().payload;
            blockchain.add_block(block.clone()).unwrap();
            store
                .forkchoice_update(vec![], number, block.hash(), None, None)
                .await
                .unwrap();
            parent = block.header.clone();
            blocks.push(block);
        }
        let context = crate::test_utils::context_without_p2p(store.clone());

        let mut held = Vec::new();
        while let Ok(permit) = tokio::time::timeout(
            Duration::from_millis(50),
            context.result_cache.build_permit(),
        )
        .await
        {
            held.push(permit.unwrap());
        }
        assert!(!held.is_empty());
        let request = proof_request(
            recipient,
            &["0x1"],
            BlockIdentifierOrHash::Hash(blocks[0].hash()),
        );
        let waiting = tokio::spawn({
            let context = context.clone();
            async move { request.handle(context).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!waiting.is_finished(), "the request waits for a permit");

        store
            .checkpoint_inline_merkle_v2_through(blocks[1].hash())
            .unwrap();
        assert!(
            !store.has_block_state(&blocks[0].header).unwrap(),
            "the checkpoint took block 1's state out of the database"
        );
        drop(held);
        match waiting.await.unwrap() {
            Err(RpcErr::Internal(message) | RpcErr::PrunedHistoryUnavailable(message)) => {
                assert!(message.contains("state for block"), "{message}");
            }
            other => panic!("expected block 1's state to be gone, got {other:?}"),
        }
    }
}
