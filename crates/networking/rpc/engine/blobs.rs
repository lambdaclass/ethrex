use std::{
    collections::{HashMap, hash_map::Entry},
    time::{Duration, Instant},
};

use bytes::Bytes;
use ethrex_blockchain::mempool::{BlobProofKind, Mempool};
use ethrex_common::{
    H256,
    serde_utils::{self},
    types::{BYTES_PER_BLOB, BYTES_PER_CELL, Blob, CELLS_PER_EXT_BLOB, Proof},
};
use serde::{
    Deserialize, Deserializer as _, Serialize,
    de::{self, DeserializeSeed, SeqAccess, Visitor},
};
use serde_json::{Value, value::RawValue};
use tracing::debug;

use crate::{
    eth::client::{SYNCED_HEAD_TOLERANCE, SyncStatus, sync_status},
    response::RpcOutput,
    rpc::{RawRpcHandler, RpcApiContext, RpcHandler},
    utils::{RpcErr, RpcRequest},
};

// -> https://github.com/ethereum/execution-apis/blob/d41fdf10fabbb73c4d126fb41809785d830acace/src/engine/cancun.md?plain=1#L186
pub(crate) const GET_BLOBS_V1_REQUEST_MAX_SIZE: usize = 128;

/// Time `engine_getBlobsV4` may spend resolving blobs and serializing them, out of the 1 s after
/// which the caller gives up.
const GET_BLOBS_V4_BUDGET: Duration = Duration::from_millis(500);

#[derive(Debug, Serialize, Deserialize)]
pub struct BlobsV1Request {
    blob_versioned_hashes: Vec<H256>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BlobsV2Request {
    blob_versioned_hashes: Vec<H256>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BlobsV3Request {
    blob_versioned_hashes: Vec<H256>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobAndProofV1 {
    #[serde(with = "serde_utils::blob")]
    pub blob: Blob,
    #[serde(with = "serde_utils::bytes48")]
    pub proof: Proof,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlobAndProofV2 {
    #[serde(with = "serde_utils::blob")]
    pub blob: Blob,
    #[serde(with = "serde_utils::bytes48::vec")]
    pub proofs: Vec<Proof>,
}

impl RpcHandler for BlobsV1Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };
        Ok(BlobsV1Request {
            blob_versioned_hashes: serde_json::from_str(params[0].get())?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        debug!("Received new engine request: Requested Blobs");

        // Intentional fall-through: before a canonical tip exists, there is no
        // block timestamp to compare against Osaka, so the node is treated as pre-Osaka.
        if let Some(current_block_header) = context
            .storage
            .get_block_header(context.storage.get_latest_block_number()?)?
            && context
                .storage
                .get_chain_config()
                .is_osaka_activated(current_block_header.timestamp)
        {
            return Err(RpcErr::UnsupportedFork(
                "getBlobsV1 engine only supported before Osaka".to_string(),
            ));
        }

        if self.blob_versioned_hashes.len() > GET_BLOBS_V1_REQUEST_MAX_SIZE {
            return Err(RpcErr::TooLargeRequest);
        }

        let blob_tuples = context
            .blockchain
            .mempool
            .get_blobs_data_by_versioned_hashes_and_proofs(
                &self.blob_versioned_hashes,
                BlobProofKind::Blob,
            )?;

        debug_assert_eq!(self.blob_versioned_hashes.len(), blob_tuples.len());

        let res: Vec<Option<BlobAndProofV1>> = blob_tuples
            .into_iter()
            .map(|b| {
                b.and_then(|(blob, _, proofs)| {
                    // getBlobsV1 serves the single EIP-4844 blob proof. A v0 bundle yields
                    // exactly one proof here (see `get_blob_tuple_by_index`); a v1 (EIP-7594)
                    // sidecar yields 128 cell proofs per blob and can now reach a pre-Osaka
                    // mempool. Cell proofs can't be represented as a single blob proof, so
                    // report the blob as unavailable (the CL re-fetches it from gossip)
                    // rather than returning a cell proof in the blob-proof field.
                    (proofs.len() == 1).then(|| BlobAndProofV1 {
                        blob: *blob,
                        proof: proofs[0],
                    })
                })
            })
            .collect();

        serde_json::to_value(res).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl RpcHandler for BlobsV2Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };
        Ok(BlobsV2Request {
            blob_versioned_hashes: serde_json::from_str(params[0].get())?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        debug!("Received new engine request: Requested Blobs V2");
        let res = get_blobs_and_proof(&self.blob_versioned_hashes, context)?;
        if res.iter().any(|blob| blob.is_none()) {
            return Ok(Value::Null);
        }
        serde_json::to_value(res).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl RpcHandler for BlobsV3Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };
        Ok(BlobsV3Request {
            blob_versioned_hashes: serde_json::from_str(params[0].get())?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        debug!("Received new engine request: Requested Blobs V3");
        let res = get_blobs_and_proof(&self.blob_versioned_hashes, context)?;
        serde_json::to_value(res).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

/// Get blob data and proofs for a given list of blob versioned hashes.
fn get_blobs_and_proof(
    blob_versioned_hashes: &[H256],
    context: RpcApiContext,
) -> Result<Vec<Option<BlobAndProofV2>>, RpcErr> {
    if blob_versioned_hashes.len() > GET_BLOBS_V1_REQUEST_MAX_SIZE {
        return Err(RpcErr::TooLargeRequest);
    }

    // getBlobsV2/V3 (EIP-7594) serve cell proofs, which only exist once the chain is at
    // Osaka. The engine spec does NOT define a pre-fork `-38005` for these methods (that
    // code is for the opposite direction, e.g. getBlobsV1 *after* Osaka); their contract is
    // simply to return `null` for any blob we don't have. So before our canonical tip is at
    // Osaka, return `null` for every requested hash rather than a bespoke error. This also
    // covers the syncing case, where the local head is still pre-Osaka while we catch up
    // (the spec likewise prescribes `null` while syncing).
    let head_is_osaka = match context
        .storage
        .get_block_header(context.storage.get_latest_block_number()?)?
    {
        Some(current_block_header) => context
            .storage
            .get_chain_config()
            .is_osaka_activated(current_block_header.timestamp),
        // No canonical tip yet: treat as pre-Osaka.
        None => false,
    };
    if !head_is_osaka {
        return Ok(vec![None; blob_versioned_hashes.len()]);
    }

    let blob_tuples = context
        .blockchain
        .mempool
        .get_blobs_data_by_versioned_hashes_and_proofs(
            blob_versioned_hashes,
            BlobProofKind::Cell,
        )?;

    debug_assert_eq!(blob_versioned_hashes.len(), blob_tuples.len());

    let res = blob_tuples
        .into_iter()
        .map(|b| {
            b.map(|(blob, _, proofs)| BlobAndProofV2 {
                blob: *blob,
                proofs,
            })
        })
        .collect();

    Ok(res)
}

fn head_is_osaka(context: &RpcApiContext) -> Result<bool, RpcErr> {
    Ok(
        match context
            .storage
            .get_block_header(context.storage.get_latest_block_number()?)?
        {
            Some(current_block_header) => context
                .storage
                .get_chain_config()
                .is_osaka_activated(current_block_header.timestamp),
            None => false,
        },
    )
}

fn estimate_v1_json_bytes(
    entries: &[Option<(&Blob, &ethrex_common::types::Commitment, &[Proof])>],
) -> usize {
    let mut total = 2 + entries.len();
    for entry in entries {
        match entry {
            Some((_, _, proofs)) if proofs.len() == 1 => {
                // `{"blob":"0x` (11) + blob hex + `","proof":"0x` (13) + proof hex + `"}` (2) = 26
                total += 26 + BYTES_PER_BLOB * 2 + 48 * 2;
            }
            _ => total += 4,
        }
    }
    total
}

fn estimate_v2_json_bytes(
    entries: &[Option<(&Blob, &ethrex_common::types::Commitment, &[Proof])>],
) -> usize {
    let mut total = 2 + entries.len();
    for entry in entries {
        match entry {
            Some((_, _, proofs)) => {
                // `{"blob":"0x` (11) + blob hex + `","proofs":[` (12) + proofs + `]}` (2) = 25
                // Each proof: `"0x` (3) + 96 + `",` (2) = 101 bytes.
                total += 26 + BYTES_PER_BLOB * 2 + proofs.len() * (48 * 2 + 5);
            }
            None => total += 4,
        }
    }
    total
}

fn write_blobs_v1_json(
    out: &mut Vec<u8>,
    entries: &[Option<(&Blob, &ethrex_common::types::Commitment, &[Proof])>],
) {
    out.push(b'[');
    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            out.push(b',');
        }
        match entry {
            Some((blob, _, proofs)) if proofs.len() == 1 => {
                out.extend_from_slice(br#"{"blob":""#);
                serde_utils::push_hex_prefixed(out, *blob);
                out.extend_from_slice(br#"","proof":""#);
                serde_utils::push_hex_prefixed(out, &proofs[0]);
                out.extend_from_slice(br#""}"#);
            }
            _ => out.extend_from_slice(b"null"),
        }
    }
    out.push(b']');
}

fn write_blobs_v2_or_v3_json(
    out: &mut Vec<u8>,
    entries: &[Option<(&Blob, &ethrex_common::types::Commitment, &[Proof])>],
    all_or_null: bool,
) {
    if all_or_null && entries.iter().any(Option::is_none) {
        out.extend_from_slice(b"null");
        return;
    }
    out.push(b'[');
    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            out.push(b',');
        }
        match entry {
            Some((blob, _, proofs)) => {
                out.extend_from_slice(br#"{"blob":""#);
                serde_utils::push_hex_prefixed(out, *blob);
                out.extend_from_slice(br#"","proofs":["#);
                for (p_idx, proof) in proofs.iter().enumerate() {
                    if p_idx > 0 {
                        out.push(b',');
                    }
                    out.push(b'"');
                    serde_utils::push_hex_prefixed(out, proof);
                    out.push(b'"');
                }
                out.extend_from_slice(br#"]}"#);
            }
            None => out.extend_from_slice(b"null"),
        }
    }
    out.push(b']');
}

fn write_nulls_json(out: &mut Vec<u8>, count: usize, all_or_null: bool) {
    if all_or_null && count > 0 {
        out.extend_from_slice(b"null");
        return;
    }
    out.push(b'[');
    for idx in 0..count {
        if idx > 0 {
            out.push(b',');
        }
        out.extend_from_slice(b"null");
    }
    out.push(b']');
}

fn wrap_jsonrpc_success(
    id_json: &[u8],
    estimated_result_bytes: usize,
    write_result: impl FnOnce(&mut Vec<u8>),
) -> Vec<u8> {
    // `{"id":` (6) + id_json + `,"jsonrpc":"2.0","result":` (26) + result + `}` (1)
    let mut out = Vec::with_capacity(estimated_result_bytes + id_json.len() + 34);
    out.extend_from_slice(br#"{"id":"#);
    out.extend_from_slice(id_json);
    out.extend_from_slice(br#","jsonrpc":"2.0","result":"#);
    write_result(&mut out);
    out.push(b'}');
    out
}

/// Fast path for single `engine_getBlobsV1/V2/V3` HTTP requests on Auth-RPC.
///
/// Serializes blobs and KZG proofs directly from the mempool under a single read lock into
/// the final JSON-RPC response buffer using SIMD hex encoding — avoiding per-blob 128 KiB
/// copies, `serde_json::Value` DOM construction, and Axum's second JSON serialization pass.
///
/// Returns `None` if `req.method` is not one of `engine_getBlobsV1/V2/V3`.
pub(crate) fn try_handle_get_blobs_raw_json(
    req: &RpcRequest,
    context: &RpcApiContext,
) -> Option<Result<Vec<u8>, RpcErr>> {
    match req.method.as_str() {
        "engine_getBlobsV1" => Some(handle_blobs_v1_raw_json(req, context)),
        "engine_getBlobsV2" => Some(handle_blobs_v2_or_v3_raw_json(req, context, true)),
        "engine_getBlobsV3" => Some(handle_blobs_v2_or_v3_raw_json(req, context, false)),
        _ => None,
    }
}

fn handle_blobs_v1_raw_json(req: &RpcRequest, context: &RpcApiContext) -> Result<Vec<u8>, RpcErr> {
    let parsed = BlobsV1Request::parse(&req.params)?;
    debug!("Received new engine request: Requested Blobs");

    if head_is_osaka(context)? {
        return Err(RpcErr::UnsupportedFork(
            "getBlobsV1 engine only supported before Osaka".to_string(),
        ));
    }
    if parsed.blob_versioned_hashes.len() > GET_BLOBS_V1_REQUEST_MAX_SIZE {
        return Err(RpcErr::TooLargeRequest);
    }
    // Pre-serialize the request ID outside the mempool read lock so an arbitrarily large
    // JSON-RPC string ID cannot delay mempool writers.
    let id_json = serde_json::to_vec(&req.id).map_err(|e| RpcErr::Internal(e.to_string()))?;

    Ok(context
        .blockchain
        .mempool
        .with_blobs_data_by_versioned_hashes_and_proofs(
            &parsed.blob_versioned_hashes,
            BlobProofKind::Blob,
            |entries| {
                let est = estimate_v1_json_bytes(entries);
                wrap_jsonrpc_success(&id_json, est, |out| write_blobs_v1_json(out, entries))
            },
        )?)
}

fn handle_blobs_v2_or_v3_raw_json(
    req: &RpcRequest,
    context: &RpcApiContext,
    all_or_null: bool,
) -> Result<Vec<u8>, RpcErr> {
    let parsed = BlobsV2Request::parse(&req.params)?;
    if all_or_null {
        debug!("Received new engine request: Requested Blobs V2");
    } else {
        debug!("Received new engine request: Requested Blobs V3");
    }

    if parsed.blob_versioned_hashes.len() > GET_BLOBS_V1_REQUEST_MAX_SIZE {
        return Err(RpcErr::TooLargeRequest);
    }
    let id_json = serde_json::to_vec(&req.id).map_err(|e| RpcErr::Internal(e.to_string()))?;
    if !head_is_osaka(context)? {
        let count = parsed.blob_versioned_hashes.len();
        let est = if all_or_null && count > 0 {
            4
        } else {
            2 + count * 5
        };
        return Ok(wrap_jsonrpc_success(&id_json, est, |out| {
            write_nulls_json(out, count, all_or_null)
        }));
    }

    Ok(context
        .blockchain
        .mempool
        .with_blobs_data_by_versioned_hashes_and_proofs(
            &parsed.blob_versioned_hashes,
            BlobProofKind::Cell,
            |entries| {
                let est = if all_or_null && entries.iter().any(Option::is_none) {
                    4
                } else {
                    estimate_v2_json_bytes(entries)
                };
                wrap_jsonrpc_success(&id_json, est, |out| {
                    write_blobs_v2_or_v3_json(out, entries, all_or_null)
                })
            },
        )?)
}

// ── engine_getBlobsV4 ────────────────────────────────────────────────────────

/// Per-blob response for `engine_getBlobsV4`.
///
/// Both `blob_cells` and `proofs` are **compact** matrices carrying only the
/// columns selected by the request's `indices_bitarray`, in ascending column
/// order, so `blob_cells[k]` is the k-th requested column (execution-apis
/// amsterdam.md, `engine_getBlobsV4` §1). An entry is `null` only when that
/// requested cell is unavailable locally (§4). Cell and proof are always
/// both-null or both-present at a position, so a caller can verify each cell
/// against its positionally-aligned proof.
///
/// The field descriptions in EIP-8070 and execution-apis ("partial matrix ...
/// with `null` entries for missing cells") read as though this were a
/// fixed length-128 matrix indexed by absolute column, `null` at unrequested
/// indices. It is not: §1 is decisive, and a length-128 response fails every
/// partial-mask conformance test.
///
/// The field names go on the wire as they are: the spec defines this structure
/// in snake_case, unlike the other structures of the Engine API.
#[derive(Debug, Serialize)]
pub struct BlobCellsAndProofsV1 {
    /// One entry per requested column: the hex-encoded cell (2048 bytes), or `null` when the
    /// cell is not available.
    #[serde(with = "opt_bytes_vec")]
    pub blob_cells: Vec<Option<Bytes>>,
    /// One entry per requested column: the KZG proof (48 bytes) of the cell at the same
    /// position of `blob_cells`, or `null` when that cell is `null`.
    #[serde(with = "opt_proofs_vec")]
    pub proofs: Vec<Option<Proof>>,
}

/// Serde helper: serialize `Vec<Option<Bytes>>` as an array of hex strings or null.
mod opt_bytes_vec {
    use bytes::Bytes;
    use ethrex_common::serde_utils::push_hex_prefixed;
    use serde::Serializer;

    pub fn serialize<S>(value: &Vec<Option<Bytes>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(value.len()))?;
        let mut buf = Vec::new();
        for item in value {
            match item {
                Some(b) => {
                    buf.clear();
                    push_hex_prefixed(&mut buf, b);
                    let hex = std::str::from_utf8(&buf).expect("hex_simd emits valid ASCII");
                    seq.serialize_element(hex)?;
                }
                None => seq.serialize_element(&serde_json::Value::Null)?,
            }
        }
        seq.end()
    }
}

/// Serde helper: serialize `Vec<Option<Proof>>` as an array of hex strings or null.
mod opt_proofs_vec {
    use ethrex_common::{serde_utils::push_hex_prefixed, types::Proof};
    use serde::Serializer;

    pub fn serialize<S>(value: &Vec<Option<Proof>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(value.len()))?;
        let mut buf = Vec::with_capacity(2 + 48 * 2);
        for item in value {
            match item {
                Some(p) => {
                    buf.clear();
                    push_hex_prefixed(&mut buf, p);
                    let hex = std::str::from_utf8(&buf).expect("hex_simd emits valid ASCII");
                    seq.serialize_element(hex)?;
                }
                None => seq.serialize_element(&serde_json::Value::Null)?,
            }
        }
        seq.end()
    }
}

/// A full blob, copied out of the pool, with the proof of each of its columns.
type FullBlob = (Box<Blob>, Vec<Option<Proof>>);

/// The deadline of a request passed while one of its blobs was being looked up.
struct OutOfTime;

/// Derive all `CELLS_PER_EXT_BLOB` cells of `blob`. Returns `None` when KZG cannot read the
/// blob, or when KZG cell support is not compiled in.
///
/// One call extends the entire blob (~3.7 ms in release) however few columns the
/// request selects, so callers derive at most once per blob and only when a
/// requested cell is not already held.
#[cfg(feature = "c-kzg")]
fn derive_blob_cells(blob: &Blob) -> Option<Vec<[u8; BYTES_PER_CELL]>> {
    ethrex_crypto::kzg::compute_cells(blob).ok()
}

#[cfg(not(feature = "c-kzg"))]
fn derive_blob_cells(_blob: &Blob) -> Option<Vec<[u8; BYTES_PER_CELL]>> {
    None
}

/// Whether every 32-byte big-endian word of `blob` is below the BLS12-381 scalar field modulus,
/// which is exactly what KZG needs to read the blob as field elements and extend it into cells.
#[cfg(feature = "c-kzg")]
fn is_canonical_blob(blob: &Blob) -> bool {
    const BLS_MODULUS: [u8; 32] =
        hex_literal::hex!("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001");
    blob.as_chunks::<32>()
        .0
        .iter()
        .all(|word| word < &BLS_MODULUS)
}

/// The full blob `versioned_hash` of one of `holders` that holds one KZG can read and carries the
/// proof of at least one of its columns, with the proofs its sidecar carries for the blob's
/// columns, or `None` when no holder does. Of those holders, the first that carries the proofs of
/// all `columns` is taken, or else the first that carries the most of them, so a holder whose
/// proofs stop early does not hide another that can serve the columns. Without KZG cell support no
/// cell can be derived, so a full blob serves nothing and none is taken.
///
/// The words of the blob are checked before it counts, so a blob KZG cannot extend is unavailable
/// whatever columns the request selects, even none.
///
/// Each holder is read under a lock of its own, which copies a blob out only when it beats the
/// one taken so far, and `out_of_time` is asked before each.
#[cfg(feature = "c-kzg")]
fn full_blob_of(
    mempool: &Mempool,
    versioned_hash: H256,
    holders: &[H256],
    columns: &[usize],
    out_of_time: &impl Fn() -> bool,
) -> Result<Result<Option<FullBlob>, OutOfTime>, RpcErr> {
    let mut chosen: Option<(usize, FullBlob)> = None;
    for &tx_hash in holders {
        if out_of_time() {
            return Ok(Err(OutOfTime));
        }
        let mut most = chosen.as_ref().map(|(covered, _)| *covered);
        let candidate = mempool
            .with_cell_proof_holder(versioned_hash, tx_hash, |bundle, positions, _| {
                let mut best = None;
                for &position in positions {
                    let Some(blob) = bundle.blobs.get(position) else {
                        continue;
                    };
                    let proofs: Vec<Option<Proof>> = (0..CELLS_PER_EXT_BLOB)
                        .map(|col| {
                            bundle
                                .proofs
                                .get(position * CELLS_PER_EXT_BLOB + col)
                                .copied()
                        })
                        .collect();
                    let covered = columns
                        .iter()
                        .filter(|&&col| proofs.get(col).is_some_and(Option::is_some))
                        .count();
                    if proofs.iter().any(Option::is_some)
                        && most.is_none_or(|most| covered > most)
                        && is_canonical_blob(blob)
                    {
                        most = Some(covered);
                        best = Some((covered, blob, proofs));
                    }
                }
                let (covered, blob, proofs) = best?;
                let blob: Box<Blob> = blob.to_vec().into_boxed_slice().try_into().ok()?;
                Some((covered, (blob, proofs)))
            })?
            .flatten();
        if let Some((covered, full_blob)) = candidate {
            chosen = Some((covered, full_blob));
            if covered == columns.len() {
                break;
            }
        }
    }
    Ok(Ok(chosen.map(|(_, full_blob)| full_blob)))
}

#[cfg(not(feature = "c-kzg"))]
fn full_blob_of(
    _mempool: &Mempool,
    _versioned_hash: H256,
    _holders: &[H256],
    _columns: &[usize],
    _out_of_time: &impl Fn() -> bool,
) -> Result<Result<Option<FullBlob>, OutOfTime>, RpcErr> {
    Ok(Ok(None))
}

/// The cells and proofs of the blob `versioned_hash` at the columns `mask` selects, `None`
/// when the blob is unavailable, or `OutOfTime` when `out_of_time` reports the request's
/// deadline passed before the lookup finished.
///
/// Every transaction holding the blob in a cell-proof sidecar contributes. A column can be
/// served when one of them holds the column's cell and carries its proof, or, with KZG cell
/// support, holds the full blob, from which the cell is derived, and carries the proof. A blob
/// is available when at least one of its columns can be served. That holds for the blob as a
/// whole, whatever `mask` selects: an available blob none of whose requested columns can be
/// served is an entry with `null` cells, and an empty mask still tells an available blob from a
/// missing one.
///
/// Fails when the pool cannot be read, instead of answering as if it held nothing.
fn blob_cells_and_proofs(
    mempool: &Mempool,
    versioned_hash: H256,
    mask: u128,
    out_of_time: &impl Fn() -> bool,
) -> Result<Result<Option<BlobCellsAndProofsV1>, OutOfTime>, RpcErr> {
    let requested: Vec<usize> = (0..CELLS_PER_EXT_BLOB)
        .filter(|col| (mask >> col) & 1 == 1)
        .collect();

    // The pool lists the holders under a short lock, and each holder is then read under a lock
    // of its own that copies out only what the answer needs, so pool writers never wait for
    // more than one holder, and the deadline is checked before each. Cells are derived after
    // every lock is released.
    let holders = mempool.blob_holders(versioned_hash)?;

    // A held cell counts only together with the proof the same transaction carries for it,
    // which is the proof the cell was checked against. The first holder with a requested
    // column serves it, and no holder is read once the blob is known to be available and every
    // requested column is served.
    let mut columns: Vec<Option<(Bytes, Proof)>> = vec![None; requested.len()];
    let mut held_any = false;
    for &tx_hash in &holders {
        if held_any && columns.iter().all(Option::is_some) {
            break;
        }
        if out_of_time() {
            return Ok(Err(OutOfTime));
        }
        mempool.with_cell_proof_holder(versioned_hash, tx_hash, |bundle, positions, cells| {
            let Some(cells) = cells else {
                return;
            };
            for &position in positions {
                let held = |col: usize| {
                    let index = position * CELLS_PER_EXT_BLOB + col;
                    Some((cells.cells.get(&index)?, bundle.proofs.get(index)?))
                };
                for (column, &col) in columns.iter_mut().zip(&requested) {
                    if column.is_none()
                        && let Some((cell, proof)) = held(col)
                    {
                        *column = Some((Bytes::copy_from_slice(cell.as_ref()), *proof));
                    }
                }
                held_any = held_any || (0..CELLS_PER_EXT_BLOB).any(|col| held(col).is_some());
            }
        })?;
    }

    // A full blob serves the requested columns no transaction holds a cell for, and decides
    // whether a blob without any held cell is available.
    let unheld: Vec<usize> = requested
        .iter()
        .zip(&columns)
        .filter(|(_, column)| column.is_none())
        .map(|(&col, _)| col)
        .collect();
    let full_blob = if !held_any || !unheld.is_empty() {
        match full_blob_of(mempool, versioned_hash, &holders, &unheld, out_of_time)? {
            Ok(full_blob) => full_blob,
            Err(OutOfTime) => return Ok(Err(OutOfTime)),
        }
    } else {
        None
    };

    // Deriving extends all 128 columns at once, so it runs at most once per blob, and only when
    // a requested column has no held cell.
    let mut derivable = full_blob.is_some();
    if let Some((blob, proofs)) = &full_blob
        && columns.iter().any(Option::is_none)
    {
        match derive_blob_cells(blob) {
            Some(cells) => {
                for (column, &col) in columns.iter_mut().zip(&requested) {
                    if column.is_none()
                        && let (Some(cell), Some(Some(proof))) = (cells.get(col), proofs.get(col))
                    {
                        *column = Some((Bytes::copy_from_slice(cell), *proof));
                    }
                }
            }
            None => derivable = false,
        }
    }

    if !held_any && !derivable {
        return Ok(Ok(None));
    }
    let (blob_cells, proofs) = columns.into_iter().map(Option::unzip).unzip();
    Ok(Ok(Some(BlobCellsAndProofsV1 { blob_cells, proofs })))
}

/// Request body for `engine_getBlobsV4`.
pub struct BlobsV4Request {
    /// Versioned blob hashes to look up.
    pub(crate) versioned_blob_hashes: Vec<H256>,
    /// Bitmask of column indices to return (bit i set ⇒ return column i).
    /// Encoded as a 16-byte little-endian hex string on the wire (column i →
    /// byte i/8, bit i%8; same CustodyBitmap layout as `custodyColumns`).
    pub(crate) indices_bitarray: u128,
}

impl BlobsV4Request {
    /// The result for the blobs in `mempool`, serialized as the response carries it: one entry per
    /// requested hash, or `null` when the clock `now` reads `deadline` or later before the result
    /// is ready.
    ///
    /// Resolving a blob never yields to the runtime, so a timer could not interrupt the loop:
    /// the clock is read on entry, before each transaction holding a blob is read, after each
    /// blob is resolved, and once the result is serialized. A hash the request repeats is
    /// resolved once and answered at each of its positions.
    fn respond_by(
        &self,
        mempool: &Mempool,
        deadline: Instant,
        now: impl Fn() -> Instant,
    ) -> Result<RpcOutput, RpcErr> {
        let expired = || {
            let expired = now() >= deadline;
            if expired {
                debug!("getBlobsV4 ran out of time, returning null");
            }
            expired
        };
        if expired() {
            return Ok(Value::Null.into());
        }

        let mut resolved: HashMap<H256, Option<BlobCellsAndProofsV1>> =
            HashMap::with_capacity(self.versioned_blob_hashes.len());
        for versioned_hash in &self.versioned_blob_hashes {
            if let Entry::Vacant(slot) = resolved.entry(*versioned_hash) {
                let Ok(found) = blob_cells_and_proofs(
                    mempool,
                    *versioned_hash,
                    self.indices_bitarray,
                    &expired,
                )?
                else {
                    return Ok(Value::Null.into());
                };
                slot.insert(found);
                if expired() {
                    return Ok(Value::Null.into());
                }
            }
        }

        let responses: Vec<Option<&BlobCellsAndProofsV1>> = self
            .versioned_blob_hashes
            .iter()
            .map(|versioned_hash| resolved.get(versioned_hash).and_then(Option::as_ref))
            .collect();
        serialize_in_time(&responses, expired)
    }
}

/// `result` as the text the response carries, or `null` when `out_of_time` once it is written. A
/// full request is tens of megabytes of text, so writing it is part of the time the request takes.
fn serialize_in_time<T: Serialize + ?Sized>(
    result: &T,
    out_of_time: impl Fn() -> bool,
) -> Result<RpcOutput, RpcErr> {
    let output = RpcOutput::serialize(result)?;
    if out_of_time() {
        return Ok(Value::Null.into());
    }
    Ok(output)
}

impl RpcHandler for BlobsV4Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 2 {
            return Err(RpcErr::BadParams("Expected 2 params".to_owned()));
        }
        let versioned_blob_hashes = parse_versioned_blob_hashes(params[0].get())?;
        let indices_bitarray = parse_indices_bitarray(&params[1])?;
        Ok(BlobsV4Request {
            versioned_blob_hashes,
            indices_bitarray,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        match self.handle_raw(&context).await? {
            RpcOutput::Value(value) => Ok(value),
            RpcOutput::Raw(raw) => {
                serde_json::from_slice(&raw).map_err(|error| RpcErr::Internal(error.to_string()))
            }
        }
    }
}

impl RawRpcHandler for BlobsV4Request {
    /// The blobs, serialized within the time the request has (see [`Self::respond_by`]).
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        debug!("Received new engine request: getBlobsV4");
        let deadline = Instant::now() + GET_BLOBS_V4_BUDGET;

        // Spec (execution-apis amsterdam.md, getBlobsV4 §5): clients MUST support at
        // least 128 hashes, so exactly MAX must be accepted; reject only above it. This is a
        // property of the request, so it comes before whether the node can serve it.
        if self.versioned_blob_hashes.len() > GET_BLOBS_V1_REQUEST_MAX_SIZE {
            return Err(RpcErr::TooLargeRequest);
        }

        // getBlobsV4 (EIP-8070) is an Amsterdam Engine API method. Per amsterdam.md
        // getBlobsV4 §6, its contract is to return `null` (not a bespoke -38005)
        // while syncing or otherwise unable to serve. That is the `null` literal for the
        // whole response: an array of nulls would claim that each blob was looked up and is
        // missing (§3). The node does not serve the method without a canonical head, whose
        // time is what tells whether Amsterdam is active; while it is syncing, as `eth_syncing`
        // would report it; or before its head is at Amsterdam.
        let storage = &context.storage;
        let head = match storage.durable_canonical_head_hash().await? {
            Some(head_hash) => storage.get_block_header_by_hash(head_hash)?,
            None => None,
        };
        let Some(head) = head else {
            debug!("getBlobsV4 without a canonical head, returning null");
            return Ok(Value::Null.into());
        };
        if let Some(syncer) = &context.syncer
            && let SyncStatus::Syncing(_) =
                sync_status(storage, &context.blockchain, syncer, SYNCED_HEAD_TOLERANCE).await?
        {
            debug!("getBlobsV4 while syncing, returning null");
            return Ok(Value::Null.into());
        }
        if !storage
            .get_chain_config()
            .is_amsterdam_activated(head.timestamp)
        {
            return Ok(Value::Null.into());
        }

        self.respond_by(&context.blockchain.mempool, deadline, Instant::now)
    }
}

/// Parses `value` as an Engine API `DATA` of `N` bytes: a lowercase `0x`, then two hex digits
/// per byte, in either case. The error says what is wrong with the param `name`.
fn parse_fixed_data<const N: usize>(name: &str, value: &str) -> Result<[u8; N], String> {
    let digits = value
        .strip_prefix("0x")
        .ok_or_else(|| format!("{name} must start with 0x"))?;
    let mut bytes = [0u8; N];
    hex::decode_to_slice(digits, &mut bytes)
        .map_err(|error| format!("{name} must be {N} bytes of hex: {error}"))?;
    Ok(bytes)
}

/// Parses `json`, the text of the `versioned_blob_hashes` param: an array of Engine API `DATA`
/// hashes of 32 bytes.
///
/// The hashes are decoded as they are read, and an array of more than
/// [`GET_BLOBS_V1_REQUEST_MAX_SIZE`] is refused as too large (-38004) as soon as an element past
/// the limit starts: neither that element nor anything after it is read, so refusing an array
/// takes no longer the longer it is. Elements are checked in order, so a malformed hash within
/// the limit makes the params invalid (-32602) even in an array that is also too long.
fn parse_versioned_blob_hashes(json: &str) -> Result<Vec<H256>, RpcErr> {
    /// Reads the hashes of the array, and sets `too_many` when it holds more than the limit.
    struct BoundedHashes<'a> {
        too_many: &'a mut bool,
    }

    impl<'de> Visitor<'de> for BoundedHashes<'_> {
        type Value = Vec<H256>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("an array of versioned blob hashes")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut hashes = Vec::with_capacity(
                seq.size_hint()
                    .unwrap_or(0)
                    .min(GET_BLOBS_V1_REQUEST_MAX_SIZE),
            );
            while hashes.len() < GET_BLOBS_V1_REQUEST_MAX_SIZE {
                match seq.next_element::<DataHash>()? {
                    Some(DataHash(hash)) => hashes.push(hash),
                    None => return Ok(hashes),
                }
            }
            seq.next_element_seed(PastTheLimit {
                reached: self.too_many,
            })?;
            Ok(hashes)
        }
    }

    /// An element past the limit, which fails the array without being read.
    struct PastTheLimit<'a> {
        reached: &'a mut bool,
    }

    impl<'de> DeserializeSeed<'de> for PastTheLimit<'_> {
        type Value = ();

        fn deserialize<D: serde::Deserializer<'de>>(self, _: D) -> Result<(), D::Error> {
            *self.reached = true;
            Err(de::Error::custom("too many versioned blob hashes"))
        }
    }

    let mut too_many = false;
    let hashes = serde_json::Deserializer::from_str(json).deserialize_seq(BoundedHashes {
        too_many: &mut too_many,
    });
    if too_many {
        return Err(RpcErr::TooLargeRequest);
    }
    Ok(hashes?)
}

/// A versioned blob hash read as an Engine API `DATA` of 32 bytes.
struct DataHash(H256);

impl<'de> Deserialize<'de> for DataHash {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HashText;

        impl Visitor<'_> for HashText {
            type Value = DataHash;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a versioned blob hash: 0x, then 64 hex digits")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<DataHash, E> {
                parse_fixed_data("versioned_blob_hashes item", text)
                    .map(|bytes| DataHash(H256(bytes)))
                    .map_err(E::custom)
            }
        }

        deserializer.deserialize_str(HashText)
    }
}

/// Parse the 16-byte little-endian hex `indices_bitarray` param (column `i` →
/// byte `i/8`, bit `i%8`; same CustodyBitmap layout as `custodyColumns`).
pub(crate) fn parse_indices_bitarray(value: &RawValue) -> Result<u128, RpcErr> {
    let hex_str = serde_json::from_str::<String>(value.get())
        .map_err(|_| RpcErr::BadParams("indices_bitarray must be a hex string".into()))?;
    parse_fixed_data("indices_bitarray", &hex_str)
        .map(u128::from_le_bytes)
        .map_err(RpcErr::BadParams)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{TestContext, context_without_p2p, default_context_with_storage};
    use ethrex_common::{
        Address, H256,
        types::{
            BYTES_PER_BLOB, BlobsBundle, CELLS_PER_EXT_BLOB, ChainConfig, Commitment, Genesis,
            Proof, kzg_commitment_to_versioned_hash,
        },
    };
    use ethrex_storage::{EngineType, Store};
    use std::cell::Cell;

    fn sample_bundle(count: usize) -> (BlobsBundle, Vec<H256>) {
        let blobs = vec![[1u8; BYTES_PER_BLOB]; count];
        let commitments: Vec<Commitment> = (0..count).map(|i| [i as u8; 48]).collect();
        let proofs: Vec<Proof> = vec![[2u8; 48]; count * CELLS_PER_EXT_BLOB];

        let hashes = commitments
            .iter()
            .map(kzg_commitment_to_versioned_hash)
            .collect();

        let bundle = BlobsBundle {
            blobs,
            commitments,
            proofs,
            version: 1,
        };
        (bundle, hashes)
    }

    fn sample_v0_bundle(count: usize) -> (BlobsBundle, Vec<H256>) {
        let blobs = vec![[1u8; BYTES_PER_BLOB]; count];
        let commitments: Vec<Commitment> = (0..count).map(|i| [i as u8; 48]).collect();
        // v0 (EIP-4844): exactly one blob proof per blob.
        let proofs: Vec<Proof> = vec![[2u8; 48]; count];

        let hashes = commitments
            .iter()
            .map(kzg_commitment_to_versioned_hash)
            .collect();

        let bundle = BlobsBundle {
            blobs,
            commitments,
            proofs,
            version: 0,
        };
        (bundle, hashes)
    }

    fn blob_and_proof(bundle: &BlobsBundle, index: usize) -> BlobAndProofV2 {
        let start = index * CELLS_PER_EXT_BLOB;
        let end = start + CELLS_PER_EXT_BLOB;
        BlobAndProofV2 {
            blob: bundle.blobs[index],
            proofs: bundle.proofs[start..end].to_vec(),
        }
    }

    // `active` gates the blob-serving forks used by these tests: Osaka (getBlobsV3)
    // and Amsterdam (getBlobsV4). Both share the same activation here so the V3 and
    // V4 positive/negative paths can be driven by a single flag.
    fn chain_config(active: bool) -> ChainConfig {
        ChainConfig {
            chain_id: 1,
            shanghai_time: Some(0),
            cancun_time: Some(0),
            prague_time: Some(0),
            osaka_time: active.then_some(0),
            amsterdam_time: active.then_some(0),
            deposit_contract_address: Address::zero(),
            ..Default::default()
        }
    }

    /// A synced node whose canonical head is the genesis block of `chain_config(osaka_active)`.
    async fn context_with_chain_config(osaka_active: bool) -> TestContext {
        let context = context_at_genesis(osaka_active).await;
        context.blockchain.set_synced();
        context
    }

    /// A node whose canonical head is the genesis block of `chain_config(osaka_active)`, and
    /// which reports itself as syncing until its blockchain is marked synced.
    async fn context_at_genesis(osaka_active: bool) -> TestContext {
        // Load the KZG trusted setup up front, as a node does at startup: loading it within a
        // request takes longer than the request's time budget.
        #[cfg(feature = "c-kzg")]
        ethrex_crypto::kzg::compute_cells(&[0; BYTES_PER_BLOB]).expect("a zero blob extends");
        let mut storage =
            Store::new("test-blobs", EngineType::InMemory).expect("Failed to create test store");
        storage
            .add_initial_state(Genesis {
                config: chain_config(osaka_active),
                ..Default::default()
            })
            .await
            .expect("Failed to store the genesis block");
        default_context_with_storage(storage).await
    }

    #[tokio::test]
    async fn blobs_v2_returns_null_when_missing_one() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle(2);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(H256::from_low_u64_be(1), bundle)
            .unwrap();

        let request = BlobsV2Request {
            blob_versioned_hashes: vec![hashes[0], H256::from_low_u64_be(999)],
        };

        let result = request.handle(context.clone()).await.unwrap();
        assert_eq!(result, serde_json::Value::Null);
    }

    #[tokio::test]
    async fn blobs_v2_returns_full_when_all_present() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle(2);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(H256::from_low_u64_be(1), bundle.clone())
            .unwrap();

        let request = BlobsV2Request {
            blob_versioned_hashes: hashes.clone(),
        };

        let result = request.handle(context.clone()).await.unwrap();
        let expected = serde_json::to_value(vec![
            Some(blob_and_proof(&bundle, 0)),
            Some(blob_and_proof(&bundle, 1)),
        ])
        .unwrap();
        assert_eq!(result, expected);
    }

    #[tokio::test]
    async fn blobs_v3_returns_partial_results() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle(2);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(H256::from_low_u64_be(1), bundle.clone())
            .unwrap();

        let request = BlobsV3Request {
            blob_versioned_hashes: vec![hashes[0], H256::from_low_u64_be(999)],
        };

        let result = request.handle(context.clone()).await.unwrap();
        let expected = serde_json::to_value(vec![Some(blob_and_proof(&bundle, 0)), None]).unwrap();
        assert_eq!(result, expected);
    }

    #[tokio::test]
    async fn blobs_v1_returns_v0_proof_before_osaka() {
        let context = context_with_chain_config(false).await;
        let (bundle, hashes) = sample_v0_bundle(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(H256::from_low_u64_be(1), bundle.clone())
            .unwrap();

        let request = BlobsV1Request {
            blob_versioned_hashes: hashes,
        };

        let result = request.handle(context.clone()).await.unwrap();
        let expected = serde_json::to_value(vec![Some(BlobAndProofV1 {
            blob: bundle.blobs[0],
            proof: bundle.proofs[0],
        })])
        .unwrap();
        assert_eq!(result, expected);
    }

    #[tokio::test]
    async fn blobs_v1_returns_null_for_v1_sidecar_before_osaka() {
        // A v1 (cell-proof) sidecar can reach a pre-Osaka mempool, but getBlobsV1 can only
        // serve a single EIP-4844 blob proof, so it must report the blob as unavailable
        // rather than returning a cell proof in the blob-proof field.
        let context = context_with_chain_config(false).await;
        let (bundle, hashes) = sample_bundle(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(H256::from_low_u64_be(1), bundle)
            .unwrap();

        let request = BlobsV1Request {
            blob_versioned_hashes: hashes,
        };

        let result = request.handle(context.clone()).await.unwrap();
        let expected = serde_json::to_value(vec![None::<BlobAndProofV1>]).unwrap();
        assert_eq!(result, expected);
    }

    #[tokio::test]
    async fn blobs_v1_rejects_after_osaka() {
        let context = context_with_chain_config(true).await;
        let request = BlobsV1Request {
            blob_versioned_hashes: vec![H256::from_low_u64_be(1)],
        };

        let err = request.handle(context.clone()).await.unwrap_err();
        assert!(matches!(err, RpcErr::UnsupportedFork(_)));
    }

    #[tokio::test]
    async fn blobs_v3_returns_null_before_osaka() {
        // Pre-Osaka, getBlobsV3 must not error: the spec contract is to return `null`
        // for blobs we don't have (which, pre-Osaka, is all of them). Returning a bespoke
        // -38005 here is a spec misread and spams the CL while the node is still syncing.
        let context = context_with_chain_config(false).await;
        let request = BlobsV3Request {
            blob_versioned_hashes: vec![H256::from_low_u64_be(1), H256::from_low_u64_be(2)],
        };

        let result = request.handle(context.clone()).await.unwrap();
        let expected = serde_json::to_value(vec![None::<BlobAndProofV2>, None]).unwrap();
        assert_eq!(result, expected);
    }

    #[tokio::test]
    async fn blobs_v3_rejects_too_many_hashes() {
        let context = context_with_chain_config(true).await;
        let request = BlobsV3Request {
            blob_versioned_hashes: vec![H256::zero(); GET_BLOBS_V1_REQUEST_MAX_SIZE + 1],
        };

        let err = request.handle(context.clone()).await.unwrap_err();
        assert!(matches!(err, RpcErr::TooLargeRequest));
    }

    #[tokio::test]
    async fn blobs_v3_accepts_exactly_max_size() {
        // Spec: clients MUST support at least MAX hashes, so exactly MAX must not be rejected.
        let context = context_with_chain_config(true).await;
        let request = BlobsV3Request {
            blob_versioned_hashes: vec![H256::zero(); GET_BLOBS_V1_REQUEST_MAX_SIZE],
        };
        let result = request.handle(context.clone()).await;
        assert!(!matches!(result, Err(RpcErr::TooLargeRequest)));
    }

    #[tokio::test]
    async fn blobs_v1_accepts_exactly_max_size_before_osaka() {
        let context = context_with_chain_config(false).await;
        let request = BlobsV1Request {
            blob_versioned_hashes: vec![H256::zero(); GET_BLOBS_V1_REQUEST_MAX_SIZE],
        };
        let result = request.handle(context.clone()).await;
        assert!(!matches!(result, Err(RpcErr::TooLargeRequest)));
    }

    // NOTE: the BlobsV4 (eth/72 / EIP-8070) unit tests were moved to
    // test/tests/rpc/eth72_engine_tests.rs.
    /// Bundle whose proof at absolute index `blob * 128 + col` encodes `(blob, col)`,
    /// so a compact response's proof-to-column mapping can be checked positionally.
    fn sample_bundle_tagged(count: usize) -> (BlobsBundle, Vec<H256>) {
        let blobs = vec![[1u8; BYTES_PER_BLOB]; count];
        let commitments: Vec<Commitment> = (0..count).map(|i| [i as u8; 48]).collect();
        let mut proofs: Vec<Proof> = vec![[0u8; 48]; count * CELLS_PER_EXT_BLOB];
        for blob in 0..count {
            for col in 0..CELLS_PER_EXT_BLOB {
                let proof = &mut proofs[blob * CELLS_PER_EXT_BLOB + col];
                proof[0] = blob as u8;
                proof[1] = col as u8;
            }
        }
        let hashes = commitments
            .iter()
            .map(kzg_commitment_to_versioned_hash)
            .collect();
        let bundle = BlobsBundle {
            blobs,
            commitments,
            proofs,
            version: 1,
        };
        (bundle, hashes)
    }

    /// Bundle as a sparse-blobpool node holds it after eth/72 elision: commitments
    /// and cell proofs are kept, the blobs themselves are gone, so cells can only
    /// come from what was sampled from peers.
    fn sample_bundle_elided(count: usize) -> (BlobsBundle, Vec<H256>) {
        let (mut bundle, hashes) = sample_bundle_tagged(count);
        bundle.blobs.clear();
        (bundle, hashes)
    }

    /// Store sampled cells whose bytes encode `(blob_index, column)`. Seeding the
    /// mempool keeps these tests independent of the `c-kzg` feature: the handler
    /// serves stored cells before it derives any.
    fn seed_cells(context: &TestContext, tx_hash: H256, blob_count: usize, columns: &[usize]) {
        for blob in 0..blob_count {
            seed_blob_cells(context, tx_hash, blob_count, blob, columns);
        }
    }

    /// [`seed_cells`] for a single blob of the transaction.
    fn seed_blob_cells(
        context: &TestContext,
        tx_hash: H256,
        blob_count: usize,
        blob: usize,
        columns: &[usize],
    ) {
        let cells = columns
            .iter()
            .map(|&col| (blob, col, Box::new(tagged_cell(blob, col))))
            .collect();
        context
            .blockchain
            .mempool
            .store_cells(tx_hash, blob_count, cells)
            .unwrap();
    }

    fn tagged_cell(blob: usize, col: usize) -> [u8; BYTES_PER_CELL] {
        let mut cell = [0u8; BYTES_PER_CELL];
        cell[0] = blob as u8;
        cell[1] = col as u8;
        cell
    }

    fn hex_opt_array(value: &Value) -> Vec<Option<Vec<u8>>> {
        value
            .as_array()
            .expect("expected a JSON array")
            .iter()
            .map(|entry| {
                entry
                    .as_str()
                    .map(|s| hex::decode(s.trim_start_matches("0x")).expect("hex-encoded entry"))
            })
            .collect()
    }

    /// Decode the `blob_cells` / `proofs` arrays of one `getBlobsV4` entry, or
    /// `None` when the client reported that blob as unavailable.
    #[allow(clippy::type_complexity)]
    fn v4_entry(
        result: &Value,
        index: usize,
    ) -> Option<(Vec<Option<Vec<u8>>>, Vec<Option<Vec<u8>>>)> {
        let entry = result.as_array().expect("expected a JSON array")[index].as_object()?;
        Some((
            hex_opt_array(&entry["blob_cells"]),
            hex_opt_array(&entry["proofs"]),
        ))
    }

    fn mask_of(columns: &[usize]) -> u128 {
        columns.iter().fold(0u128, |mask, col| mask | 1u128 << col)
    }

    /// The response carries only the mask-selected columns, ascending, so position
    /// `k` holds the k-th requested column — not column `k` of a length-128 matrix
    /// (execution-apis amsterdam.md, `engine_getBlobsV4` §1).
    #[tokio::test]
    async fn blobs_v4_compacts_requested_columns_in_ascending_order() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle_tagged(1);
        let tx_hash = H256::from_low_u64_be(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(tx_hash, bundle)
            .unwrap();
        let columns = [3usize, 7, 100];
        seed_cells(&context, tx_hash, 1, &columns);

        let result = BlobsV4Request {
            versioned_blob_hashes: vec![hashes[0]],
            indices_bitarray: mask_of(&columns),
        }
        .handle(context.clone())
        .await
        .unwrap();

        let (cells, proofs) = v4_entry(&result, 0).expect("blob is available");
        assert_eq!(cells.len(), columns.len());
        assert_eq!(proofs.len(), columns.len());
        for (position, &col) in columns.iter().enumerate() {
            let cell = cells[position].as_ref().expect("requested cell is held");
            assert_eq!((cell[0], cell[1]), (0, col as u8), "cell at {position}");
            let proof = proofs[position]
                .as_ref()
                .expect("proof accompanies its cell");
            assert_eq!((proof[0], proof[1]), (0, col as u8), "proof at {position}");
        }
    }

    /// An empty mask selects nothing, so both matrices are empty rather than 128
    /// nulls.
    #[tokio::test]
    async fn blobs_v4_returns_empty_matrices_for_empty_mask() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle_tagged(1);
        let tx_hash = H256::from_low_u64_be(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(tx_hash, bundle)
            .unwrap();
        seed_cells(&context, tx_hash, 1, &[9]);

        let result = BlobsV4Request {
            versioned_blob_hashes: vec![hashes[0]],
            indices_bitarray: 0,
        }
        .handle(context.clone())
        .await
        .unwrap();

        let (cells, proofs) = v4_entry(&result, 0).expect("blob is available");
        assert!(cells.is_empty());
        assert!(proofs.is_empty());
    }

    #[tokio::test]
    async fn blobs_v4_full_mask_returns_every_column_in_order() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle_tagged(1);
        let tx_hash = H256::from_low_u64_be(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(tx_hash, bundle)
            .unwrap();
        let all: Vec<usize> = (0..CELLS_PER_EXT_BLOB).collect();
        seed_cells(&context, tx_hash, 1, &all);

        let result = BlobsV4Request {
            versioned_blob_hashes: vec![hashes[0]],
            indices_bitarray: u128::MAX,
        }
        .handle(context.clone())
        .await
        .unwrap();

        let (cells, proofs) = v4_entry(&result, 0).expect("blob is available");
        assert_eq!(cells.len(), CELLS_PER_EXT_BLOB);
        assert_eq!(proofs.len(), CELLS_PER_EXT_BLOB);
        for col in all {
            let cell = cells[col].as_ref().expect("cell is held");
            assert_eq!(cell[1], col as u8);
        }
    }

    /// A requested column we do not hold is `null` at its own position, and takes
    /// its proof down with it, leaving the surrounding positions intact
    /// (amsterdam.md `engine_getBlobsV4` §4). Uses an elided bundle, because with
    /// the full blob present every column is derivable and nothing is ever unheld.
    #[tokio::test]
    async fn blobs_v4_nulls_only_the_unheld_requested_columns() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle_elided(1);
        let tx_hash = H256::from_low_u64_be(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(tx_hash, bundle)
            .unwrap();
        // Request three columns but only hold the outer two.
        seed_cells(&context, tx_hash, 1, &[3, 100]);

        let result = BlobsV4Request {
            versioned_blob_hashes: vec![hashes[0]],
            indices_bitarray: mask_of(&[3, 7, 100]),
        }
        .handle(context.clone())
        .await
        .unwrap();

        let (cells, proofs) = v4_entry(&result, 0).expect("blob is available");
        assert_eq!(cells.len(), 3);
        assert_eq!(cells[0].as_ref().expect("column 3 is held")[1], 3);
        assert!(cells[1].is_none(), "column 7 is not held");
        assert!(proofs[1].is_none(), "proof follows its cell");
        assert_eq!(cells[2].as_ref().expect("column 100 is held")[1], 100);
    }

    /// Proofs for the second blob of a bundle live at absolute index
    /// `blob_idx * 128 + col`, so a compact response must not read them from the
    /// first blob's range.
    #[tokio::test]
    async fn blobs_v4_maps_columns_of_a_later_blob() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle_tagged(2);
        let tx_hash = H256::from_low_u64_be(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(tx_hash, bundle)
            .unwrap();
        let columns = [0usize, 42];
        seed_cells(&context, tx_hash, 2, &columns);

        let result = BlobsV4Request {
            versioned_blob_hashes: vec![hashes[1]],
            indices_bitarray: mask_of(&columns),
        }
        .handle(context.clone())
        .await
        .unwrap();

        let (cells, proofs) = v4_entry(&result, 0).expect("second blob is available");
        assert_eq!(cells.len(), columns.len());
        for (position, &col) in columns.iter().enumerate() {
            let cell = cells[position].as_ref().expect("cell is held");
            assert_eq!((cell[0], cell[1]), (1, col as u8), "cell at {position}");
            let proof = proofs[position].as_ref().expect("proof is present");
            assert_eq!((proof[0], proof[1]), (1, col as u8), "proof at {position}");
        }
    }

    /// Unavailable blobs are `null` at their own position; the array keeps the
    /// length and order of the request (amsterdam.md `engine_getBlobsV4` §3).
    #[tokio::test]
    async fn blobs_v4_nulls_unknown_hashes_and_keeps_order() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle_tagged(1);
        let tx_hash = H256::from_low_u64_be(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(tx_hash, bundle)
            .unwrap();
        seed_cells(&context, tx_hash, 1, &[5]);

        let result = BlobsV4Request {
            versioned_blob_hashes: vec![H256::from_low_u64_be(999), hashes[0]],
            indices_bitarray: mask_of(&[5]),
        }
        .handle(context.clone())
        .await
        .unwrap();

        assert_eq!(result.as_array().expect("array").len(), 2);
        assert!(v4_entry(&result, 0).is_none(), "unknown hash is null");
        let (cells, _) = v4_entry(&result, 1).expect("known hash is served");
        assert_eq!(cells[0].as_ref().expect("cell is held")[1], 5);
    }

    #[tokio::test]
    async fn blobs_v4_returns_null_before_amsterdam() {
        let context = context_with_chain_config(false).await;
        let (bundle, hashes) = sample_bundle_tagged(1);
        let tx_hash = H256::from_low_u64_be(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(tx_hash, bundle)
            .unwrap();
        seed_cells(&context, tx_hash, 1, &[0]);

        let result = BlobsV4Request {
            versioned_blob_hashes: vec![hashes[0]],
            indices_bitarray: u128::MAX,
        }
        .handle(context.clone())
        .await
        .unwrap();

        assert_eq!(result, Value::Null);
    }

    #[tokio::test]
    async fn blobs_v4_rejects_too_many_hashes_but_accepts_the_maximum() {
        let context = context_with_chain_config(true).await;
        let at_max = BlobsV4Request {
            versioned_blob_hashes: vec![H256::zero(); GET_BLOBS_V1_REQUEST_MAX_SIZE],
            indices_bitarray: 1,
        }
        .handle(context.clone())
        .await;
        assert!(!matches!(at_max, Err(RpcErr::TooLargeRequest)));

        let over_max = BlobsV4Request {
            versioned_blob_hashes: vec![H256::zero(); GET_BLOBS_V1_REQUEST_MAX_SIZE + 1],
            indices_bitarray: 1,
        }
        .handle(context.clone())
        .await;
        assert!(matches!(over_max, Err(RpcErr::TooLargeRequest)));
    }

    /// With no sampled cells the handler falls back to deriving them from the full
    /// blob, which is the path hive's `execute` mode exercises: blob txs arrive over
    /// `eth_sendRawTransaction`, so nothing is ever sampled from peers.
    #[cfg(feature = "c-kzg")]
    #[tokio::test]
    async fn blobs_v4_derives_cells_when_none_were_sampled() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle_tagged(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(H256::from_low_u64_be(1), bundle.clone())
            .unwrap();
        let columns = [0usize, 64, 127];

        let result = BlobsV4Request {
            versioned_blob_hashes: vec![hashes[0]],
            indices_bitarray: mask_of(&columns),
        }
        .handle(context.clone())
        .await
        .unwrap();

        let expected = ethrex_crypto::kzg::compute_cells(&bundle.blobs[0]).unwrap();
        let (cells, proofs) = v4_entry(&result, 0).expect("blob is available");
        assert_eq!(cells.len(), columns.len());
        for (position, &col) in columns.iter().enumerate() {
            let cell = cells[position].as_ref().expect("cell was derived");
            assert_eq!(
                cell.as_slice(),
                expected[col].as_slice(),
                "cell at {position}"
            );
            assert!(proofs[position].is_some(), "proof at {position}");
        }
    }

    async fn blobs_v4(context: &RpcApiContext, hashes: &[H256], mask: u128) -> Value {
        BlobsV4Request {
            versioned_blob_hashes: hashes.to_vec(),
            indices_bitarray: mask,
        }
        .handle(context.clone())
        .await
        .unwrap()
    }

    /// Adds an elided bundle of `count` blobs, whose cells only come from [`seed_cells`].
    fn add_elided_bundle(context: &TestContext, tx_hash: H256, count: usize) -> Vec<H256> {
        let (bundle, hashes) = sample_bundle_elided(count);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(tx_hash, bundle)
            .unwrap();
        hashes
    }

    /// Masks that select nothing, the first and last columns, and everything.
    fn boundary_masks() -> [u128; 5] {
        [
            0,
            mask_of(&[0]),
            mask_of(&[127]),
            mask_of(&[0, 127]),
            u128::MAX,
        ]
    }

    #[tokio::test]
    async fn blobs_v4_entry_has_the_field_names_of_the_spec() {
        let context = context_with_chain_config(true).await;
        let tx_hash = H256::from_low_u64_be(1);
        let hashes = add_elided_bundle(&context, tx_hash, 1);
        seed_cells(&context, tx_hash, 1, &[3]);

        let result = blobs_v4(&context, &hashes, mask_of(&[3, 4])).await;
        let entry = result[0].as_object().expect("blob is available");
        let keys: Vec<_> = entry.keys().map(String::as_str).collect();
        assert_eq!(keys, ["blob_cells", "proofs"]);
    }

    #[tokio::test]
    async fn blobs_v4_serves_exactly_the_columns_of_the_mask() {
        let context = context_with_chain_config(true).await;
        let tx_hash = H256::from_low_u64_be(1);
        let hashes = add_elided_bundle(&context, tx_hash, 1);
        let all: Vec<usize> = (0..CELLS_PER_EXT_BLOB).collect();
        seed_cells(&context, tx_hash, 1, &all);

        // The columns around the edges of the bitarray's bytes and of its two halves.
        for columns in [
            [].as_slice(),
            &[0],
            &[7],
            &[8],
            &[63],
            &[64],
            &[127],
            &[0, 7, 8, 63, 64, 127],
            &[1, 2, 30, 65, 126],
            &all,
        ] {
            let result = blobs_v4(&context, &hashes, mask_of(columns)).await;
            let (cells, proofs) = v4_entry(&result, 0).expect("blob is available");
            let expected_cells: Vec<_> = columns
                .iter()
                .map(|&col| Some(tagged_cell(0, col).to_vec()))
                .collect();
            assert_eq!(cells, expected_cells, "cells of columns {columns:?}");
            let expected_proofs: Vec<_> = columns
                .iter()
                .map(|&col| {
                    let mut proof = vec![0u8; 48];
                    proof[1] = col as u8;
                    Some(proof)
                })
                .collect();
            assert_eq!(proofs, expected_proofs, "proofs of columns {columns:?}");
        }
    }

    /// The mask selects what an entry carries, never whether there is one.
    #[tokio::test]
    async fn blobs_v4_availability_does_not_depend_on_the_mask() {
        let context = context_with_chain_config(true).await;
        let without_cells = H256::from_low_u64_be(1);
        let missing = add_elided_bundle(&context, without_cells, 1);
        for mask in boundary_masks() {
            assert_eq!(
                blobs_v4(&context, &missing, mask).await,
                serde_json::json!([null]),
                "mask {mask:#x}"
            );
        }

        // One held cell, outside of every mask but the full one.
        seed_cells(&context, without_cells, 1, &[100]);
        for mask in boundary_masks() {
            let result = blobs_v4(&context, &missing, mask).await;
            let (cells, proofs) = v4_entry(&result, 0).expect("blob is available");
            assert_eq!(cells.len(), mask.count_ones() as usize);
            assert_eq!(proofs.len(), mask.count_ones() as usize);
            let served = usize::from(mask == u128::MAX);
            assert_eq!(cells.iter().flatten().count(), served, "mask {mask:#x}");
            assert_eq!(proofs.iter().flatten().count(), served, "mask {mask:#x}");
        }
        assert_eq!(
            blobs_v4(&context, &missing, 0).await,
            serde_json::json!([{"blob_cells": [], "proofs": []}])
        );
        assert_eq!(
            blobs_v4(&context, &missing, mask_of(&[0])).await,
            serde_json::json!([{"blob_cells": [null], "proofs": [null]}])
        );
    }

    #[tokio::test]
    async fn blobs_v4_judges_each_blob_of_a_transaction_on_its_own() {
        let context = context_with_chain_config(true).await;
        let tx_hash = H256::from_low_u64_be(1);
        let hashes = add_elided_bundle(&context, tx_hash, 2);
        seed_blob_cells(&context, tx_hash, 2, 1, &[5]);

        for mask in [0, mask_of(&[5]), mask_of(&[6]), u128::MAX] {
            let result = blobs_v4(&context, &hashes, mask).await;
            assert_eq!(result.as_array().unwrap().len(), 2);
            assert!(v4_entry(&result, 0).is_none(), "mask {mask:#x}");
            let (cells, _) = v4_entry(&result, 1).expect("second blob is available");
            assert_eq!(cells.len(), mask.count_ones() as usize);
        }
        let result = blobs_v4(&context, &hashes, mask_of(&[5])).await;
        let (cells, _) = v4_entry(&result, 1).unwrap();
        assert_eq!(cells, [Some(tagged_cell(1, 5).to_vec())]);
    }

    #[tokio::test]
    async fn blobs_v4_answers_repeated_hashes_in_request_order() {
        let context = context_with_chain_config(true).await;
        let tx_hash = H256::from_low_u64_be(1);
        let hashes = add_elided_bundle(&context, tx_hash, 2);
        seed_cells(&context, tx_hash, 2, &[5]);
        let unknown = H256::from_low_u64_be(999);

        let request = [hashes[1], hashes[0], unknown, hashes[1], hashes[0], unknown];
        let result = blobs_v4(&context, &request, mask_of(&[5])).await;
        let blobs: Vec<_> = (0..request.len())
            .map(|index| {
                let (cells, _) = v4_entry(&result, index)?;
                cells[0].as_ref().map(|cell| cell[0])
            })
            .collect();
        assert_eq!(
            blobs,
            [Some(1), Some(0), None, Some(1), Some(0), None],
            "each entry answers the hash at its position"
        );
    }

    /// A cell counts only together with its proof, both for serving it and for the blob being
    /// available.
    #[tokio::test]
    async fn blobs_v4_does_not_serve_a_cell_without_its_proof() {
        let context = context_with_chain_config(true).await;
        let tx_hash = H256::from_low_u64_be(1);
        let (mut bundle, hashes) = sample_bundle_elided(1);
        bundle.proofs.truncate(64);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(tx_hash, bundle)
            .unwrap();

        seed_cells(&context, tx_hash, 1, &[64]);
        for mask in [0, mask_of(&[64]), u128::MAX] {
            assert_eq!(
                blobs_v4(&context, &hashes, mask).await,
                serde_json::json!([null]),
                "mask {mask:#x}"
            );
        }

        seed_cells(&context, tx_hash, 1, &[63]);
        let result = blobs_v4(&context, &hashes, mask_of(&[63, 64])).await;
        let (cells, proofs) = v4_entry(&result, 0).expect("column 63 has a cell and a proof");
        assert_eq!(cells, [Some(tagged_cell(0, 63).to_vec()), None]);
        assert!(proofs[0].is_some());
        assert!(proofs[1].is_none());
    }

    /// Without KZG support the cells of a full blob cannot be derived, so the blob is available
    /// only through stored cells.
    #[cfg(not(feature = "c-kzg"))]
    #[tokio::test]
    async fn blobs_v4_full_blob_needs_stored_cells_without_kzg() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle_tagged(1);
        let tx_hash = H256::from_low_u64_be(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(tx_hash, bundle)
            .unwrap();
        for mask in boundary_masks() {
            assert_eq!(
                blobs_v4(&context, &hashes, mask).await,
                serde_json::json!([null]),
                "mask {mask:#x}"
            );
        }

        seed_cells(&context, tx_hash, 1, &[100]);
        for mask in boundary_masks() {
            let result = blobs_v4(&context, &hashes, mask).await;
            assert!(v4_entry(&result, 0).is_some(), "mask {mask:#x}");
        }
    }

    #[cfg(feature = "c-kzg")]
    #[tokio::test]
    async fn blobs_v4_full_blob_is_available_for_every_mask() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle_tagged(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(H256::from_low_u64_be(1), bundle)
            .unwrap();
        for mask in boundary_masks() {
            let result = blobs_v4(&context, &hashes, mask).await;
            let (cells, proofs) = v4_entry(&result, 0).expect("blob is available");
            assert_eq!(cells.len(), mask.count_ones() as usize);
            assert!(cells.iter().all(Option::is_some), "mask {mask:#x}");
            assert!(proofs.iter().all(Option::is_some), "mask {mask:#x}");
        }
    }

    #[cfg(feature = "c-kzg")]
    #[tokio::test]
    async fn blobs_v4_prefers_stored_cells_over_derived_ones() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle_tagged(1);
        let tx_hash = H256::from_low_u64_be(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(tx_hash, bundle.clone())
            .unwrap();
        seed_cells(&context, tx_hash, 1, &[3]);

        let derived = ethrex_crypto::kzg::compute_cells(&bundle.blobs[0]).unwrap();
        let result = blobs_v4(&context, &hashes, mask_of(&[2, 3, 4])).await;
        let (cells, _) = v4_entry(&result, 0).expect("blob is available");
        assert_eq!(
            cells,
            [
                Some(derived[2].to_vec()),
                Some(tagged_cell(0, 3).to_vec()),
                Some(derived[4].to_vec()),
            ]
        );
    }

    /// A blob whose cells cannot be derived is worth what its stored cells are, whatever the
    /// mask selects: with none stored it is missing even for the empty mask, which derives
    /// nothing.
    #[cfg(feature = "c-kzg")]
    #[tokio::test]
    async fn blobs_v4_failed_derivation_leaves_only_the_stored_cells() {
        let context = context_with_chain_config(true).await;
        let (mut bundle, hashes) = sample_bundle_tagged(1);
        // Not a sequence of field elements, so KZG rejects it.
        bundle.blobs[0] = [0xff; BYTES_PER_BLOB];
        assert!(ethrex_crypto::kzg::compute_cells(&bundle.blobs[0]).is_err());
        let tx_hash = H256::from_low_u64_be(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(tx_hash, bundle)
            .unwrap();
        let mask = mask_of(&[3, 4]);
        for mask in [0, mask, u128::MAX] {
            assert_eq!(
                blobs_v4(&context, &hashes, mask).await,
                serde_json::json!([null]),
                "mask {mask:#x}"
            );
        }

        seed_cells(&context, tx_hash, 1, &[3]);
        assert_eq!(
            blobs_v4(&context, &hashes, 0).await,
            serde_json::json!([{"blob_cells": [], "proofs": []}])
        );
        let result = blobs_v4(&context, &hashes, mask).await;
        let (cells, _) = v4_entry(&result, 0).expect("column 3 is held");
        assert_eq!(cells, [Some(tagged_cell(0, 3).to_vec()), None]);
    }

    /// One word of the blob at or above the field modulus is enough for KZG to reject it.
    #[cfg(feature = "c-kzg")]
    #[test]
    fn a_blob_is_canonical_only_below_the_modulus_in_every_word() {
        let modulus =
            hex_literal::hex!("73eda753299d7d483339d80809a1d80553bda402fffe5bfeffffffff00000001");
        let mut below = modulus;
        below[31] = 0;
        let mut blob = [0u8; BYTES_PER_BLOB];
        assert!(is_canonical_blob(&blob));
        for (word, canonical) in [(below, true), (modulus, false), ([0xff; 32], false)] {
            blob[BYTES_PER_BLOB - 32..].copy_from_slice(&word);
            assert_eq!(is_canonical_blob(&blob), canonical, "{word:02x?}");
            assert_eq!(
                ethrex_crypto::kzg::compute_cells(&blob).is_ok(),
                canonical,
                "{word:02x?}"
            );
        }
    }

    /// The cells and proofs served for a blob verify against its KZG commitment at their own
    /// columns, held and derived ones alike.
    #[cfg(feature = "c-kzg")]
    #[tokio::test]
    async fn blobs_v4_serves_cells_that_verify_against_the_commitment() {
        use ethrex_crypto::kzg::{
            blob_to_commitment_and_cell_proofs, compute_cells, verify_cell_kzg_proof_batch_partial,
        };
        let context = context_with_chain_config(true).await;
        let mut blob = [0u8; BYTES_PER_BLOB];
        for (index, word) in blob.as_chunks_mut::<32>().0.iter_mut().enumerate() {
            // Eight bytes of each word vary, so every word stays below the field modulus.
            let value = (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            word[24..].copy_from_slice(&value.to_be_bytes());
        }
        let (commitment, cell_proofs) = blob_to_commitment_and_cell_proofs(&blob).unwrap();
        let tx_hash = H256::from_low_u64_be(1);
        let mempool = &context.blockchain.mempool;
        mempool
            .add_blobs_bundle(
                tx_hash,
                BlobsBundle {
                    blobs: vec![blob],
                    commitments: vec![commitment],
                    proofs: cell_proofs,
                    version: 1,
                },
            )
            .unwrap();
        // Column 5 is held, the others are derived.
        let all_cells = compute_cells(&blob).unwrap();
        mempool
            .store_cells(tx_hash, 1, vec![(0, 5, Box::new(all_cells[5]))])
            .unwrap();

        let columns = [0usize, 5, 64, 127];
        let hash = kzg_commitment_to_versioned_hash(&commitment);
        let result = blobs_v4(&context, &[hash], mask_of(&columns)).await;
        let (cells, proofs) = v4_entry(&result, 0).expect("blob is available");
        let cells: Vec<[u8; BYTES_PER_CELL]> = cells
            .into_iter()
            .map(|cell| cell.unwrap().try_into().unwrap())
            .collect();
        let proofs: Vec<Proof> = proofs
            .into_iter()
            .map(|proof| proof.unwrap().try_into().unwrap())
            .collect();
        let commitments = vec![commitment; columns.len()];
        let indices: Vec<u64> = columns.iter().map(|&col| col as u64).collect();
        assert!(matches!(
            verify_cell_kzg_proof_batch_partial(&commitments, &indices, &cells, &proofs),
            Ok(true)
        ));
        // The same cells and proofs do not verify at other columns.
        let shifted: Vec<u64> = indices.iter().map(|index| (index + 1) % 128).collect();
        assert!(!matches!(
            verify_cell_kzg_proof_batch_partial(&commitments, &shifted, &cells, &proofs),
            Ok(true)
        ));
    }

    /// Transactions that share a blob each contribute the cells they hold, and a cell is served
    /// with the proof of the transaction that holds it.
    #[tokio::test]
    async fn blobs_v4_combines_the_cells_of_every_holder() {
        let context = context_with_chain_config(true).await;
        let first = H256::from_low_u64_be(1);
        let hashes = add_elided_bundle(&context, first, 1);
        // The second holder's proofs carry a mark, to tell whose proof is served.
        let second = H256::from_low_u64_be(2);
        let (mut bundle, _) = sample_bundle_elided(1);
        for proof in &mut bundle.proofs {
            proof[2] = 2;
        }
        context
            .blockchain
            .mempool
            .add_blobs_bundle(second, bundle)
            .unwrap();
        seed_cells(&context, first, 1, &[3]);
        seed_cells(&context, second, 1, &[7]);

        let result = blobs_v4(&context, &hashes, mask_of(&[3, 7, 9])).await;
        let (cells, proofs) = v4_entry(&result, 0).expect("blob is available");
        assert_eq!(
            cells,
            [
                Some(tagged_cell(0, 3).to_vec()),
                Some(tagged_cell(0, 7).to_vec()),
                None
            ]
        );
        let marks: Vec<_> = proofs
            .iter()
            .map(|proof| proof.as_ref().map(|proof| proof[2]))
            .collect();
        assert_eq!(marks, [Some(0), Some(2), None]);
        // Either holder's cells make the blob available, the mask selecting none of them.
        assert_eq!(
            blobs_v4(&context, &hashes, 0).await,
            serde_json::json!([{"blob_cells": [], "proofs": []}])
        );
    }

    /// A holder's cell is not paired with another holder's proof: the proof a cell is served
    /// with is the one it was checked against.
    #[tokio::test]
    async fn blobs_v4_does_not_pair_a_cell_with_another_holders_proof() {
        let context = context_with_chain_config(true).await;
        let without_proof = H256::from_low_u64_be(1);
        let (mut bundle, hashes) = sample_bundle_elided(1);
        bundle.proofs.truncate(64);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(without_proof, bundle)
            .unwrap();
        seed_cells(&context, without_proof, 1, &[100]);
        add_elided_bundle(&context, H256::from_low_u64_be(2), 1);

        for mask in [0, mask_of(&[100]), u128::MAX] {
            assert_eq!(
                blobs_v4(&context, &hashes, mask).await,
                serde_json::json!([null]),
                "mask {mask:#x}"
            );
        }
    }

    /// A sidecar can repeat a commitment, and the cells of a transaction are held by position:
    /// a cell held only at the first position of the blob is served, with the proof of that
    /// position.
    #[tokio::test]
    async fn blobs_v4_serves_a_cell_held_at_the_first_of_repeated_positions() {
        let context = context_with_chain_config(true).await;
        let (mut bundle, hashes) = sample_bundle_elided(2);
        bundle.commitments[1] = bundle.commitments[0];
        let tx_hash = H256::from_low_u64_be(1);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(tx_hash, bundle)
            .unwrap();
        seed_blob_cells(&context, tx_hash, 2, 0, &[3]);

        let result = blobs_v4(&context, &hashes[..1], mask_of(&[3])).await;
        let (cells, proofs) = v4_entry(&result, 0).expect("blob is available");
        assert_eq!(cells, [Some(tagged_cell(0, 3).to_vec())]);
        let tags: Vec<_> = proofs
            .iter()
            .map(|proof| proof.as_ref().map(|proof| (proof[0], proof[1])))
            .collect();
        assert_eq!(tags, [Some((0, 3))]);
    }

    /// A holder of the full blob does not hide the cells another transaction holds for it.
    /// Without KZG cell support the full blob serves nothing; with it, it serves the columns no
    /// transaction holds a cell for.
    #[tokio::test]
    async fn blobs_v4_a_full_holder_does_not_hide_the_cells_of_another() {
        let context = context_with_chain_config(true).await;
        let (full_bundle, hashes) = sample_bundle_tagged(1);
        // The lowest hash, so the full holder comes first.
        context
            .blockchain
            .mempool
            .add_blobs_bundle(H256::from_low_u64_be(1), full_bundle.clone())
            .unwrap();
        let sampled = H256::from_low_u64_be(2);
        add_elided_bundle(&context, sampled, 1);
        seed_cells(&context, sampled, 1, &[3]);

        let result = blobs_v4(&context, &hashes, mask_of(&[3, 4])).await;
        let (cells, proofs) = v4_entry(&result, 0).expect("blob is available");
        assert_eq!(cells[0], Some(tagged_cell(0, 3).to_vec()));
        assert!(proofs[0].is_some());
        #[cfg(feature = "c-kzg")]
        {
            let derived = ethrex_crypto::kzg::compute_cells(&full_bundle.blobs[0]).unwrap();
            assert_eq!(cells[1], Some(derived[4].to_vec()));
            assert!(proofs[1].is_some());
        }
        #[cfg(not(feature = "c-kzg"))]
        {
            assert_eq!(cells[1], None);
            assert_eq!(proofs[1], None);
        }
        assert_eq!(
            blobs_v4(&context, &hashes, 0).await,
            serde_json::json!([{"blob_cells": [], "proofs": []}])
        );
    }

    /// A full holder whose proofs stop before a requested column does not hide a later full
    /// holder that carries the proof of that column: the columns are derived from the blob of the
    /// holder whose proofs cover them and served with those proofs.
    #[cfg(feature = "c-kzg")]
    #[tokio::test]
    async fn blobs_v4_derives_from_the_full_holder_with_the_requested_proofs() {
        let context = context_with_chain_config(true).await;
        let (mut partial, hashes) = sample_bundle_tagged(1);
        partial.proofs.truncate(64);
        // The lowest hash, so the holder whose proofs stop at column 63 comes first.
        context
            .blockchain
            .mempool
            .add_blobs_bundle(H256::from_low_u64_be(1), partial)
            .unwrap();
        // The complete holder's proofs carry a mark, to tell whose proof is served.
        let (mut complete, _) = sample_bundle_tagged(1);
        for proof in &mut complete.proofs {
            proof[2] = 2;
        }
        let derived = ethrex_crypto::kzg::compute_cells(&complete.blobs[0]).unwrap();
        context
            .blockchain
            .mempool
            .add_blobs_bundle(H256::from_low_u64_be(2), complete)
            .unwrap();

        let result = blobs_v4(&context, &hashes, mask_of(&[3, 100])).await;
        let (cells, proofs) = v4_entry(&result, 0).expect("blob is available");
        assert_eq!(
            cells,
            [Some(derived[3].to_vec()), Some(derived[100].to_vec())]
        );
        let tags: Vec<_> = proofs
            .iter()
            .map(|proof| proof.as_ref().map(|proof| (proof[1], proof[2])))
            .collect();
        assert_eq!(tags, [Some((3, 2)), Some((100, 2))]);
    }

    /// The size of the request is checked before whether the node can serve it.
    #[tokio::test]
    async fn blobs_v4_size_limit_applies_before_amsterdam() {
        let context = context_with_chain_config(false).await;
        let at_max = vec![H256::zero(); GET_BLOBS_V1_REQUEST_MAX_SIZE];
        assert_eq!(blobs_v4(&context, &at_max, 1).await, Value::Null);

        let error = BlobsV4Request {
            versioned_blob_hashes: vec![H256::zero(); GET_BLOBS_V1_REQUEST_MAX_SIZE + 1],
            indices_bitarray: 1,
        }
        .handle(context.clone())
        .await
        .unwrap_err();
        assert_eq!(crate::utils::RpcErrorMetadata::from(error).code, -38004);
    }

    /// The answer of [`BlobsV4Request::respond_by`], read back from the text it goes out as.
    fn respond_by(
        request: &BlobsV4Request,
        mempool: &Mempool,
        deadline: Instant,
        now: impl Fn() -> Instant,
    ) -> Value {
        match request.respond_by(mempool, deadline, now).unwrap() {
            RpcOutput::Value(value) => value,
            RpcOutput::Raw(raw) => serde_json::from_slice(&raw).unwrap(),
        }
    }

    #[tokio::test]
    async fn blobs_v4_returns_null_once_the_deadline_passes() {
        let context = context_with_chain_config(true).await;
        let tx_hash = H256::from_low_u64_be(1);
        let hashes = add_elided_bundle(&context, tx_hash, 1);
        seed_cells(&context, tx_hash, 1, &[5]);
        let request = BlobsV4Request {
            versioned_blob_hashes: hashes,
            indices_bitarray: mask_of(&[5]),
        };
        let mempool = &context.blockchain.mempool;

        let expired = Instant::now();
        assert_eq!(
            respond_by(&request, mempool, expired, Instant::now),
            Value::Null
        );

        let distant = Instant::now() + Duration::from_secs(3600);
        let result = respond_by(&request, mempool, distant, Instant::now);
        assert!(v4_entry(&result, 0).is_some());
    }

    /// A clock that reads `start`, then one second later each time it is read again.
    fn ticking_clock(start: Instant) -> impl Fn() -> Instant {
        let reads = Cell::new(0u64);
        move || {
            let now = start + Duration::from_secs(reads.get());
            reads.set(reads.get() + 1);
            now
        }
    }

    /// [`ticking_clock`] that counts its reads in `reads` and, before each, calls `on_read` with
    /// the number of reads made so far.
    fn counting_clock<'a>(
        start: Instant,
        reads: &'a Cell<u64>,
        on_read: impl Fn(u64) + 'a,
    ) -> impl Fn() -> Instant + 'a {
        move || {
            on_read(reads.get());
            let now = start + Duration::from_secs(reads.get());
            reads.set(reads.get() + 1);
            now
        }
    }

    /// Two held blobs of one transaction and a request for both. With [`ticking_clock`],
    /// answering it reads the clock at 0 s on entry, at 1 s before the holder of the first blob
    /// is read, at 2 s after that blob, at 3 s and 4 s likewise for the second, and at 5 s once
    /// the response is serialized.
    fn two_blob_request(context: &TestContext) -> BlobsV4Request {
        let tx_hash = H256::from_low_u64_be(1);
        let hashes = add_elided_bundle(context, tx_hash, 2);
        seed_cells(context, tx_hash, 2, &[5]);
        BlobsV4Request {
            versioned_blob_hashes: hashes,
            indices_bitarray: mask_of(&[5]),
        }
    }

    /// A request is answered only before its deadline, which the clock may pass on entry, while
    /// the last blob is resolved, or while the response is serialized.
    #[tokio::test]
    async fn blobs_v4_deadline_holds_from_entry_to_the_serialized_response() {
        let context = context_with_chain_config(true).await;
        let mempool = &context.blockchain.mempool;
        let start = Instant::now();

        let empty = BlobsV4Request {
            versioned_blob_hashes: vec![],
            indices_bitarray: 0,
        };
        assert_eq!(
            respond_by(&empty, mempool, start, ticking_clock(start)),
            Value::Null,
            "already expired"
        );
        let result = respond_by(
            &empty,
            mempool,
            start + Duration::from_secs(5),
            ticking_clock(start),
        );
        assert_eq!(result, serde_json::json!([]));

        let request = two_blob_request(&context);
        for (deadline_ms, answered) in [(3_500, false), (4_500, false), (5_500, true)] {
            let deadline = start + Duration::from_millis(deadline_ms);
            let result = respond_by(&request, mempool, deadline, ticking_clock(start));
            assert_eq!(
                result != Value::Null,
                answered,
                "deadline at {deadline_ms} ms"
            );
        }
    }

    /// A result that takes `takes` to serialize, by the clock `now`.
    struct SlowToSerialize<'a> {
        now: &'a Cell<Instant>,
        takes: Duration,
    }

    impl Serialize for SlowToSerialize<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            self.now.set(self.now.get() + self.takes);
            serializer.serialize_str("written")
        }
    }

    /// Writing the text of the answer is part of the time a request takes: text finished in time
    /// goes out as it was written, and text finished at the deadline or later is not sent.
    #[test]
    fn blobs_v4_answer_serialized_past_the_deadline_is_null() {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(1);
        for (takes_ms, expected) in [
            (0, Some("\"written\"")),
            (999, Some("\"written\"")),
            (1_000, None),
            (5_000, None),
        ] {
            let now = Cell::new(start);
            let result = SlowToSerialize {
                now: &now,
                takes: Duration::from_millis(takes_ms),
            };
            let output = serialize_in_time(&result, || now.get() >= deadline).unwrap();
            match (output, expected) {
                (RpcOutput::Raw(text), Some(expected)) => {
                    assert_eq!(text, expected, "{takes_ms} ms")
                }
                (RpcOutput::Value(Value::Null), None) => {}
                (output, _) => panic!("serialized in {takes_ms} ms: {output:?}"),
            }
        }
    }

    /// The authenticated endpoint sends the text the deadline was checked after, instead of
    /// serializing the answer again, for a request on its own and in a batch.
    #[tokio::test]
    async fn blobs_v4_goes_out_as_the_text_serialized_in_time() {
        use crate::rpc::{dispatch_authrpc_request, handle_authrpc_request, map_authrpc_requests};

        let context = context_with_chain_config(true).await;
        let tx_hash = H256::from_low_u64_be(1);
        let columns = [3usize, 5, 7];
        let mut hashes = add_elided_bundle(&context, tx_hash, 2);
        seed_cells(&context, tx_hash, 2, &columns);
        hashes.insert(1, H256::from_low_u64_be(999));
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "engine_getBlobsV4",
            "params": [hashes, format!("0x{}", hex::encode(mask_of(&columns).to_le_bytes()))],
        })
        .to_string();
        let request: RpcRequest = serde_json::from_str(&body).unwrap();

        let tree = map_authrpc_requests(&request, context.clone())
            .await
            .unwrap();
        let served: Vec<_> = (0..3)
            .map(|index| v4_entry(&tree, index).is_some())
            .collect();
        assert_eq!(served, [true, false, true]);
        let Ok(RpcOutput::Raw(text)) = dispatch_authrpc_request(&request, context.clone()).await
        else {
            panic!("the answer is not serialized yet");
        };
        assert_eq!(serde_json::from_slice::<Value>(&text).unwrap(), tree);

        for (body, result) in [
            (body.clone(), "/result"),
            (format!("[{body},{body}]"), "/1/result"),
        ] {
            let response =
                handle_authrpc_request(axum::extract::State(context.clone()), body, None, None)
                    .await
                    .unwrap();
            let response = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let response: Value = serde_json::from_slice(&response).unwrap();
            assert_eq!(response.pointer(result), Some(&tree), "{result}");
        }
    }

    /// A hash the request repeats is resolved once, so it takes from the time budget once.
    #[tokio::test]
    async fn blobs_v4_resolves_a_repeated_hash_once() {
        let context = context_with_chain_config(true).await;
        let mempool = &context.blockchain.mempool;
        let mut request = two_blob_request(&context);
        let (first, second) = (
            request.versioned_blob_hashes[0],
            request.versioned_blob_hashes[1],
        );
        request.versioned_blob_hashes = vec![first, first, second, first, second];

        // Two blobs resolved, as in `two_blob_request`, however many times each is asked for.
        let start = Instant::now();
        let deadline = start + Duration::from_millis(5_500);
        let result = respond_by(&request, mempool, deadline, ticking_clock(start));
        let blobs: Vec<_> = (0..5)
            .map(|index| v4_entry(&result, index).expect("blob is available").0[0].clone())
            .collect();
        let [a, b] = [tagged_cell(0, 5).to_vec(), tagged_cell(1, 5).to_vec()];
        assert_eq!(
            blobs,
            [
                Some(a.clone()),
                Some(a.clone()),
                Some(b.clone()),
                Some(a),
                Some(b)
            ]
        );
    }

    /// One blob held by ten transactions, the first with its cell at column 1, the second at
    /// columns 1 and 2, and so on, and a request for the columns `requested` of it. With
    /// [`ticking_clock`], answering a request for column 10 reads the clock at 0 s on entry, at 1 s
    /// to 10 s before each holder is read, at 11 s after the blob, and at 12 s once the response is
    /// serialized.
    fn widely_held_blob_request(context: &TestContext, requested: &[usize]) -> BlobsV4Request {
        let mut hashes = Vec::new();
        for holder in 1..=10 {
            let tx_hash = H256::from_low_u64_be(holder);
            hashes = add_elided_bundle(context, tx_hash, 1);
            let columns: Vec<usize> = (1..=holder as usize).collect();
            seed_cells(context, tx_hash, 1, &columns);
        }
        BlobsV4Request {
            versioned_blob_hashes: hashes,
            indices_bitarray: mask_of(requested),
        }
    }

    /// The deadline is checked before each transaction holding a blob is read, so a blob many
    /// transactions hold cannot carry a request past its deadline: the lookup stops at the first
    /// clock read past it and reads none of the remaining holders.
    #[tokio::test]
    async fn blobs_v4_deadline_stops_the_lookup_between_the_holders_of_a_blob() {
        let context = context_with_chain_config(true).await;
        let mempool = &context.blockchain.mempool;
        let request = widely_held_blob_request(&context, &[1, 10]);
        let start = Instant::now();

        let reads = Cell::new(0);
        let deadline = start + Duration::from_millis(2_500);
        let result = respond_by(
            &request,
            mempool,
            deadline,
            counting_clock(start, &reads, |_| {}),
        );
        assert_eq!(result, Value::Null);
        assert_eq!(
            reads.get(),
            4,
            "on entry, before two holders in time, and before a third past the deadline"
        );

        let reads = Cell::new(0);
        let deadline = start + Duration::from_millis(12_500);
        let result = respond_by(
            &request,
            mempool,
            deadline,
            counting_clock(start, &reads, |_| {}),
        );
        assert_eq!(
            v4_entry(&result, 0).expect("blob is available").0,
            [
                Some(tagged_cell(0, 1).to_vec()),
                Some(tagged_cell(0, 10).to_vec())
            ]
        );
        assert_eq!(
            reads.get(),
            13,
            "on entry, before each of ten holders, after the blob, and once serialized"
        );
    }

    /// The holders of a blob are read only until the blob is known to be available and every
    /// requested column is served, so the rest of them cost a request nothing.
    #[tokio::test]
    async fn blobs_v4_reads_no_more_holders_than_the_requested_columns_need() {
        let context = context_with_chain_config(true).await;
        let mempool = &context.blockchain.mempool;
        let start = Instant::now();
        let distant = start + Duration::from_secs(3600);
        for (requested, holders_read) in [
            ([].as_slice(), 1),
            (&[1], 1),
            (&[2], 2),
            (&[1, 4], 4),
            (&[1, 10], 10),
        ] {
            let request = widely_held_blob_request(&context, requested);
            let reads = Cell::new(0);
            let result = respond_by(
                &request,
                mempool,
                distant,
                counting_clock(start, &reads, |_| {}),
            );
            let (cells, _) = v4_entry(&result, 0).expect("blob is available");
            let expected: Vec<_> = requested
                .iter()
                .map(|&col| Some(tagged_cell(0, col).to_vec()))
                .collect();
            assert_eq!(cells, expected, "columns {requested:?}");
            assert_eq!(
                reads.get(),
                holders_read + 3,
                "columns {requested:?}: on entry, before each holder read, after the blob, and once \
                 serialized"
            );
        }
    }

    /// No pool lock is held between the holders of a blob, so the pool can change while a request
    /// is answered: a transaction removed before its turn comes is skipped, and none of its cells
    /// is served.
    #[tokio::test]
    async fn blobs_v4_skips_a_holder_removed_from_the_pool_during_the_lookup() {
        let context = context_with_chain_config(true).await;
        let mempool = &context.blockchain.mempool;
        let (first, second) = (H256::from_low_u64_be(1), H256::from_low_u64_be(2));
        let hashes = add_elided_bundle(&context, first, 1);
        seed_cells(&context, first, 1, &[5]);
        add_elided_bundle(&context, second, 1);
        seed_cells(&context, second, 1, &[6]);
        let request = BlobsV4Request {
            versioned_blob_hashes: hashes,
            indices_bitarray: mask_of(&[5, 6]),
        };
        let start = Instant::now();
        let distant = start + Duration::from_secs(3600);

        let result = respond_by(&request, mempool, distant, ticking_clock(start));
        assert_eq!(
            v4_entry(&result, 0).expect("blob is available").0,
            [
                Some(tagged_cell(0, 5).to_vec()),
                Some(tagged_cell(0, 6).to_vec())
            ]
        );

        // The second read of the clock comes once the holders are listed, before the first of
        // them is read.
        let reads = Cell::new(0);
        let clock = counting_clock(start, &reads, |read| {
            if read == 1 {
                mempool
                    .remove_blobs_bundle(&second)
                    .expect("the pool takes a write during the lookup");
            }
        });
        let result = respond_by(&request, mempool, distant, clock);
        assert_eq!(
            v4_entry(&result, 0).expect("blob is available").0,
            [Some(tagged_cell(0, 5).to_vec()), None]
        );
    }

    /// A blob held by an Amsterdam node.
    fn hold_a_blob(context: &TestContext) -> Vec<H256> {
        let tx_hash = H256::from_low_u64_be(1);
        let hashes = add_elided_bundle(context, tx_hash, 1);
        seed_cells(context, tx_hash, 1, &[5]);
        hashes
    }

    /// A syncing node answers `null`, even for a blob it holds, until it is synced.
    #[tokio::test]
    async fn blobs_v4_returns_null_while_syncing() {
        let context = context_at_genesis(true).await;
        let hashes = hold_a_blob(&context);
        assert_eq!(
            blobs_v4(&context, &hashes, mask_of(&[5])).await,
            Value::Null
        );

        context.blockchain.set_synced();
        let result = blobs_v4(&context, &hashes, mask_of(&[5])).await;
        assert!(v4_entry(&result, 0).is_some());
    }

    /// The size of the request is checked before whether the node can serve it, syncing or not.
    #[tokio::test]
    async fn blobs_v4_size_limit_applies_while_syncing() {
        let context = context_at_genesis(true).await;
        hold_a_blob(&context);
        let error = BlobsV4Request {
            versioned_blob_hashes: vec![H256::zero(); GET_BLOBS_V1_REQUEST_MAX_SIZE + 1],
            indices_bitarray: 1,
        }
        .handle(context.clone())
        .await
        .unwrap_err();
        assert_eq!(crate::utils::RpcErrorMetadata::from(error).code, -38004);
    }

    /// Without a canonical head there is no time to tell whether Amsterdam is active, even on a
    /// chain where it is from genesis. The node has no syncer, so syncing plays no part.
    #[tokio::test]
    async fn blobs_v4_returns_null_without_a_canonical_head() {
        let mut storage =
            Store::new("test-blobs", EngineType::InMemory).expect("Failed to create test store");
        storage
            .set_chain_config(&chain_config(true))
            .await
            .expect("Failed to set chain config");
        let context = context_without_p2p(storage);
        context.blockchain.set_synced();
        let hashes = hold_a_blob(&context);

        assert_eq!(
            blobs_v4(&context, &hashes, mask_of(&[5])).await,
            Value::Null
        );
    }

    fn hash_texts(count: usize) -> Vec<String> {
        (0..count)
            .map(|index| format!("{:#x}", H256::from_low_u64_be(index as u64)))
            .collect()
    }

    /// An array longer than the limit is too large, an array within it is decoded hash by hash,
    /// and a malformed hash within the limit is an invalid param even in an array that is also
    /// too long. What follows the limit is not read.
    #[test]
    fn blobs_v4_parse_bounds_the_versioned_hashes() {
        let code = |hashes: Vec<String>| {
            parse_versioned_blob_hashes(&serde_json::json!(hashes).to_string())
                .map_err(|error| crate::utils::RpcErrorMetadata::from(error).code)
        };
        for count in [0, 1, GET_BLOBS_V1_REQUEST_MAX_SIZE] {
            let parsed = code(hash_texts(count)).expect("within the limit");
            let expected: Vec<_> = (0..count as u64).map(H256::from_low_u64_be).collect();
            assert_eq!(parsed, expected);
        }
        for count in [GET_BLOBS_V1_REQUEST_MAX_SIZE + 1, 10_000] {
            assert_eq!(code(hash_texts(count)), Err(-38004), "{count} hashes");
        }

        let malformed = |index: usize, count: usize| {
            let mut hashes = hash_texts(count);
            hashes[index] = "0x01".to_string();
            hashes
        };
        assert_eq!(code(malformed(5, 10)), Err(-32602));
        assert_eq!(
            code(malformed(5, GET_BLOBS_V1_REQUEST_MAX_SIZE + 1)),
            Err(-32602)
        );
        let past_the_limit = malformed(
            GET_BLOBS_V1_REQUEST_MAX_SIZE,
            GET_BLOBS_V1_REQUEST_MAX_SIZE + 1,
        );
        assert_eq!(code(past_the_limit), Err(-38004));
        let mut not_a_hash = serde_json::json!(hash_texts(GET_BLOBS_V1_REQUEST_MAX_SIZE + 1));
        not_a_hash[GET_BLOBS_V1_REQUEST_MAX_SIZE] = serde_json::json!({"a": [1, null]});
        assert_eq!(
            parse_versioned_blob_hashes(&not_a_hash.to_string())
                .map_err(|error| crate::utils::RpcErrorMetadata::from(error).code),
            Err(-38004)
        );
    }

    /// An array is refused as too large where its first element past the limit starts, however
    /// many follow: that element and the rest of the text are never read, which text that is not
    /// JSON from there on tells apart from reading them.
    #[test]
    fn blobs_v4_parse_stops_at_the_first_hash_past_the_limit() {
        let code = |json: &str| {
            parse_versioned_blob_hashes(json)
                .map_err(|error| crate::utils::RpcErrorMetadata::from(error).code)
        };
        let within = format!(
            "[\"{}\"",
            hash_texts(GET_BLOBS_V1_REQUEST_MAX_SIZE).join("\",\"")
        );
        let hash = &hash_texts(1)[0];
        let many_more = format!(",\"{hash}\"").repeat(100_000);
        for past_the_limit in [
            format!("{many_more}]"),
            format!("{many_more} not JSON"),
            format!(",\"{hash}\" not JSON"),
            ", not JSON".to_string(),
        ] {
            assert_eq!(
                code(&format!("{within}{past_the_limit}")),
                Err(-38004),
                "{:.80}",
                past_the_limit
            );
        }

        // An array of as many hashes as the limit ends there, and is read to its end.
        assert_eq!(
            code(&format!("{within}]")).map(|hashes| hashes.len()),
            Ok(GET_BLOBS_V1_REQUEST_MAX_SIZE)
        );
        assert_eq!(code(&format!("{within} not JSON]")), Err(-32602));
        assert_eq!(code(&format!("{within},]")), Err(-32602));
    }

    /// Hashes written with escapes in their JSON text are read like any other.
    #[test]
    fn blobs_v4_parse_reads_escaped_hash_text() {
        let hash = H256::from_low_u64_be(0xab);
        let text = format!("{hash:#x}").replace('a', "\\u0061");
        let json = format!("[\"{text}\"]");
        assert_eq!(parse_versioned_blob_hashes(&json).unwrap(), [hash]);
    }

    #[tokio::test]
    async fn get_blobs_raw_json_matches_value_handlers() {
        let context = context_with_chain_config(true).await;
        let (bundle, hashes) = sample_bundle_tagged(2);
        context
            .blockchain
            .mempool
            .add_blobs_bundle(H256::from_low_u64_be(99), bundle)
            .unwrap();
        let missing = H256::from_low_u64_be(0xdead);

        let cases = [
            ("engine_getBlobsV2", vec![hashes[0], hashes[1]]),
            ("engine_getBlobsV2", vec![hashes[0], missing]),
            ("engine_getBlobsV2", vec![]),
            ("engine_getBlobsV3", vec![hashes[0], missing, hashes[1]]),
            ("engine_getBlobsV3", vec![]),
        ];

        for (method, req_hashes) in cases {
            let raw_param = RawValue::from_string(serde_json::to_string(&req_hashes).unwrap())
                .expect("raw param");
            let req = RpcRequest {
                id: crate::utils::RpcRequestId::Number(7),
                jsonrpc: "2.0".to_string(),
                method: method.to_string(),
                params: Some(vec![raw_param]),
            };

            let raw_bytes = try_handle_get_blobs_raw_json(&req, &context)
                .expect("handled by fast path")
                .expect("raw json ok");
            let parsed_raw: Value = serde_json::from_slice(&raw_bytes).expect("valid json");

            let expected_result = match method {
                "engine_getBlobsV2" => BlobsV2Request {
                    blob_versioned_hashes: req_hashes.clone(),
                }
                .handle(context.clone())
                .await
                .unwrap(),
                "engine_getBlobsV3" => BlobsV3Request {
                    blob_versioned_hashes: req_hashes.clone(),
                }
                .handle(context.clone())
                .await
                .unwrap(),
                _ => unreachable!(),
            };
            let expected_envelope = serde_json::json!({
                "id": 7,
                "jsonrpc": "2.0",
                "result": expected_result,
            });
            assert_eq!(parsed_raw, expected_envelope, "mismatch for {method}");
        }
    }
}
