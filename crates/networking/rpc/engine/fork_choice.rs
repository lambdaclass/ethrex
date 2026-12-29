use ethrex_blockchain::{
    error::{ChainError, InvalidForkChoice},
    fork_choice::apply_fork_choice_with_deep_reorg_given_head_arc_with_deadline,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    H256,
    types::{BlockHeader, ELASTICITY_MULTIPLIER},
};
use ethrex_p2p::sync::SyncMode;
use ethrex_storage::Store;
use serde_json::{Value, value::RawValue};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::OwnedMutexGuard,
    time::{Instant, timeout_at},
};
use tracing::{debug, error, info, warn};

use crate::{
    engine::in_flight::{self, InFlightPayloads, InFlightState},
    rpc::{RpcApiContext, RpcHandler, TypedRpcHandler},
    subscription_manager::SubscriptionManagerProtocol,
    types::{
        fork_choice::{
            ForkChoiceResponse, ForkChoiceResponseSortedKeys, ForkChoiceState, PayloadAttributesV3,
            PayloadAttributesV4,
        },
        payload::PayloadStatus,
    },
    utils::RpcErr,
    utils::RpcRequest,
};

/// Parse a `custodyColumns` RPC param (16-byte little-endian hex string or null/absent).
///
/// Spec: `DATA|null` where DATA is a 0x-prefixed 16-byte hex string. The bytes
/// are little-endian (column `i` → byte `i/8`, bit `i%8`), matching geth's
/// `types.CustodyBitmap` so EL↔CL custody sets agree across clients.
/// Returns `Ok(None)` for JSON null or absent param.
///
/// A present but malformed value is `-32602: Invalid params`, which the Amsterdam
/// Engine API specification requires for `engine_forkchoiceUpdatedV4`.
pub(crate) fn parse_custody_columns(value: &RawValue) -> Result<Option<u128>, RpcErr> {
    let Some(hex_str) = serde_json::from_str::<Option<String>>(value.get())
        .map_err(|_| RpcErr::WrongParam("custodyColumns".into()))?
    else {
        return Ok(None);
    };
    let mut mask = [0u8; 16];
    // The width is checked first, so a value of any other length is not decoded.
    hex_str
        .strip_prefix("0x")
        .filter(|digits| digits.len() == 2 * mask.len())
        .and_then(|digits| hex::decode_to_slice(digits, &mut mask).ok())
        .ok_or_else(|| RpcErr::WrongParam("custodyColumns".into()))?;
    Ok(Some(u128::from_le_bytes(mask)))
}

/// Apply a custody column update received via `engine_forkchoiceUpdatedV4`.
///
/// Lock discipline: each mempool accessor takes its own short-lived guard;
/// no guard is held across the read+set sequence.
///
/// Direct p2p broadcast of updated availability is not reachable from
/// `RpcApiContext` (the context exposes a `PeerHandler` but not a channel to
/// push availability advertisements). The p2p layer picks up the new set on its
/// next announce/flush cycle via `mempool.get_custody_columns()`.
pub(crate) fn apply_custody_update(context: &RpcApiContext, custody_columns: Option<u128>) {
    let Some(new) = custody_columns else {
        // null / absent param — no custody change.
        return;
    };

    let mempool = &context.blockchain.mempool;

    // Read previous value with a short guard, then drop it before any further
    // mempool access (RwLock is not reentrant on std).
    let prev = match mempool.get_custody_columns() {
        Ok(v) => v,
        Err(e) => {
            warn!("apply_custody_update: failed to read custody_columns: {e}");
            return;
        }
    };

    if prev == new {
        // Identical — no-op.
        return;
    }

    let expanded = new & !prev; // bits added
    let contracted = prev & !new; // bits removed

    // Update the custody set; the p2p layer reads it on its next announce/flush
    // cycle. Cells for dropped columns are retained rather than pruned: pruning is
    // optional (execution-apis amsterdam.md, engine_forkchoiceUpdatedV4 §3.3.2) and
    // retaining them keeps us able to serve peers that already sampled us, so no
    // availability-fault window opens. The periodic mempool sweep still drops all
    // cells for txs that leave the pool.
    if let Err(e) = mempool.set_custody_columns(new) {
        warn!("apply_custody_update: failed to set custody_columns: {e}");
        return;
    }

    if expanded != 0 {
        // set_custody_columns bumped the mempool custody generation; the p2p
        // sweep re-samples already-pending blob txs for the new delta columns
        // (EIP MUST). Inert while sampling is off.
        debug!(
            expanded_mask = %format!("{expanded:#034x}"),
            "custody columns expanded; pending blob txs will be re-sampled for new columns",
        );
    }
    if contracted != 0 {
        debug!(
            contracted_mask = %format!("{contracted:#034x}"),
            "custody columns contracted; extra cells retained (column-level pruning deferred)",
        );
    }
}

#[derive(Debug)]
pub struct ForkChoiceUpdatedV1 {
    pub fork_choice_state: ForkChoiceState,
    pub payload_attributes: Option<PayloadAttributesV3>,
    /// Why the `payloadAttributes` parameter was rejected, when it was an object that did not
    /// decode. Answered with `-38003: Invalid payload attributes` once the forkchoice state
    /// has been applied (see [`reject_undecoded_payload_attributes`]).
    pub payload_attributes_error: Option<String>,
}

impl RpcHandler for ForkChoiceUpdatedV1 {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let (fork_choice_state, payload_attributes) = parse(params)?;
        let (payload_attributes, payload_attributes_error) =
            split_payload_attributes(payload_attributes);
        Ok(ForkChoiceUpdatedV1 {
            fork_choice_state,
            payload_attributes,
            payload_attributes_error,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        response_value(self.handle_typed(&context).await?)
    }
}

impl TypedRpcHandler for ForkChoiceUpdatedV1 {
    type Output = ForkChoiceResponseSortedKeys;

    async fn handle_typed(
        &self,
        context: &RpcApiContext,
    ) -> Result<ForkChoiceResponseSortedKeys, RpcErr> {
        let (new_head, mut response) = handle_forkchoice(
            &self.fork_choice_state,
            context.clone(),
            1,
            self.payload_attributes.is_some()
                || (self.payload_attributes_error.is_some()
                    && context.storage.instant_boot_status().is_some()),
        )
        .await?;
        reject_undecoded_payload_attributes(&new_head, &self.payload_attributes_error)?;
        if let (Some((head_block, fcu_guard, wait_deadline)), Some(attributes)) =
            (new_head, &self.payload_attributes)
        {
            reject_parent_beacon_block_root(attributes)?;
            let chain_config = context.storage.get_chain_config();
            if chain_config.is_cancun_activated(attributes.timestamp) {
                return Err(RpcErr::UnsupportedFork(
                    "forkChoiceV1 used to build Cancun payload".to_string(),
                ));
            }
            validate_attributes_v1(attributes, &head_block)?;
            // Keep `fcu_guard` across fast baseline reservation (preserving FCU arrival
            // order and deduplication), then drop `fcu_guard` inside `build_payload` BEFORE
            // awaiting blocking baseline finalization so a stalled baseline never queues
            // subsequent FCUs past `FORKCHOICE_WAIT_TIMEOUT`.
            let baseline_deadline = (Instant::now()
                + ethrex_blockchain::payload::INITIAL_BASELINE_BUILD_TIMEOUT)
                .min(wait_deadline);
            let payload_id = build_payload(
                attributes,
                context.clone(),
                &self.fork_choice_state,
                1,
                fcu_guard,
                baseline_deadline,
            )
            .await?;
            response.set_id(payload_id);
        }
        Ok(ForkChoiceResponseSortedKeys(response))
    }
}

#[derive(Debug)]
pub struct ForkChoiceUpdatedV2 {
    pub fork_choice_state: ForkChoiceState,
    pub payload_attributes: Option<PayloadAttributesV3>,
    /// Why the `payloadAttributes` parameter was rejected, when it was an object that did not
    /// decode. Answered with `-38003: Invalid payload attributes` once the forkchoice state
    /// has been applied (see [`reject_undecoded_payload_attributes`]).
    pub payload_attributes_error: Option<String>,
}

impl RpcHandler for ForkChoiceUpdatedV2 {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let (fork_choice_state, payload_attributes) = parse(params)?;
        let (payload_attributes, payload_attributes_error) =
            split_payload_attributes(payload_attributes);
        Ok(ForkChoiceUpdatedV2 {
            fork_choice_state,
            payload_attributes,
            payload_attributes_error,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        response_value(self.handle_typed(&context).await?)
    }
}

impl TypedRpcHandler for ForkChoiceUpdatedV2 {
    type Output = ForkChoiceResponseSortedKeys;

    async fn handle_typed(
        &self,
        context: &RpcApiContext,
    ) -> Result<ForkChoiceResponseSortedKeys, RpcErr> {
        let (new_head, mut response) = handle_forkchoice(
            &self.fork_choice_state,
            context.clone(),
            2,
            self.payload_attributes.is_some()
                || (self.payload_attributes_error.is_some()
                    && context.storage.instant_boot_status().is_some()),
        )
        .await?;
        reject_undecoded_payload_attributes(&new_head, &self.payload_attributes_error)?;
        if let (Some((head_block, fcu_guard, wait_deadline)), Some(attributes)) =
            (new_head, &self.payload_attributes)
        {
            reject_parent_beacon_block_root(attributes)?;
            let chain_config = context.storage.get_chain_config();
            if chain_config.is_cancun_activated(attributes.timestamp) {
                return Err(RpcErr::UnsupportedFork(
                    "forkChoiceV2 used to build Cancun payload".to_string(),
                ));
            } else if chain_config.is_shanghai_activated(attributes.timestamp) {
                validate_attributes_v2(attributes, &head_block)?;
            } else {
                validate_attributes_v2_pre_shanghai(attributes, &head_block)?;
            }
            let baseline_deadline = (Instant::now()
                + ethrex_blockchain::payload::INITIAL_BASELINE_BUILD_TIMEOUT)
                .min(wait_deadline);
            let payload_id = build_payload(
                attributes,
                context.clone(),
                &self.fork_choice_state,
                2,
                fcu_guard,
                baseline_deadline,
            )
            .await?;
            response.set_id(payload_id);
        }
        Ok(ForkChoiceResponseSortedKeys(response))
    }
}

#[derive(Debug)]
pub struct ForkChoiceUpdatedV3 {
    pub fork_choice_state: ForkChoiceState,
    pub payload_attributes: Option<PayloadAttributesV3>,
    /// Why the `payloadAttributes` parameter was rejected, when it was an object that did not
    /// decode. Answered with `-38003: Invalid payload attributes` once the forkchoice state
    /// has been applied (see [`reject_undecoded_payload_attributes`]).
    pub payload_attributes_error: Option<String>,
}

impl From<ForkChoiceUpdatedV3> for RpcRequest {
    fn from(val: ForkChoiceUpdatedV3) -> Self {
        RpcRequest::new(
            "engine_forkchoiceUpdatedV3",
            Some(vec![
                serde_json::json!(val.fork_choice_state),
                serde_json::json!(val.payload_attributes),
            ]),
        )
    }
}

impl RpcHandler for ForkChoiceUpdatedV3 {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let (fork_choice_state, payload_attributes) = parse(params)?;
        let (payload_attributes, payload_attributes_error) =
            split_payload_attributes(payload_attributes);
        Ok(ForkChoiceUpdatedV3 {
            fork_choice_state,
            payload_attributes,
            payload_attributes_error,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        response_value(self.handle_typed(&context).await?)
    }
}

impl TypedRpcHandler for ForkChoiceUpdatedV3 {
    type Output = ForkChoiceResponseSortedKeys;

    async fn handle_typed(
        &self,
        context: &RpcApiContext,
    ) -> Result<ForkChoiceResponseSortedKeys, RpcErr> {
        let (new_head, mut response) = handle_forkchoice(
            &self.fork_choice_state,
            context.clone(),
            3,
            self.payload_attributes.is_some()
                || (self.payload_attributes_error.is_some()
                    && context.storage.instant_boot_status().is_some()),
        )
        .await?;
        reject_undecoded_payload_attributes(&new_head, &self.payload_attributes_error)?;
        if let (Some((head_block, fcu_guard, wait_deadline)), Some(attributes)) =
            (new_head, &self.payload_attributes)
        {
            validate_attributes_v3(attributes, &head_block, context)?;
            let baseline_deadline = (Instant::now()
                + ethrex_blockchain::payload::INITIAL_BASELINE_BUILD_TIMEOUT)
                .min(wait_deadline);
            let payload_id = build_payload(
                attributes,
                context.clone(),
                &self.fork_choice_state,
                3,
                fcu_guard,
                baseline_deadline,
            )
            .await?;
            response.set_id(payload_id);
        }
        Ok(ForkChoiceResponseSortedKeys(response))
    }
}

#[derive(Debug)]
pub struct ForkChoiceUpdatedV4 {
    pub fork_choice_state: ForkChoiceState,
    pub payload_attributes: Option<PayloadAttributesV4>,
    /// Why the `payloadAttributes` parameter was rejected, when it was an object that did not
    /// decode. Answered with `-38003: Invalid payload attributes` once the forkchoice state
    /// has been applied (see [`reject_undecoded_payload_attributes`]).
    pub payload_attributes_error: Option<String>,
    /// Optional custody column bitmask from the 3rd Engine API parameter.
    /// `None` means the param was absent or null; `Some(mask)` triggers a
    /// custody column update in the mempool.
    pub custody_columns: Option<u128>,
}

impl From<ForkChoiceUpdatedV4> for RpcRequest {
    fn from(val: ForkChoiceUpdatedV4) -> Self {
        let custody_hex = val
            .custody_columns
            .map(|m| format!("0x{}", hex::encode(m.to_le_bytes())))
            .map(Value::String)
            .unwrap_or(Value::Null);
        RpcRequest::new(
            "engine_forkchoiceUpdatedV4",
            Some(vec![
                serde_json::json!(val.fork_choice_state),
                serde_json::json!(val.payload_attributes),
                custody_hex,
            ]),
        )
    }
}

impl RpcHandler for ForkChoiceUpdatedV4 {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let (fork_choice_state, payload_attributes, custody_columns) = parse_v4(params)?;
        let (payload_attributes, payload_attributes_error) =
            split_payload_attributes(payload_attributes);
        Ok(ForkChoiceUpdatedV4 {
            fork_choice_state,
            payload_attributes,
            payload_attributes_error,
            custody_columns,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        response_value(self.handle_typed(&context).await?)
    }
}

impl TypedRpcHandler for ForkChoiceUpdatedV4 {
    type Output = ForkChoiceResponseSortedKeys;

    async fn handle_typed(
        &self,
        context: &RpcApiContext,
    ) -> Result<ForkChoiceResponseSortedKeys, RpcErr> {
        // The custody set update runs independently of the fork choice update
        // (execution-apis amsterdam.md, engine_forkchoiceUpdatedV4 §3.4), so it is
        // applied before any early return from the forkchoice flow.
        apply_custody_update(context, self.custody_columns);
        let (new_head, mut response) = handle_forkchoice(
            &self.fork_choice_state,
            context.clone(),
            4,
            self.payload_attributes.is_some()
                || (self.payload_attributes_error.is_some()
                    && context.storage.instant_boot_status().is_some()),
        )
        .await?;
        reject_undecoded_payload_attributes(&new_head, &self.payload_attributes_error)?;
        if let (Some((head_block, fcu_guard, wait_deadline)), Some(attributes)) =
            (new_head, &self.payload_attributes)
        {
            validate_attributes_v4(attributes, &head_block, context)?;
            let baseline_deadline = (Instant::now()
                + ethrex_blockchain::payload::INITIAL_BASELINE_BUILD_TIMEOUT)
                .min(wait_deadline);
            let payload_id = build_payload_v4(
                attributes,
                context.clone(),
                &self.fork_choice_state,
                fcu_guard,
                baseline_deadline,
            )
            .await?;
            response.set_id(payload_id);
        }
        Ok(ForkChoiceResponseSortedKeys(response))
    }
}

/// The response as a JSON tree, for [`RpcHandler::handle`].
fn response_value(response: ForkChoiceResponseSortedKeys) -> Result<Value, RpcErr> {
    serde_json::to_value(response.0).map_err(|error| RpcErr::Internal(error.to_string()))
}

/// The `payloadAttributes` parameter as read by [`parse_payload_attributes`].
pub type ParsedPayloadAttributes<T> = Result<Option<T>, String>;

fn parse(
    params: &Option<Vec<Box<RawValue>>>,
) -> Result<
    (
        ForkChoiceState,
        ParsedPayloadAttributes<PayloadAttributesV3>,
    ),
    RpcErr,
> {
    let params = params
        .as_ref()
        .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;

    if params.len() != 2 && params.len() != 1 {
        return Err(RpcErr::BadParams("Expected 2 or 1 params".to_owned()));
    }

    let forkchoice_state = parse_forkchoice_state(&params[0])?;
    let payload_attributes = parse_payload_attributes(params.get(1).map(Box::as_ref))?;
    Ok((forkchoice_state, payload_attributes))
}

/// Reads the `forkchoiceState` parameter, which is an object (execution-apis openrpc
/// schema). Any other JSON type is `-32602: Invalid params`.
fn parse_forkchoice_state(param: &RawValue) -> Result<ForkChoiceState, RpcErr> {
    // An array has to be told apart here: a struct decodes from one by position.
    if !param.get().trim_ascii_start().starts_with('{') {
        return Err(RpcErr::BadParams(
            "forkchoiceState must be an object".to_owned(),
        ));
    }
    Ok(serde_json::from_str(param.get())?)
}

/// Reads the optional `payloadAttributes` parameter, which is an object or null
/// (execution-apis openrpc schema): `Ok(None)` when it is absent or null, and the reason it
/// was rejected when it is an object that does not decode. Any other JSON type does not
/// match the parameter at all, so it is `-32602: Invalid params` (common.md, errors) before
/// the forkchoice state is looked at.
///
/// The reason is not an error of the request: payload attributes are processed only after
/// the forkchoice state is applied, and only if its head is VALID (execution-apis
/// paris.md, engine_forkchoiceUpdatedV1, point 8), where a structure mismatch is
/// `-38003: Invalid payload attributes` (cancun.md and amsterdam.md, the first
/// `payloadAttributes` check). See [`reject_undecoded_payload_attributes`].
fn parse_payload_attributes<T: serde::de::DeserializeOwned>(
    param: Option<&RawValue>,
) -> Result<ParsedPayloadAttributes<T>, RpcErr> {
    let Some(param) = param else {
        return Ok(Ok(None));
    };
    // The text is known to be valid JSON, so its first byte tells its type. Building a
    // `Value` to find out would fail on an object nested past `serde_json`'s recursion limit,
    // and reject it before the forkchoice state is applied.
    let json = param.get().trim_ascii();
    if json == "null" {
        return Ok(Ok(None));
    }
    // Not an array either: a struct decodes from one by position.
    if !json.starts_with('{') {
        return Err(RpcErr::BadParams(
            "payloadAttributes must be an object or null".to_owned(),
        ));
    }
    Ok(serde_json::from_str::<T>(json)
        .map(Some)
        .map_err(|error| format!("invalid payload attributes: {error}")))
}

/// Splits [`parse_payload_attributes`]'s result into the attributes and the reason they
/// were rejected.
fn split_payload_attributes<T>(
    attributes: ParsedPayloadAttributes<T>,
) -> (Option<T>, Option<String>) {
    match attributes {
        Ok(attributes) => (attributes, None),
        Err(error) => (None, Some(error)),
    }
}

/// Answers a `payloadAttributes` parameter that did not decode with `-38003: Invalid
/// payload attributes`, once the forkchoice update has applied a VALID head (`new_head`).
/// The forkchoice state is not rolled back (execution-apis paris.md,
/// engine_forkchoiceUpdatedV1, point 8). An update that answered anything else, such as
/// SYNCING, is left as it is.
fn reject_undecoded_payload_attributes(
    new_head: &Option<NewHead>,
    payload_attributes_error: &Option<String>,
) -> Result<(), RpcErr> {
    match (new_head, payload_attributes_error) {
        (Some(_), Some(error)) => Err(RpcErr::InvalidPayloadAttributes(error.clone())),
        _ => Ok(()),
    }
}

/// `parentBeaconBlockRoot` is not a field of the payload attributes
/// `engine_forkchoiceUpdatedV1` and `V2` take (execution-apis paris.md and shanghai.md),
/// so attributes carrying it are `-38003: Invalid payload attributes`.
fn reject_parent_beacon_block_root(attributes: &PayloadAttributesV3) -> Result<(), RpcErr> {
    if attributes.parent_beacon_block_root.is_some() {
        return Err(RpcErr::InvalidPayloadAttributes(
            "Attribute parent_beacon_block_root is non-null".to_string(),
        ));
    }
    Ok(())
}

/// How long a forkchoice update may wait before it applies: first for the updates that
/// arrived before it to finish, then for an `engine_newPayload` of its head block, while
/// that request is still being received (decoded and checked before execution) and then
/// while the block executes. One budget bounds all three waits together.
/// It is counted from the update's arrival and is below the 8 s timeout the Engine API sets
/// for `engine_forkchoiceUpdated`, so an update that cannot apply in time answers `SYNCING`
/// (or `INVALID`, for a head known to be invalid) rather than running into the consensus
/// client's timeout. The wait deadline does not cancel forkchoice application once it begins.
const FORKCHOICE_WAIT_TIMEOUT: Duration = Duration::from_secs(7);

/// The head a forkchoice update made canonical, with the forkchoice lock guard and
/// the request's `wait_deadline` so attribute validation completes under the guard and
/// baseline preparation is released from `fcu_lock` while staying bounded by the
/// request's remaining budget.
type NewHead = (BlockHeader, OwnedMutexGuard<()>, Instant);

/// Waits, for at most `wait_timeout` in all, for an `engine_newPayload` of `head_hash`,
/// if one is being received or executing.
///
/// A consensus client may send the forkchoice update for a block right after the block's
/// `newPayload`, while the request is still decoding and checking the payload, or while
/// the block executes. A request being received either starts or joins the block's
/// execution, in the same step as it stops receiving, or answers without executing; the
/// update waits through the first stage into the second, or until the last request
/// receiving the block stops, and looks at the store again each time one of them stops.
/// An execution makes its writes to the store (the block, or the record that the block is
/// invalid) before it publishes its outcome, so once the outcome is out the update reads
/// them like any later request. If the execution is abandoned or the wait times out, the
/// update goes on as if no request were running.
///
/// The update does not wait for a request still receiving a head that `storage` already
/// settles (see [`is_head_settled`]): such a request is a slow duplicate, or a payload that
/// only claims the head's hash, and could not change the answer. That check counts against
/// `wait_timeout` too, since it may wait while the head's state is still being built.
async fn wait_for_in_flight_payload(
    in_flight: &InFlightPayloads,
    storage: &Store,
    head_hash: H256,
    wait_timeout: Duration,
) {
    let wait_deadline = Instant::now() + wait_timeout;
    let mut logged_receiving = false;
    loop {
        match in_flight.observe(head_hash) {
            InFlightState::Idle => return,
            InFlightState::Receiving {
                mut notify,
                seen_version,
            } => {
                // `notify` is subscribed already, so a request that starts executing or
                // stops receiving meanwhile still wakes the wait below.
                match timeout_at(wait_deadline, is_head_settled(storage, head_hash)).await {
                    Ok(true) => {
                        debug!(
                            %head_hash,
                            "Forkchoice head is already settled in the store, not waiting for its newPayload"
                        );
                        return;
                    }
                    Ok(false) => {}
                    Err(_) => {
                        debug!(
                            %head_hash,
                            ?wait_timeout,
                            "Timed out checking whether the store settles the forkchoice head"
                        );
                        return;
                    }
                }
                if !logged_receiving {
                    debug!(
                        %head_hash,
                        "Forkchoice head newPayload is being received, waiting before execution"
                    );
                    logged_receiving = true;
                }
                // Changed when the head starts executing or a request receiving it stops;
                // closed once no request receives it. Either way, look again.
                if timeout_at(
                    wait_deadline,
                    notify.wait_for(|&version| version != seen_version),
                )
                .await
                .is_err()
                {
                    debug!(
                        %head_hash,
                        ?wait_timeout,
                        "Timed out waiting for the forkchoice head newPayload to be received"
                    );
                    return;
                }
            }
            InFlightState::Executing(outcome) => {
                debug!(%head_hash, "Forkchoice head is still executing, waiting for its newPayload");
                match timeout_at(wait_deadline, in_flight::wait(outcome)).await {
                    Ok(Ok(status)) => {
                        debug!(%head_hash, status = ?status.status, "Forkchoice head finished executing");
                    }
                    Ok(Err(error)) => {
                        debug!(%head_hash, %error, "Forkchoice head execution ended without a status");
                    }
                    Err(_) => {
                        debug!(%head_hash, ?wait_timeout, "Timed out waiting for the forkchoice head to execute");
                    }
                }
                return;
            }
        }
    }
}

/// Whether the store already answers a forkchoice update for `head_hash` without a
/// `newPayload` that is still being received: the head or, for a stored head, its parent
/// is known to be invalid (as [`check_invalid_ancestors`] finds), or the head is stored,
/// validated, and its state is available. A store error, or a lookup that panicked, counts
/// too, so the update goes on and reports it instead of waiting.
///
/// A head that is not stored, whose state is missing, or that was only stashed without
/// being executed is not settled: the request being received may still execute it.
///
/// The header read and the state check run on the blocking pool: the state check waits
/// while the head's state is still being built, and must not block the runtime thread.
async fn is_head_settled(storage: &Store, head_hash: H256) -> bool {
    let header = {
        let storage = storage.clone();
        tokio::task::spawn_blocking(move || storage.get_block_header_by_hash(head_hash)).await
    };
    let header = match header {
        Ok(Ok(Some(header))) => header,
        Ok(Ok(None)) => {
            return matches!(
                storage.get_latest_valid_ancestor(head_hash).await,
                Ok(Some(_)) | Err(_)
            );
        }
        Ok(Err(_)) | Err(_) => return true,
    };
    if matches!(
        storage
            .get_latest_valid_ancestors_pair(head_hash, header.parent_hash)
            .await,
        Ok((Some(_), _) | (_, Some(_))) | Err(_)
    ) {
        return true;
    }
    let state_root = header.state_root;
    let has_state = {
        let storage = storage.clone();
        tokio::task::spawn_blocking(move || storage.has_state_root(state_root)).await
    };
    match has_state {
        Ok(Ok(true)) => storage
            .is_block_validated_async(header.number, head_hash, state_root)
            .await
            .unwrap_or(true),
        Ok(Ok(false)) => false,
        Ok(Err(_)) | Err(_) => true,
    }
}

/// What [`check_invalid_ancestors`] found for a forkchoice head.
///
/// Returned once per update and unpacked at once, so the header is kept inline: boxing it
/// would allocate on every update.
#[allow(clippy::large_enum_variant)]
enum InvalidAncestorsCheck {
    /// Neither the head nor its parent is known to be invalid. Holds the head's header, or
    /// `None` if the head is not stored, so the update applies without reading it again.
    Clear(Option<BlockHeader>),
    /// The head is known to be invalid, or its parent is: the update answers this.
    Invalid(ForkChoiceResponse),
}

/// Answers `INVALID` for a head that is known to be invalid or whose parent is, and then
/// records the head as invalid too. For any other head, hands back the header it read.
async fn check_invalid_ancestors(
    storage: &Store,
    block_worker_channel: Option<&crate::rpc::BlockWorkerChannel>,
    head_hash: H256,
) -> Result<InvalidAncestorsCheck, RpcErr> {
    let head_block = storage.get_block_header_by_hash(head_hash)?;
    let (head_invalid, parent_invalid) = match &head_block {
        Some(head_block) => {
            storage
                .get_latest_valid_ancestors_pair(head_hash, head_block.parent_hash)
                .await?
        }
        None => (storage.get_latest_valid_ancestor(head_hash).await?, None),
    };

    if let Some(latest_valid_hash) = head_invalid {
        return Ok(InvalidAncestorsCheck::Invalid(invalid_ancestor_response(
            storage,
            latest_valid_hash,
        )?));
    }

    // Check parent block hash in invalid_ancestors (if head block exists)
    if let Some(head_block) = &head_block
        && let Some(latest_valid_hash) = parent_invalid
    {
        // Invalidate the child too, gated by the Auth-RPC shutdown tracker in a
        // cancellation-independent task so an HTTP disconnect cannot detach an untracked DB write
        // past `AuthRpcClassifierGate::close_and_drain()`.
        match block_worker_channel {
            Some(channel) => {
                if let Some(write_token) = channel.try_reserve_executor_job() {
                    let child_hash = head_block.hash();
                    let write_storage = storage.clone();
                    tokio::spawn(async move {
                        let _write_token = write_token;
                        write_storage
                            .set_latest_valid_ancestor(child_hash, latest_valid_hash)
                            .await
                    })
                    .await
                    .map_err(|e| {
                        RpcErr::Internal(format!("invalid ancestor record task failed: {e}"))
                    })??;
                }
            }
            None => {
                storage
                    .set_latest_valid_ancestor(head_block.hash(), latest_valid_hash)
                    .await?;
            }
        }
        return Ok(InvalidAncestorsCheck::Invalid(invalid_ancestor_response(
            storage,
            latest_valid_hash,
        )?));
    }

    Ok(InvalidAncestorsCheck::Clear(head_block))
}

/// Applies the forkchoice state. `has_payload_attributes` says whether the caller builds a
/// payload on the head afterwards: only then are the head block's transactions removed
/// from the pool before answering, so the build cannot include them; otherwise that is
/// left to the background housekeeping.
async fn handle_forkchoice(
    fork_choice_state: &ForkChoiceState,
    context: RpcApiContext,
    version: usize,
    has_payload_attributes: bool,
) -> Result<(Option<NewHead>, ForkChoiceResponse), RpcErr> {
    // Apply a valid head even when the CL asks for a payload every slot.
    // Preserve SYNCING and INVALID answers and never start builder housekeeping.
    let storage = context.storage.clone();
    let gate = storage.verification_gate();
    if gate.is_closed() {
        // The only word on finality that counts for the gate.
        gate.set_finalized(fork_choice_state.finalized_block_hash);
    }
    let unverified = gate.is_closed();
    let denied = has_payload_attributes && context.storage.instant_boot_status().is_some();
    let result = handle_forkchoice_with_wait_timeout(
        fork_choice_state,
        context,
        version,
        has_payload_attributes && !denied && !unverified,
        FORKCHOICE_WAIT_TIMEOUT,
    )
    .await?;
    if denied
        && matches!(
            result.1.payload_status.status,
            crate::types::payload::PayloadValidationStatus::Valid
        )
    {
        return Err(RpcErr::InvalidPayloadAttributes(
            "Instant Boot follower cannot build payloads".into(),
        ));
    }
    if unverified {
        // The head was applied. Without it in the answer, nothing is built on it either.
        let (_, response) = result;
        return Ok((
            None,
            ForkChoiceResponse {
                payload_status: response.payload_status.unless_unverified(&storage),
                ..response
            },
        ));
    }
    Ok(result)
}

/// [`handle_forkchoice`] waiting at most `wait_timeout`, instead of
/// [`FORKCHOICE_WAIT_TIMEOUT`], before the update applies.
pub(crate) async fn handle_forkchoice_with_wait_timeout(
    fork_choice_state: &ForkChoiceState,
    context: RpcApiContext,
    version: usize,
    has_payload_attributes: bool,
    wait_timeout: Duration,
) -> Result<(Option<NewHead>, ForkChoiceResponse), RpcErr> {
    let Some(syncer) = &context.syncer else {
        return Err(RpcErr::Internal(
            "Fork choice requested but syncer is not initialized".to_string(),
        ));
    };
    debug!(
        version = %format!("v{}", version),
        head = %format!("{:#x}", fork_choice_state.head_block_hash),
        safe = %format!("{:#x}", fork_choice_state.safe_block_hash),
        finalized = %format!("{:#x}", fork_choice_state.finalized_block_hash),
        "New fork choice update",
    );

    // A deep reorg runs inside a forkchoice update and holds `fcu_lock` for its whole
    // multi-second pass. Answer now instead of queueing behind it: `INVALID` for a head known
    // to be invalid, as in the normal flow, and `SYNCING` otherwise. No sync is started, as
    // it would compete with the reorg, which is rewriting the state.
    if context.blockchain.is_reorg_in_progress() {
        if let InvalidAncestorsCheck::Invalid(invalid) = check_invalid_ancestors(
            &context.storage,
            Some(&context.block_worker_channel),
            fork_choice_state.head_block_hash,
        )
        .await?
        {
            return Ok((None, invalid));
        }
        return Ok((None, PayloadStatus::syncing().into()));
    }

    // Apply updates one at a time, in the order they arrive, as the Engine API requires
    // (execution-apis, common.md, "Message ordering"). Otherwise an update waiting below
    // for its head to execute could be overtaken by a later update, and then overwrite the
    // head that later update set. The guard is released when the update is dropped, or
    // when it returns, except that an update making a new head hands the guard back with
    // it, so that the payload build it starts is also registered before the next update.
    let wait_deadline = Instant::now() + wait_timeout;
    let fcu_lock = Arc::clone(context.block_worker_channel.fcu_lock());
    let Ok(fcu_guard) = timeout_at(wait_deadline, fcu_lock.lock_owned()).await else {
        // An earlier update still holds the lock, possibly in a deep reorg. Answer `INVALID`
        // for a head known to be invalid, as in the normal flow, and `SYNCING` otherwise. No
        // sync is started, as a sync toward this head would compete with that update.
        debug!(
            head = %format!("{:#x}", fork_choice_state.head_block_hash),
            ?wait_timeout,
            "Timed out waiting for earlier forkchoice updates",
        );
        if let InvalidAncestorsCheck::Invalid(invalid) = check_invalid_ancestors(
            &context.storage,
            Some(&context.block_worker_channel),
            fork_choice_state.head_block_hash,
        )
        .await?
        {
            return Ok((None, invalid));
        }
        return Ok((None, PayloadStatus::syncing().into()));
    };

    // Look the head up among the newPayload requests being received or executing before
    // reading it from the store: a request writes the block before leaving them, so the
    // store read below sees it.
    // During snap sync `newPayload` executes nothing, so there is nothing to wait for.
    if !matches!(syncer.sync_mode(), SyncMode::Snap | SyncMode::Witness)
        && !fork_choice_state.head_block_hash.is_zero()
    {
        wait_for_in_flight_payload(
            context.block_worker_channel.in_flight(),
            &context.storage,
            fork_choice_state.head_block_hash,
            wait_deadline.saturating_duration_since(Instant::now()),
        )
        .await;
    }

    let head_block = match check_invalid_ancestors(
        &context.storage,
        Some(&context.block_worker_channel),
        fork_choice_state.head_block_hash,
    )
    .await?
    {
        InvalidAncestorsCheck::Clear(head_block) => head_block,
        InvalidAncestorsCheck::Invalid(invalid) => return Ok((None, invalid)),
    };

    // Ignore any FCU during snap-sync.
    // Processing the FCU while snap-syncing can result in reading inconsistent data
    // from the DB, and the later head update can overwrite changes made by the syncer
    // process, corrupting the forkchoice state (see #5547)
    if matches!(syncer.sync_mode(), SyncMode::Snap | SyncMode::Witness) {
        // Serialize sync-target registration behind any detached in-flight storage commit
        // from a previously cancelled FCU so `sync_to_fcu_head` observes its post-commit epoch,
        // bounded by `wait_deadline` so RPC callers never exceed the wait budget.
        match timeout_at(wait_deadline, context.storage.lock_fcu()).await {
            Ok(_commit_barrier) => {
                syncer.sync_to_fcu_head(fork_choice_state.head_block_hash);
            }
            Err(_) => {
                debug!(
                    head = %format!("{:#x}", fork_choice_state.head_block_hash),
                    ?wait_timeout,
                    "Timed out waiting for in-flight storage FCU commit during snap sync; returning SYNCING"
                );
            }
        }
        return Ok((None, PayloadStatus::syncing().into()));
    }

    // The canonical head before this update, so that an update that keeps it (one that
    // only moves the safe or finalized block, or repeats the last one) does not notify it
    // again. A reorg always changes the head's hash, even at the same height.
    let previous_head_hash = context.storage.get_latest_block_header().hash();
    // Track canonical forkchoice commits (including `spawn_blocking` storage commits, deep
    // reorgs, and essential post-commit head/newHeads/warm-start publication) in the Auth-RPC
    // shutdown tracker so even if the HTTP handler future is dropped or cancelled mid-FCU,
    // `close_and_drain()` waits for the mutation to finish and post-commit notifications are
    // never lost.
    let Some(fcu_write_token) = context.block_worker_channel.try_reserve_executor_job() else {
        return Err(RpcErr::Internal(
            "Auth-RPC server is shutting down; refusing forkchoice update".to_string(),
        ));
    };
    let fcu_blockchain = context.blockchain.clone();
    let fcu_storage = context.storage.clone();
    let fcu_syncer = Arc::clone(syncer);
    let fcu_ws = context.ws.clone();
    let head_hash = fork_choice_state.head_block_hash;
    let safe_hash = fork_choice_state.safe_block_hash;
    let finalized_hash = fork_choice_state.finalized_block_hash;
    let (fcu_result, fcu_guard, pool_cleanup_res) = match tokio::spawn(async move {
        let _fcu_write_token = fcu_write_token;
        let (fcu_result, fcu_guard) =
            apply_fork_choice_with_deep_reorg_given_head_arc_with_deadline(
                fcu_blockchain.clone(),
                fcu_guard,
                head_hash,
                head_block,
                safe_hash,
                finalized_hash,
                Some(wait_deadline),
            )
            .await?;
        let mut pool_cleanup_res: Result<(), RpcErr> = Ok(());
        if let Ok(ref head) = fcu_result {
            // Fork Choice was successful, the node is up to date with the current chain.
            // Marked before newHeads goes out, so a subscriber that asks eth_syncing as soon
            // as it hears of the first head already finds the node synced.
            fcu_syncer.clear_superseded_sync_target();
            fcu_blockchain.set_synced();
            // Always publish a monotonically versioned canonical-head snapshot to warm-start
            // (including on repeated FCU for the already-canonical head) so any out-of-order
            // sync notification is superseded immediately.
            let (head_version, canonical_head) = fcu_storage.canonical_head_snapshot();
            fcu_blockchain.notify_canonical_head_advanced(head_version, canonical_head);
            // Notify all eth_subscribe("newHeads") subscribers as soon as a new head is
            // canonical, inside this cancellation-independent task so dropping a cancelled
            // HTTP request cannot suppress `newHeads`, superseded payload cancellation, or
            // background pool maintenance.
            if head.hash() != previous_head_hash
                && let Some(ws) = &fcu_ws
            {
                let _ = ws.subscription_manager.new_head(head.clone());
            }
            let fcu_generation = fcu_blockchain.invalidate_fcu_pool_maintenance();
            // Reconcile active speculative payload-building loops against the committed
            // canonical snapshot inside the `payloads` registry mutex (covering extensions,
            // equal-height reorgs, and repeated FCUs after a sync-driven head advance).
            // Lock order remains `fcu_lock` → `payloads` registry.
            fcu_blockchain.cancel_superseded_payload_builds().await;
            if !has_payload_attributes {
                // Without a payload to build on this head, reading its block and removing its
                // transactions from the pool are left to the background housekeeping too, so
                // the response waits for neither. A failure there is logged, not answered.
                fcu_blockchain.enqueue_fcu_pool_maintenance_by_hash(fcu_generation, head.hash());
            } else {
                // Remove included transactions from the mempool after we accept the fork choice
                // TODO(#797): The remove of transactions from the mempool could be incomplete (i.e. REORGS)
                match fcu_storage.get_block_by_hash(head.hash()).await {
                    Ok(Some(block)) => {
                        // Remove executed transactions from mempool under a single write lock.
                        if let Err(err) = fcu_blockchain.remove_block_transactions_from_pool(&block)
                        {
                            pool_cleanup_res = Err(err.into());
                        } else {
                            // Run full-pool stale-nonce pruning and EIP-8141 frame-tx revalidation
                            // on a single bounded latest-head background worker (generation-guarded
                            // against reorgs) so FCU responds immediately without awaiting full-pool
                            // RocksDB batch reads or EVM frame re-simulations.
                            fcu_blockchain.enqueue_fcu_pool_maintenance(fcu_generation, block);
                        }
                    }
                    Ok(None) => {
                        warn!(
                            "Couldn't get block by hash to remove transactions from the mempool. This is expected in a reconstruted network"
                        )
                    }
                    Err(_) => {
                        pool_cleanup_res = Err(RpcErr::Internal(
                            "Failed to get block by hash to remove transactions from the mempool"
                                .to_string(),
                        ));
                    }
                }
            }
        } else if matches!(fcu_result, Err(InvalidForkChoice::NewHeadAlreadyCanonical)) {
            // `apply_fork_choice_with_hook` already bumped `fcu_epoch` under `fcu_lock` for
            // this authoritative VALID ancestor outcome; publish sync-target cleanup, synced
            // status, and canonical-head snapshot inside the cancellation-independent task too.
            fcu_syncer.clear_superseded_sync_target();
            fcu_blockchain.set_synced();
            let (head_ver, head_hdr) = fcu_storage.canonical_head_snapshot();
            fcu_blockchain.notify_canonical_head_advanced(head_ver, head_hdr);
        }
        Ok::<_, InvalidForkChoice>((fcu_result, fcu_guard, pool_cleanup_res))
    })
    .await
    {
        Ok(Ok(triple)) => triple,
        Ok(Err(err)) => {
            return Err(RpcErr::Internal(format!(
                "Forkchoice update failed internally: {err}"
            )));
        }
        Err(join_err) => {
            return Err(RpcErr::Internal(format!(
                "Forkchoice update task failed internally: {join_err}"
            )));
        }
    };
    match fcu_result {
        Ok(head) => {
            pool_cleanup_res?;
            Ok((
                Some((head, fcu_guard, wait_deadline)),
                ForkChoiceResponse::from(PayloadStatus::valid_with_hash(
                    fork_choice_state.head_block_hash,
                )),
            ))
        }
        Err(forkchoice_error) => {
            match classify_forkchoice_error(&context.storage, forkchoice_error)? {
                ForkChoiceErrorAction::ValidAlreadyCanonical => {
                    // execution-apis PR 786: when head references a VALID ancestor of
                    // the latest known finalized block, return VALID + null payloadId
                    // and MUST NOT begin a payload build process. We return `None` for
                    // the head header so the V3/V4 dispatch short-circuits the
                    // build_payload call. (`fcu_epoch`, sync-target cleanup, `set_synced`,
                    // and `notify_canonical_head_advanced` were already published inside the
                    // cancellation-independent FCU task above.)
                    Ok((
                        None,
                        ForkChoiceResponse::from(PayloadStatus::valid_with_hash(
                            fork_choice_state.head_block_hash,
                        )),
                    ))
                }
                ForkChoiceErrorAction::StartSync => {
                    // Serialize sync-target registration behind any detached in-flight storage
                    // commit from a previously cancelled FCU so `sync_to_fcu_head` captures the
                    // post-commit `fcu_epoch` instead of being spuriously invalidated when that
                    // detached commit finishes, bounded by `wait_deadline` so RPC callers stay
                    // within the wait budget.
                    match timeout_at(wait_deadline, context.storage.lock_fcu()).await {
                        Ok(_commit_barrier) => {
                            // Start sync (idempotent and mode-agnostic) with explicit FCU precedence.
                            syncer.sync_to_fcu_head(fork_choice_state.head_block_hash);
                        }
                        Err(_) => {
                            debug!(
                                head = %format!("{:#x}", fork_choice_state.head_block_hash),
                                ?wait_timeout,
                                "Timed out waiting for in-flight storage FCU commit before starting sync; returning SYNCING"
                            );
                        }
                    }
                    Ok((None, ForkChoiceResponse::from(PayloadStatus::syncing())))
                }
                ForkChoiceErrorAction::FetchBodies(hashes) => {
                    if let Some(fetch_token) =
                        context.block_worker_channel.try_reserve_executor_job()
                    {
                        syncer.fetch_block_bodies_with_guard(
                            hashes,
                            fork_choice_state.head_block_hash,
                            fetch_token,
                        );
                    }
                    Ok((None, ForkChoiceResponse::from(PayloadStatus::syncing())))
                }
                ForkChoiceErrorAction::Respond(forkchoice_response) => {
                    Ok((None, forkchoice_response))
                }
            }
        }
    }
}

#[derive(Debug)]
enum ForkChoiceErrorAction {
    ValidAlreadyCanonical,
    StartSync,
    FetchBodies(Vec<H256>),
    Respond(ForkChoiceResponse),
}

/// Returns `true` when `header` is a mined pre-merge PoW block (`number > 0` with non-zero
/// difficulty), normalizing invalid descendants of mined PoW blocks to `0x00..00` per Engine API
/// `paris.md`.
///
/// Note on genesis (height 0): Geth's `eth/catalyst/api.go::invalid` checks `Difficulty != 0`
/// without a height guard (while Geth's separate forkchoice head-processing logic special-cases
/// genesis). Ethrex's own Engine API test suite (`crates/networking/rpc/engine/payload.rs` with
/// `fixtures/genesis/execution-api.json`, which sets `difficulty: 0x20000` on genesis block 0)
/// requires returning `Some(genesis.hash())` for invalid children of genesis. Keeping
/// `header.number > 0` preserves that local ethrex genesis contract while normalizing all mined
/// pre-merge PoW blocks (`number >= 1`) to `0x00..00`.
fn is_pow_block(header: &BlockHeader) -> bool {
    header.number > 0 && !header.difficulty.is_zero()
}

/// Normalizes a candidate `latestValidHash` per Engine API payload-validation rules:
/// - `0x00..00` stays `Some(H256::zero())`;
/// - a known mined PoW block header (`number > 0 && difficulty > 0`) maps to `Some(H256::zero())`;
/// - genesis or a known PoS block header maps to `Some(hash)`;
/// - an unknown header (not in store) maps to `None` (`latestValidHash: null`).
pub(crate) fn normalize_latest_valid_hash(
    storage: &Store,
    last_valid_hash: H256,
) -> Result<Option<H256>, RpcErr> {
    if last_valid_hash.is_zero() {
        return Ok(Some(H256::zero()));
    }
    let Some(header) = storage.get_block_header_by_hash(last_valid_hash)? else {
        return Ok(None);
    };
    if is_pow_block(&header) {
        Ok(Some(H256::zero()))
    } else {
        Ok(Some(last_valid_hash))
    }
}

pub(crate) fn invalid_payload_status_with_normalized_ancestor(
    storage: &Store,
    last_valid_hash: H256,
    validation_error: String,
) -> Result<PayloadStatus, RpcErr> {
    match normalize_latest_valid_hash(storage, last_valid_hash)? {
        Some(normalized) => Ok(PayloadStatus::invalid_with(normalized, validation_error)),
        None => Ok(PayloadStatus::invalid_with_err(&validation_error)),
    }
}

fn invalid_ancestor_response(
    storage: &Store,
    last_valid_hash: H256,
) -> Result<ForkChoiceResponse, RpcErr> {
    let validation_error = InvalidForkChoice::InvalidAncestor(last_valid_hash).to_string();
    let status = invalid_payload_status_with_normalized_ancestor(
        storage,
        last_valid_hash,
        validation_error,
    )?;
    Ok(ForkChoiceResponse::from(status))
}

/// Exhaustively maps [`InvalidForkChoice`] into an Engine API action or JSON-RPC error.
///
/// No wildcard arm is permitted: every variant must explicitly choose between:
/// - `Err(RpcErr::Internal)` for local storage/I/O failures (NEVER `PayloadStatus::INVALID`),
/// - `StartSync` (`SYNCING`) for recoverable missing-block/state/ancestor conditions,
/// - `Err(RpcErr::InvalidForkChoiceState)` / `Err(RpcErr::TooDeepReorg)` for protocol RPC errors,
/// - `PayloadStatus::INVALID` ONLY for genuine protocol-invalid heads/branches, with exact
///   `latestValidHash` semantics (normalizing PoW ancestors to `0x00..00` and unknown
///   ancestors to `null`, never fabricating the unrelated canonical head hash).
fn classify_forkchoice_error(
    storage: &Store,
    forkchoice_error: InvalidForkChoice,
) -> Result<ForkChoiceErrorAction, RpcErr> {
    match forkchoice_error {
        InvalidForkChoice::NewHeadAlreadyCanonical => {
            Ok(ForkChoiceErrorAction::ValidAlreadyCanonical)
        }
        // Recoverable missing-head or unreachable-state conditions: kick off sync toward head
        // and report SYNCING so the CL retries instead of wedging or rejecting a valid branch.
        InvalidForkChoice::Syncing | InvalidForkChoice::StateNotReachable => {
            Ok(ForkChoiceErrorAction::StartSync)
        }
        // Branch headers are stored and link to the canonical chain, but bodies needed to replay
        // it are missing: report SYNCING and fetch those bodies without starting a full sync.
        InvalidForkChoice::MissingBodies(hashes) => Ok(ForkChoiceErrorAction::FetchBodies(hashes)),
        // Missing ancestor header (`UnlinkedHead`), transient witness-hold deferral
        // (`ReorgDeferred`), or unexecuted stored head (`UnexecutedHead`): report SYNCING without
        // starting a sync cycle (see #7792).
        InvalidForkChoice::UnlinkedHead
        | InvalidForkChoice::ReorgDeferred
        | InvalidForkChoice::UnexecutedHead => Ok(ForkChoiceErrorAction::Respond(
            ForkChoiceResponse::from(PayloadStatus::syncing()),
        )),
        // A missing/unordered/disconnected safe or finalized element against a known head is
        // the `-38002 Invalid forkchoice state` error mandated by execution-apis.
        InvalidForkChoice::Disconnected(_, _)
        | InvalidForkChoice::ElementNotFound(_)
        | InvalidForkChoice::Unordered => {
            warn!("Invalid fork choice state. Reason: {:?}", forkchoice_error);
            Err(RpcErr::InvalidForkChoiceState(forkchoice_error.to_string()))
        }
        InvalidForkChoice::TooDeepReorg { .. } => {
            warn!("Rejecting fork choice update. Reason: {forkchoice_error}");
            Err(RpcErr::TooDeepReorg(forkchoice_error.to_string()))
        }
        // Local storage/DB errors are node-internal failures, NEVER consensus invalidity.
        InvalidForkChoice::StoreError(store_err) => {
            error!("Fork choice update failed due to local storage error: {store_err}");
            Err(RpcErr::Internal(store_err.to_string()))
        }
        InvalidForkChoice::InvalidAncestor(last_valid_hash) => {
            storage.require_verified_invalidity()?;
            Ok(ForkChoiceErrorAction::Respond(invalid_ancestor_response(
                storage,
                last_valid_hash,
            )?))
        }
        // Engine API (paris.md): validation failure on a PoW / pre-merge block MUST set
        // `latestValidHash` to `0x00..00`.
        InvalidForkChoice::PreMergeBlock => {
            warn!("Invalid fork choice payload. Reason: {forkchoice_error}");
            Ok(ForkChoiceErrorAction::Respond(ForkChoiceResponse::from(
                PayloadStatus::invalid_with(H256::zero(), forkchoice_error.to_string()),
            )))
        }
        // Invalid head without a known valid ancestor on the submitted branch: report INVALID
        // with `latestValidHash: null` rather than fabricating the unrelated canonical head.
        InvalidForkChoice::InvalidHeadHash | InvalidForkChoice::InvalidHead => {
            warn!("Invalid fork choice payload. Reason: {forkchoice_error}");
            Ok(ForkChoiceErrorAction::Respond(ForkChoiceResponse::from(
                PayloadStatus::invalid_with_err(&forkchoice_error.to_string()),
            )))
        }
    }
}

fn validate_attributes_v1(
    attributes: &PayloadAttributesV3,
    head_block: &BlockHeader,
) -> Result<(), RpcErr> {
    if attributes.withdrawals.is_some() {
        return Err(RpcErr::WrongParam("withdrawals".to_string()));
    }
    validate_timestamp(attributes, head_block)
}

fn validate_attributes_v2(
    attributes: &PayloadAttributesV3,
    head_block: &BlockHeader,
) -> Result<(), RpcErr> {
    if attributes.withdrawals.is_none() {
        return Err(RpcErr::InvalidPayloadAttributes("withdrawals".to_string()));
    }
    validate_timestamp(attributes, head_block)
}

fn validate_attributes_v2_pre_shanghai(
    attributes: &PayloadAttributesV3,
    head_block: &BlockHeader,
) -> Result<(), RpcErr> {
    if attributes.withdrawals.is_some() {
        return Err(RpcErr::InvalidPayloadAttributes("withdrawals".to_string()));
    }
    validate_timestamp(attributes, head_block)
}

fn validate_attributes_v3(
    attributes: &PayloadAttributesV3,
    head_block: &BlockHeader,
    context: &RpcApiContext,
) -> Result<(), RpcErr> {
    let chain_config = context.storage.get_chain_config();
    // Specification indicates this order of validations:
    // https://github.com/ethereum/execution-apis/blob/main/src/engine/cancun.md#specification-1
    if attributes.withdrawals.is_none() {
        return Err(RpcErr::InvalidPayloadAttributes("withdrawals".to_string()));
    }
    if attributes.parent_beacon_block_root.is_none() {
        return Err(RpcErr::InvalidPayloadAttributes(
            "Attribute parent_beacon_block_root is null".to_string(),
        ));
    }
    if chain_config.is_amsterdam_activated(attributes.timestamp) {
        return Err(RpcErr::UnsupportedFork(
            "forkChoiceV3 used to build Amsterdam payload".to_string(),
        ));
    }
    if !chain_config.is_cancun_activated(attributes.timestamp) {
        return Err(RpcErr::UnsupportedFork(
            "forkChoiceV3 used to build pre-Cancun payload".to_string(),
        ));
    }
    validate_timestamp(attributes, head_block)
}

fn validate_timestamp(
    attributes: &PayloadAttributesV3,
    head_block: &BlockHeader,
) -> Result<(), RpcErr> {
    if attributes.timestamp <= head_block.timestamp {
        return Err(RpcErr::InvalidPayloadAttributes(
            "invalid timestamp".to_string(),
        ));
    }
    Ok(())
}

async fn build_payload(
    attributes: &PayloadAttributesV3,
    context: RpcApiContext,
    fork_choice_state: &ForkChoiceState,
    version: u8,
    fcu_guard: OwnedMutexGuard<()>,
    baseline_deadline: Instant,
) -> Result<u64, RpcErr> {
    if Instant::now() >= baseline_deadline {
        return Err(RpcErr::Internal(
            "Initial empty baseline payload build deadline already expired".to_string(),
        ));
    }
    let args = BuildPayloadArgs {
        parent: fork_choice_state.head_block_hash,
        timestamp: attributes.timestamp,
        fee_recipient: attributes.suggested_fee_recipient,
        random: attributes.prev_randao,
        withdrawals: attributes.withdrawals.clone(),
        beacon_root: attributes.parent_beacon_block_root,
        slot_number: None,
        version,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: context.gas_ceil,
    };
    let payload_id = args
        .id()
        .map_err(|error| RpcErr::Internal(error.to_string()))?;

    info!(
        id = payload_id,
        "Fork choice updated includes payload attributes. Creating a new payload"
    );
    let payload = match create_payload(&args, &context.storage, context.node_data.extra_data) {
        Ok(payload) => payload,
        Err(ChainError::EvmError(error)) => return Err(error.into()),
        // Parent block is guaranteed to be present at this point,
        // so the only errors that may be returned are internal storage errors
        Err(error) => return Err(RpcErr::Internal(error.to_string())),
    };
    let pending = match context
        .blockchain
        .reserve_payload_build_with_deadline(payload, payload_id, baseline_deadline)
        .await
    {
        Ok(pending) => pending,
        Err(ChainError::EvmError(error)) => return Err(error.into()),
        Err(error) => return Err(RpcErr::Internal(error.to_string())),
    };
    // Release `fcu_guard` right after reservation (arrival sequence assigned) BEFORE
    // awaiting blocking baseline completion so a stalled baseline never delays later FCUs.
    drop(fcu_guard);
    match pending.wait().await {
        Ok(()) => Ok(payload_id),
        Err(ChainError::EvmError(error)) => Err(error.into()),
        Err(error) => Err(RpcErr::Internal(error.to_string())),
    }
}

pub(crate) fn parse_v4(
    params: &Option<Vec<Box<RawValue>>>,
) -> Result<
    (
        ForkChoiceState,
        ParsedPayloadAttributes<PayloadAttributesV4>,
        Option<u128>,
    ),
    RpcErr,
> {
    let params = params
        .as_ref()
        .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;

    if params.len() > 3 || params.is_empty() {
        return Err(RpcErr::BadParams("Expected 1, 2, or 3 params".to_owned()));
    }

    let forkchoice_state = parse_forkchoice_state(&params[0])?;

    // execution-apis#796: V4 attributes are validated strictly. A present but
    // malformed object (e.g. missing the required targetGasLimit) is rejected
    // after the forkchoice update rather than silently ignored; an absent/null
    // object yields no attributes, and any other JSON type is rejected here.
    let payload_attributes = parse_payload_attributes(params.get(1).map(Box::as_ref))?;

    let custody_columns = if params.len() == 3 {
        parse_custody_columns(&params[2])?
    } else {
        None
    };

    Ok((forkchoice_state, payload_attributes, custody_columns))
}

fn validate_attributes_v4(
    attributes: &PayloadAttributesV4,
    head_block: &BlockHeader,
    context: &RpcApiContext,
) -> Result<(), RpcErr> {
    // Same order as V3: the structure (-38003), then the fork (-38005), as
    // execution-apis amsterdam.md (engine_forkchoiceUpdatedV4, checks 1.1 and 1.2) lists them.
    let chain_config = context.storage.get_chain_config();
    if attributes.withdrawals.is_none() {
        return Err(RpcErr::InvalidPayloadAttributes(
            "V4 payload attributes missing withdrawals".to_string(),
        ));
    }
    if attributes.parent_beacon_block_root.is_none() {
        return Err(RpcErr::InvalidPayloadAttributes(
            "V4 payload attributes missing parent_beacon_block_root".to_string(),
        ));
    }
    if !chain_config.is_amsterdam_activated(attributes.timestamp) {
        return Err(RpcErr::UnsupportedFork(
            "forkChoiceV4 used to build pre-Amsterdam payload".to_string(),
        ));
    }
    // execution-apis#796: target_gas_limit is required on V4 and enforced at
    // deserialization (see `parse_v4`), so no presence check is needed here.
    validate_timestamp_v4(attributes, head_block)
}

fn validate_timestamp_v4(
    attributes: &PayloadAttributesV4,
    head_block: &BlockHeader,
) -> Result<(), RpcErr> {
    if attributes.timestamp <= head_block.timestamp {
        return Err(RpcErr::InvalidPayloadAttributes(
            "invalid timestamp".to_string(),
        ));
    }
    Ok(())
}

async fn build_payload_v4(
    attributes: &PayloadAttributesV4,
    context: RpcApiContext,
    fork_choice_state: &ForkChoiceState,
    fcu_guard: OwnedMutexGuard<()>,
    baseline_deadline: Instant,
) -> Result<u64, RpcErr> {
    if Instant::now() >= baseline_deadline {
        return Err(RpcErr::Internal(
            "Initial empty baseline payload build deadline already expired".to_string(),
        ));
    }
    // execution-apis#796: use the CL-supplied target gas limit (required on V4).
    let gas_ceil = attributes.target_gas_limit;
    let args = BuildPayloadArgs {
        parent: fork_choice_state.head_block_hash,
        timestamp: attributes.timestamp,
        fee_recipient: attributes.suggested_fee_recipient,
        random: attributes.prev_randao,
        withdrawals: attributes.withdrawals.clone(),
        beacon_root: attributes.parent_beacon_block_root,
        slot_number: Some(attributes.slot_number),
        version: 4,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil,
    };
    let payload_id = args
        .id()
        .map_err(|error| RpcErr::Internal(error.to_string()))?;

    info!(
        id = payload_id,
        slot = attributes.slot_number,
        gas_ceil,
        "Fork choice updated V4 includes payload attributes. Creating a new payload"
    );
    let payload = match create_payload(&args, &context.storage, context.node_data.extra_data) {
        Ok(payload) => payload,
        Err(ChainError::EvmError(error)) => return Err(error.into()),
        Err(error) => return Err(RpcErr::Internal(error.to_string())),
    };
    let pending = match context
        .blockchain
        .reserve_payload_build_with_deadline(payload, payload_id, baseline_deadline)
        .await
    {
        Ok(pending) => pending,
        Err(ChainError::EvmError(error)) => return Err(error.into()),
        Err(error) => return Err(RpcErr::Internal(error.to_string())),
    };
    drop(fcu_guard);
    match pending.wait().await {
        Ok(()) => Ok(payload_id),
        Err(ChainError::EvmError(error)) => Err(error.into()),
        Err(error) => Err(RpcErr::Internal(error.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::{validate_attributes_v2, validate_attributes_v2_pre_shanghai};
    use crate::types::fork_choice::PayloadAttributesV3;
    use ethrex_common::types::{BlockHeader, Withdrawal};

    use super::wait_for_in_flight_payload;
    use crate::{
        engine::in_flight::{Completion, InFlightPayloads, ReceivingGuard, Role},
        types::payload::PayloadStatus,
        utils::RpcErr,
    };
    use ethrex_common::H256;
    use ethrex_storage::{EngineType, Store};
    use futures::FutureExt;
    use std::{
        pin::{Pin, pin},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        task::{Context, Poll, Wake, Waker},
        time::Duration,
    };
    use tokio::{
        task::unconstrained,
        time::{Instant, advance, timeout},
    };

    /// Far longer than any test here runs, so a wait that ends within [`PROMPTLY`] ended
    /// for a reason other than its own timeout.
    const LONG_WAIT: Duration = Duration::from_secs(60);
    const PROMPTLY: Duration = Duration::from_secs(5);
    /// How far before a deadline the paused-clock tests check that a wait is still going.
    const JUST_BEFORE: Duration = Duration::from_millis(5);
    /// How long the paused-clock tests let a wait run to see that it keeps waiting. The
    /// clock moves only while the runtime has nothing to do and no blocking-pool task is
    /// running, so it gets there only once the wait has finished its store reads and waits
    /// on the requests for its head alone.
    const A_WHILE: Duration = Duration::from_millis(100);

    /// A store without blocks, so it settles no head.
    fn empty_store() -> Store {
        Store::new("", EngineType::InMemory).expect("an in-memory store")
    }

    /// Registers `hash` as executing, as the `newPayload` request that enqueues a block
    /// does.
    fn start_execution(in_flight: &Arc<InFlightPayloads>, hash: H256) -> Completion {
        let role: Result<Role<()>, RpcErr> = in_flight.join_or_start(hash, || Ok(()));
        let Ok(Role::Leader { completion, .. }) = role else {
            panic!("nothing else may be executing {hash:#x}");
        };
        completion
    }

    /// Starts the execution of `hash` from the request that holds `receiving`, as that
    /// request does once it has checked the block.
    fn start_execution_from_receiving(
        in_flight: &Arc<InFlightPayloads>,
        hash: H256,
        receiving: ReceivingGuard,
    ) -> Completion {
        let role: Result<Role<()>, RpcErr> =
            in_flight.join_or_start_with_receiving(hash, Some(receiving), || Ok(()));
        let Ok(Role::Leader { completion, .. }) = role else {
            panic!("nothing else may be executing {hash:#x}");
        };
        completion
    }

    /// Polls `wait` until it finishes or `done` holds, and returns whether it finished.
    ///
    /// While its head is being received, a wait reads the store on the blocking pool, so it
    /// may take several polls to get past those reads. Between polls the thread yields to
    /// the OS, not to the runtime, so a paused clock stays put and no task on the runtime
    /// runs meanwhile.
    async fn poll_until<F: Future>(
        mut wait: Pin<&mut F>,
        what: &str,
        mut done: impl FnMut() -> bool,
    ) -> bool {
        let started = std::time::Instant::now();
        loop {
            if futures::poll!(unconstrained(wait.as_mut())).is_ready() {
                return true;
            }
            if done() {
                return false;
            }
            assert!(started.elapsed() < PROMPTLY, "{what}");
            std::thread::yield_now();
        }
    }

    /// A waker that records being woken, so a test sees what wakes a wait.
    #[derive(Default)]
    struct WakeFlag(AtomicBool);

    impl Wake for WakeFlag {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl WakeFlag {
        /// Polls `wait` once, so that whatever wakes it next sets this flag.
        fn poll<F: Future>(self: &Arc<Self>, wait: Pin<&mut F>) -> Poll<F::Output> {
            let waker = Waker::from(Arc::clone(self));
            pin!(unconstrained(wait)).poll(&mut Context::from_waker(&waker))
        }

        /// Whether the flag was woken since this was last called.
        fn take(&self) -> bool {
            self.0.swap(false, Ordering::SeqCst)
        }

        /// Whether the flag is woken within `limit` of real time, spinning meanwhile.
        fn woken_within(&self, limit: Duration) -> bool {
            let started = std::time::Instant::now();
            while !self.take() {
                if started.elapsed() >= limit {
                    return false;
                }
                std::thread::yield_now();
            }
            true
        }
    }

    /// Marks a state root as still being built until dropped, even when the test panics:
    /// a state check left waiting on it would keep the runtime from shutting down.
    struct PendingStateRoot<'a> {
        store: &'a Store,
        root: H256,
    }

    impl<'a> PendingStateRoot<'a> {
        fn register(store: &'a Store, root: H256) -> Self {
            store
                .register_pending_root_for_test(root)
                .expect("mark the state root as being built");
            Self { store, root }
        }
    }

    impl Drop for PendingStateRoot<'_> {
        fn drop(&mut self) {
            self.store.clear_pending_root_for_test(self.root);
        }
    }

    #[tokio::test]
    async fn wait_for_in_flight_payload_returns_at_once_when_the_head_is_not_executing() {
        let store = empty_store();
        let in_flight = Arc::new(InFlightPayloads::default());
        let _other_block = start_execution(&in_flight, H256::repeat_byte(2));

        assert!(
            wait_for_in_flight_payload(&in_flight, &store, H256::repeat_byte(1), LONG_WAIT)
                .now_or_never()
                .is_some(),
            "an update must not wait for executions of other blocks"
        );
    }

    #[tokio::test]
    async fn wait_for_in_flight_payload_returns_once_the_execution_publishes() {
        let store = empty_store();
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(1);
        let completion = start_execution(&in_flight, hash);
        let mut wait = std::pin::pin!(wait_for_in_flight_payload(
            &in_flight, &store, hash, LONG_WAIT
        ));
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "an update must wait while its head executes"
        );

        completion.publish(Ok(PayloadStatus::valid_with_hash(hash)));

        timeout(PROMPTLY, wait)
            .await
            .expect("an update must stop waiting once its head's outcome is published");
    }

    #[tokio::test]
    async fn wait_for_in_flight_payload_returns_once_the_execution_is_abandoned() {
        let store = empty_store();
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(1);
        let completion = start_execution(&in_flight, hash);
        let mut wait = std::pin::pin!(wait_for_in_flight_payload(
            &in_flight, &store, hash, LONG_WAIT
        ));
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "an update must wait while its head executes"
        );

        // The task that owned the completion panicked or was cancelled.
        drop(completion);

        timeout(PROMPTLY, wait)
            .await
            .expect("an update must stop waiting once its head's execution is abandoned");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_in_flight_payload_gives_up_after_its_timeout() {
        let store = empty_store();
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(1);
        let completion = start_execution(&in_flight, hash);
        let wait_timeout = Duration::from_millis(50);
        let started = Instant::now();
        let mut wait = std::pin::pin!(wait_for_in_flight_payload(
            &in_flight,
            &store,
            hash,
            wait_timeout
        ));
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "an update must wait while its head executes"
        );

        advance(wait_timeout - JUST_BEFORE).await;
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "an update must wait until its timeout"
        );
        advance(JUST_BEFORE).await;
        assert!(
            futures::poll!(wait.as_mut()).is_ready(),
            "an update must stop waiting at its timeout"
        );

        assert_eq!(started.elapsed(), wait_timeout);
        // Still executing: the wait ended on its timeout, not on an outcome.
        assert!(in_flight.get(hash).is_some());
        drop(completion);
    }

    #[tokio::test]
    async fn wait_for_in_flight_payload_waits_while_the_head_is_received_and_then_executes() {
        let store = empty_store();
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(1);
        let receiving = in_flight.begin_receiving(hash);
        let mut wait = std::pin::pin!(wait_for_in_flight_payload(
            &in_flight, &store, hash, LONG_WAIT
        ));
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "an update must wait while its head's newPayload is received"
        );
        assert_eq!(in_flight.receiving_waiter_count(hash), 1);

        let completion = start_execution_from_receiving(&in_flight, hash, receiving);
        let receivers_before = completion.receiver_count();
        assert!(
            !poll_until(
                wait.as_mut(),
                "the update must now wait on the execution's outcome",
                || completion.receiver_count() == receivers_before + 1
            )
            .await,
            "an update must keep waiting while its head executes"
        );

        completion.publish(Ok(PayloadStatus::valid_with_hash(hash)));

        timeout(PROMPTLY, wait)
            .await
            .expect("an update must stop waiting once its head's outcome is published");
    }

    #[tokio::test]
    async fn wait_for_in_flight_payload_returns_once_its_head_stops_being_received() {
        let store = empty_store();
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(1);
        let receiving = in_flight.begin_receiving(hash);
        let mut wait = std::pin::pin!(wait_for_in_flight_payload(
            &in_flight, &store, hash, LONG_WAIT
        ));
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "an update must wait while its head's newPayload is received"
        );

        // The request answered without executing: the block was invalid or already stored,
        // or the request was cancelled.
        drop(receiving);

        timeout(PROMPTLY, wait)
            .await
            .expect("an update must stop waiting once no request receives its head");
    }

    #[tokio::test]
    async fn wait_for_in_flight_payload_does_not_wait_for_a_slow_duplicate_once_the_head_executes()
    {
        let store = empty_store();
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(1);
        let receiving = in_flight.begin_receiving(hash);
        let slow_duplicate = in_flight.begin_receiving(hash);
        let mut wait = std::pin::pin!(wait_for_in_flight_payload(
            &in_flight, &store, hash, LONG_WAIT
        ));
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "an update must wait while its head's newPayload is received"
        );

        let completion = start_execution_from_receiving(&in_flight, hash, receiving);
        let receivers_before = completion.receiver_count();
        assert!(
            !poll_until(
                wait.as_mut(),
                "the update must wait on the execution, not on the duplicate",
                || completion.receiver_count() == receivers_before + 1
            )
            .await,
            "an update must keep waiting while its head executes"
        );
        completion.publish(Ok(PayloadStatus::valid_with_hash(hash)));

        assert!(
            wait.now_or_never().is_some(),
            "an update must stop waiting once its head's outcome is published"
        );
        assert!(
            in_flight.is_receiving(hash),
            "the duplicate is still being received"
        );
        drop(slow_duplicate);
    }

    #[tokio::test]
    async fn wait_for_in_flight_payload_does_not_wait_for_a_duplicate_of_an_execution_that_ended() {
        let store = empty_store();
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(1);
        let receiving = in_flight.begin_receiving(hash);
        let slow_duplicate = in_flight.begin_receiving(hash);
        let mut wait = std::pin::pin!(wait_for_in_flight_payload(
            &in_flight, &store, hash, LONG_WAIT
        ));
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "an update must wait while its head's newPayload is received"
        );

        // The execution starts and ends before the update looks again.
        let completion = start_execution_from_receiving(&in_flight, hash, receiving);
        completion.publish(Ok(PayloadStatus::valid_with_hash(hash)));

        timeout(PROMPTLY, wait)
            .await
            .expect("an update must not wait for a duplicate of an execution that ended");
        assert!(
            in_flight.is_receiving(hash),
            "the duplicate is still being received"
        );
        assert!(
            wait_for_in_flight_payload(&in_flight, &store, hash, LONG_WAIT)
                .now_or_never()
                .is_some(),
            "a later update must not wait for the duplicate either"
        );

        // A request that starts receiving the block afterwards is a new attempt.
        let retry = in_flight.begin_receiving(hash);
        let mut later = std::pin::pin!(wait_for_in_flight_payload(
            &in_flight, &store, hash, LONG_WAIT
        ));
        assert!(
            futures::poll!(later.as_mut()).is_pending(),
            "an update must wait for a new request receiving its head"
        );
        drop(retry);
        drop(slow_duplicate);
        timeout(PROMPTLY, later)
            .await
            .expect("an update must stop waiting once no request receives its head");
    }

    #[tokio::test]
    async fn wait_for_in_flight_payload_does_not_wait_for_a_request_receiving_an_invalid_head() {
        let store = empty_store();
        let hash = H256::repeat_byte(1);
        store
            .set_latest_valid_ancestor(hash, H256::repeat_byte(2))
            .await
            .expect("record the head as invalid");
        let in_flight = Arc::new(InFlightPayloads::default());
        let receiving = in_flight.begin_receiving(hash);

        timeout(
            PROMPTLY,
            wait_for_in_flight_payload(&in_flight, &store, hash, LONG_WAIT),
        )
        .await
        .expect("an update must not wait for a request receiving a head known to be invalid");

        assert!(in_flight.is_receiving(hash));
        drop(receiving);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_in_flight_payload_gives_up_while_its_head_is_still_received() {
        let store = empty_store();
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(1);
        let receiving = in_flight.begin_receiving(hash);
        let wait_timeout = Duration::from_millis(50);
        let started = Instant::now();
        let mut wait = std::pin::pin!(wait_for_in_flight_payload(
            &in_flight,
            &store,
            hash,
            wait_timeout
        ));
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "an update must wait while its head's newPayload is received"
        );

        advance(wait_timeout - JUST_BEFORE).await;
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "an update must wait until its timeout"
        );
        advance(JUST_BEFORE).await;
        assert!(
            futures::poll!(wait.as_mut()).is_ready(),
            "an update must stop waiting at its timeout"
        );

        assert_eq!(started.elapsed(), wait_timeout);
        assert!(
            in_flight.is_receiving(hash),
            "the wait ended on its timeout, not because the head stopped being received"
        );
        drop(receiving);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_in_flight_payload_spends_one_timeout_across_receiving_and_execution() {
        let store = empty_store();
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(1);
        let receiving = in_flight.begin_receiving(hash);
        let wait_timeout = Duration::from_secs(1);
        let receiving_part = Duration::from_millis(300);
        let started = Instant::now();
        let mut wait = std::pin::pin!(wait_for_in_flight_payload(
            &in_flight,
            &store,
            hash,
            wait_timeout
        ));
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "an update must wait while its head's newPayload is received"
        );

        // Part of the budget goes by while the head's newPayload is received.
        advance(receiving_part).await;
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "an update must wait while its head's newPayload is received"
        );
        let completion = start_execution_from_receiving(&in_flight, hash, receiving);
        let receivers_before = completion.receiver_count();
        assert!(
            !poll_until(
                wait.as_mut(),
                "the update must now wait on the execution's outcome",
                || completion.receiver_count() == receivers_before + 1
            )
            .await,
            "an update must keep waiting while its head executes"
        );

        // The execution wait gets what is left of the budget, not a new one.
        advance(wait_timeout - receiving_part - JUST_BEFORE).await;
        assert!(
            futures::poll!(wait.as_mut()).is_pending(),
            "an update must wait until its budget is spent"
        );
        advance(JUST_BEFORE).await;
        assert!(
            futures::poll!(wait.as_mut()).is_ready(),
            "an update must stop waiting once its budget is spent"
        );

        assert_eq!(started.elapsed(), wait_timeout);
        assert!(
            in_flight.get(hash).is_some(),
            "the wait ended on its timeout, not on an outcome"
        );
        drop(completion);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_in_flight_payload_stops_once_a_receiving_request_records_its_head_invalid() {
        let store = empty_store();
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(1);
        let first = in_flight.begin_receiving(hash);
        let slow_duplicate = in_flight.begin_receiving(hash);
        let started = Instant::now();
        let mut wait = pin!(wait_for_in_flight_payload(
            &in_flight, &store, hash, LONG_WAIT
        ));
        assert!(
            timeout(A_WHILE, wait.as_mut()).await.is_err(),
            "an update must wait while its head's newPayload is received"
        );

        // The first request finds the block's parent invalid: it records the block as
        // invalid and answers without executing it.
        store
            .set_latest_valid_ancestor(hash, H256::repeat_byte(2))
            .await
            .expect("record the head as invalid");
        drop(first);

        timeout(A_WHILE, wait)
            .await
            .expect("an update must look again once a request receiving its head stops");
        assert_eq!(
            started.elapsed(),
            A_WHILE,
            "an update must not wait for the slow duplicate"
        );
        assert!(
            in_flight.is_receiving(hash),
            "the duplicate is still being received"
        );
        drop(slow_duplicate);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_in_flight_payload_keeps_waiting_for_a_slow_duplicate_after_a_request_stops() {
        let store = empty_store();
        let in_flight = Arc::new(InFlightPayloads::default());
        let hash = H256::repeat_byte(1);
        let first = in_flight.begin_receiving(hash);
        let slow_duplicate = in_flight.begin_receiving(hash);
        let flag = Arc::new(WakeFlag::default());
        let mut wait = pin!(wait_for_in_flight_payload(
            &in_flight, &store, hash, LONG_WAIT
        ));
        assert!(
            timeout(A_WHILE, wait.as_mut()).await.is_err(),
            "an update must wait while its head's newPayload is received"
        );
        assert!(flag.poll(wait.as_mut()).is_pending());

        // The first request stops without settling the block: it was cancelled.
        drop(first);
        assert!(
            flag.take(),
            "an update must look again when a request receiving its head stops"
        );
        assert!(
            timeout(A_WHILE, wait.as_mut()).await.is_err(),
            "an update must keep waiting while the slow duplicate is received"
        );
        assert_eq!(in_flight.receiving_waiter_count(hash), 1);

        drop(slow_duplicate);
        timeout(A_WHILE, wait)
            .await
            .expect("an update must stop waiting once no request receives its head");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_in_flight_payload_never_blocks_its_thread_on_a_head_state_being_built() {
        let store = empty_store();
        let header = BlockHeader {
            number: 1,
            state_root: H256::repeat_byte(0x5a),
            ..Default::default()
        };
        let hash = header.hash();
        store
            .add_block_header(hash, header.clone())
            .await
            .expect("store the head's header");
        let _pending_state = PendingStateRoot::register(&store, header.state_root);
        let in_flight = Arc::new(InFlightPayloads::default());
        let receiving = in_flight.begin_receiving(hash);
        let wait_timeout = Duration::from_secs(1);
        let started = Instant::now();
        let flag = Arc::new(WakeFlag::default());
        let mut wait = pin!(wait_for_in_flight_payload(
            &in_flight,
            &store,
            hash,
            wait_timeout
        ));

        // The update reads the head's header on the blocking pool. Woken once the read is
        // done, it checks the head's state there too, and that check waits until the state
        // is built. A read already done by the first poll started the state check at once.
        assert!(
            flag.poll(wait.as_mut()).is_pending(),
            "an update must wait while its head's newPayload is received"
        );
        if flag.woken_within(PROMPTLY) {
            assert!(
                flag.poll(wait.as_mut()).is_pending(),
                "an update must wait while its head's state is still being built"
            );
        }

        let other_task = tokio::spawn(async { "ran" });
        assert_eq!(
            other_task.await.expect("the other task finishes"),
            "ran",
            "another task must run on the runtime thread meanwhile"
        );

        advance(wait_timeout - JUST_BEFORE).await;
        assert!(
            flag.poll(wait.as_mut()).is_pending(),
            "an update must wait until its deadline"
        );
        advance(JUST_BEFORE).await;
        assert!(
            flag.poll(wait.as_mut()).is_ready(),
            "an update must stop waiting at its deadline while its head's state is being built"
        );
        assert_eq!(started.elapsed(), wait_timeout);
        assert!(
            in_flight.is_receiving(hash),
            "the wait ended on its deadline, not because the head stopped being received"
        );
        drop(receiving);
    }

    // NOTE: the custodyColumns / parse_v4 / apply_custody_update (eth/72,
    // EIP-8070) tests were moved to test/tests/rpc/fork_choice_tests.rs.

    #[test]
    fn forkchoice_updated_v2_returns_invalid_payload_attributes_when_withdrawals_missing() {
        let attributes = PayloadAttributesV3 {
            timestamp: 2,
            withdrawals: None,
            ..Default::default()
        };
        let head_block = BlockHeader {
            timestamp: 1,
            ..Default::default()
        };

        let err = validate_attributes_v2(&attributes, &head_block).unwrap_err();

        assert!(matches!(
            err,
            crate::utils::RpcErr::InvalidPayloadAttributes(_)
        ));
    }

    #[test]
    fn forkchoice_updated_v2_returns_invalid_payload_attributes_pre_shanghai_with_withdrawals() {
        let attributes = PayloadAttributesV3 {
            timestamp: 2,
            withdrawals: Some(Vec::<Withdrawal>::new()),
            ..Default::default()
        };
        let head_block = BlockHeader {
            timestamp: 1,
            ..Default::default()
        };

        let err = validate_attributes_v2_pre_shanghai(&attributes, &head_block).unwrap_err();

        assert!(matches!(
            err,
            crate::utils::RpcErr::InvalidPayloadAttributes(_)
        ));
    }

    /// An `engine_forkchoiceUpdated` answered on the authenticated endpoint SHALL be byte
    /// for byte its JSON tree written, whether it makes a new head canonical, repeats the
    /// last update, moves only the safe and finalized blocks or names an invalid head.
    #[tokio::test]
    async fn direct_responses_are_their_json_tree_written() {
        use crate::{
            response::RpcOutput,
            rpc::{dispatch_authrpc_request, map_authrpc_requests},
            test_utils::{default_context_with_storage, setup_store},
            utils::RpcRequest,
        };
        use bytes::Bytes;
        use ethrex_blockchain::{
            Blockchain,
            payload::{BuildPayloadArgs, create_payload},
        };
        use ethrex_common::{
            H160, H256,
            types::{DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER},
        };

        let store = setup_store().await;
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let blockchain = Blockchain::default_with_store(store.clone());
        let args = BuildPayloadArgs {
            parent: genesis.hash(),
            timestamp: genesis.timestamp + 12,
            fee_recipient: H160::zero(),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let template = create_payload(&args, &store, Bytes::new()).unwrap();
        let block = blockchain.build_payload(template).unwrap().payload;
        blockchain.add_block(block.clone()).unwrap();
        let context = default_context_with_storage(store).await;

        let (head, genesis_hash, zero) = (block.hash(), genesis.hash(), H256::zero());
        for (method, head, safe, finalized, status) in [
            ("engine_forkchoiceUpdatedV3", head, zero, zero, "VALID"),
            ("engine_forkchoiceUpdatedV3", head, zero, zero, "VALID"),
            (
                "engine_forkchoiceUpdatedV1",
                head,
                head,
                genesis_hash,
                "VALID",
            ),
            (
                "engine_forkchoiceUpdatedV2",
                head,
                head,
                genesis_hash,
                "VALID",
            ),
            ("engine_forkchoiceUpdatedV3", zero, zero, zero, "INVALID"),
        ] {
            let request: RpcRequest = serde_json::from_value(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": [{
                    "headBlockHash": format!("{head:#x}"),
                    "safeBlockHash": format!("{safe:#x}"),
                    "finalizedBlockHash": format!("{finalized:#x}"),
                }],
            }))
            .unwrap();
            let Ok(RpcOutput::Raw(direct)) =
                dispatch_authrpc_request(&request, context.clone()).await
            else {
                panic!("{method} was not answered serialized");
            };
            let tree = map_authrpc_requests(&request, context.clone())
                .await
                .unwrap();
            assert_eq!(tree["payloadStatus"]["status"], status, "{method} {tree}");
            assert_eq!(
                String::from_utf8(direct.to_vec()).unwrap(),
                String::from_utf8(serde_json::to_vec(&tree).unwrap()).unwrap()
            );
        }
    }

    /// A store whose genesis has a child block holding one transaction, also in the pool
    /// of a context on that store. The child reuses its parent's state root, so it becomes
    /// canonical without being executed. Returns the context, the child's hash and the
    /// transaction's hash.
    async fn context_with_pooled_head_transaction() -> (
        crate::test_utils::TestContext,
        ethrex_common::H256,
        ethrex_common::H256,
    ) {
        use crate::test_utils::{default_context_with_storage, setup_store};
        use ethrex_common::{
            Address,
            types::{
                Block, BlockBody, EIP1559Transaction, MempoolTransaction, Transaction, TxKind,
            },
        };
        use ethrex_crypto::NativeCrypto;

        let store = setup_store().await;
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let transaction = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_fee_per_gas: 10u64.into(),
            gas_limit: 21_000,
            to: TxKind::Call(Address::repeat_byte(1)),
            ..Default::default()
        });
        let tx_hash = transaction.hash(&NativeCrypto);
        let block = Block::new(
            BlockHeader {
                number: 1,
                parent_hash: genesis.hash(),
                state_root: genesis.state_root,
                timestamp: genesis.timestamp + 12,
                gas_limit: genesis.gas_limit,
                base_fee_per_gas: genesis.base_fee_per_gas,
                ..Default::default()
            },
            BlockBody {
                transactions: vec![transaction.clone()],
                ommers: vec![],
                withdrawals: Some(vec![]),
            },
        );
        let head = block.hash();
        store.add_block(block).await.unwrap();
        // The block is made up and never executed, so a forkchoice update would not make
        // it canonical: make it the canonical head directly, as an executed block would be,
        // and let the update under test confirm it.
        store
            .forkchoice_update(vec![(1, head)], 1, head, None, None)
            .await
            .unwrap();
        let context = default_context_with_storage(store).await;
        let sender = Address::repeat_byte(0x5e);
        context
            .blockchain
            .mempool
            .add_transaction(
                tx_hash,
                sender,
                MempoolTransaction::new(transaction, sender),
                None,
                None,
            )
            .unwrap();
        (context, head, tx_hash)
    }

    /// A forkchoice update that builds a payload on its head SHALL have removed the head
    /// block's transactions from the pool when it answers, so the build cannot include
    /// them; one that builds nothing SHALL leave that removal to the background pass, which
    /// SHALL make it.
    #[tokio::test]
    async fn only_an_update_building_a_payload_removes_the_head_transactions_before_answering() {
        use crate::{rpc::dispatch_authrpc_request, utils::RpcRequest};
        use std::time::{Duration, Instant};

        let (context, head, tx_hash) = context_with_pooled_head_transaction().await;
        let timestamp = context
            .storage
            .get_block_header_by_hash(head)
            .unwrap()
            .unwrap()
            .timestamp
            + 12;
        let request: RpcRequest = serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "engine_forkchoiceUpdatedV3",
            "params": [
                {
                    "headBlockHash": format!("{head:#x}"),
                    "safeBlockHash": format!("{head:#x}"),
                    "finalizedBlockHash": format!("{head:#x}"),
                },
                {
                    "timestamp": format!("{timestamp:#x}"),
                    "prevRandao": format!("{:#x}", ethrex_common::H256::zero()),
                    "suggestedFeeRecipient": format!("{:#x}", ethrex_common::Address::zero()),
                    "withdrawals": [],
                    "parentBeaconBlockRoot": format!("{:#x}", ethrex_common::H256::zero()),
                },
            ],
        }))
        .unwrap();
        let response = dispatch_authrpc_request(&request, context.clone()).await;
        assert!(response.is_ok(), "{:?}", response.err());
        assert!(!context.blockchain.mempool.contains_tx(tx_hash).unwrap());

        let (context, head, tx_hash) = context_with_pooled_head_transaction().await;
        let request: RpcRequest = serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "engine_forkchoiceUpdatedV3",
            "params": [{
                "headBlockHash": format!("{head:#x}"),
                "safeBlockHash": format!("{head:#x}"),
                "finalizedBlockHash": format!("{head:#x}"),
            }, null],
        }))
        .unwrap();
        let response = dispatch_authrpc_request(&request, context.clone()).await;
        assert!(response.is_ok(), "{:?}", response.err());
        let deadline = Instant::now() + Duration::from_secs(10);
        while context.blockchain.mempool.contains_tx(tx_hash).unwrap() && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!context.blockchain.mempool.contains_tx(tx_hash).unwrap());
    }
}

#[cfg(test)]
#[path = "fork_choice_soundness_tests.rs"]
mod fork_choice_soundness_tests;
