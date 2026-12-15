use std::time::{Duration, Instant};

use bytes::Bytes;
use ethrex_blockchain::mempool::{BlobProofKind, Mempool};
use ethrex_common::{
    H256,
    serde_utils::{self},
    types::{BYTES_PER_BLOB, BYTES_PER_CELL, Blob, BlobsBundle, CELLS_PER_EXT_BLOB, Proof},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use tracing::debug;

use crate::{
    rpc::{RpcApiContext, RpcHandler},
    utils::{RpcErr, RpcRequest},
};

// -> https://github.com/ethereum/execution-apis/blob/d41fdf10fabbb73c4d126fb41809785d830acace/src/engine/cancun.md?plain=1#L186
pub(crate) const GET_BLOBS_V1_REQUEST_MAX_SIZE: usize = 128;

/// Time `engine_getBlobsV4` may spend resolving blobs, out of the 1 s after which the caller
/// gives up.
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

/// Derive all `CELLS_PER_EXT_BLOB` cells of `bundle.blobs[blob_idx]` from the full
/// blob. Returns `None` when the blob is elided from the bundle, or when KZG cell
/// support is not compiled in.
///
/// One call extends the entire blob (~3.7 ms in release) however few columns the
/// request selects, so callers derive at most once per blob and only when a
/// requested cell is not already held.
#[cfg(feature = "c-kzg")]
fn derive_blob_cells(bundle: &BlobsBundle, blob_idx: usize) -> Option<Vec<[u8; BYTES_PER_CELL]>> {
    ethrex_crypto::kzg::compute_cells(bundle.blobs.get(blob_idx)?).ok()
}

#[cfg(not(feature = "c-kzg"))]
fn derive_blob_cells(_bundle: &BlobsBundle, _blob_idx: usize) -> Option<Vec<[u8; BYTES_PER_CELL]>> {
    None
}

/// The cells and proofs of one blob at the columns `mask` selects, or `None` when the blob is
/// unavailable.
///
/// A column can be served when both its cell and its proof are at hand, and a blob is available
/// when at least one of its columns can be served. That holds for the blob as a whole, whatever
/// `mask` selects: an available blob none of whose requested columns can be served is an entry
/// with `null` cells, and an empty mask still tells an available blob from a missing one.
fn blob_cells_and_proofs(
    mempool: &Mempool,
    tx_hash: H256,
    blob_idx: usize,
    bundle: &BlobsBundle,
    mask: u128,
) -> Option<BlobCellsAndProofsV1> {
    // Cell proofs only exist in the cell-proof wrapper (version != 0, Osaka). A version-0
    // bundle cannot supply per-cell proofs.
    if bundle.version == 0 {
        return None;
    }
    let proof_of = |col: usize| bundle.proofs.get(blob_idx * CELLS_PER_EXT_BLOB + col);

    // Cells sampled from peers are served as-is. Whatever is missing is derived from the full
    // blob; that extends all 128 columns at once, so it runs at most once per blob and only on
    // the first miss.
    let mut derived_cells: Option<Option<Vec<[u8; BYTES_PER_CELL]>>> = None;
    let requested_columns = (0..CELLS_PER_EXT_BLOB).filter(|col| (mask >> col) & 1 == 1);
    let (blob_cells, proofs): (Vec<_>, Vec<_>) = requested_columns
        .map(|col| {
            // A cell without a verifiable proof is useless to the caller, so both are `null`
            // unless both are there.
            let proof = *proof_of(col)?;
            let cell = match mempool.get_cell(tx_hash, blob_idx, col) {
                Some(cell) => Bytes::copy_from_slice(cell.as_ref()),
                None => derived_cells
                    .get_or_insert_with(|| derive_blob_cells(bundle, blob_idx))
                    .as_ref()?
                    .get(col)
                    .map(|cell| Bytes::copy_from_slice(cell))?,
            };
            Some((cell, proof))
        })
        .map(Option::unzip)
        .unzip();

    // Cells derive from any full blob, since the pool validates blobs before it holds them, so
    // an answer that needed no derivation does not run one only to learn whether it works.
    let derivable = match &derived_cells {
        Some(cells) => cells.is_some(),
        None => cfg!(feature = "c-kzg") && bundle.blobs.get(blob_idx).is_some(),
    };
    let available = blob_cells.iter().any(Option::is_some)
        || (0..CELLS_PER_EXT_BLOB).any(|col| {
            proof_of(col).is_some()
                && (derivable || mempool.get_cell(tx_hash, blob_idx, col).is_some())
        });
    available.then_some(BlobCellsAndProofsV1 { blob_cells, proofs })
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
    /// The response for the blobs in `mempool`: one entry per requested hash, or `null` when
    /// `deadline` passes before every hash is resolved.
    ///
    /// Resolving a blob never yields to the runtime, so a timer could not interrupt the loop:
    /// it checks the clock itself before each blob.
    fn respond_by(&self, mempool: &Mempool, deadline: Instant) -> Result<Value, RpcErr> {
        let mut responses: Vec<Option<BlobCellsAndProofsV1>> =
            Vec::with_capacity(self.versioned_blob_hashes.len());

        for versioned_hash in &self.versioned_blob_hashes {
            if Instant::now() >= deadline {
                debug!("getBlobsV4 ran out of time, returning null");
                return Ok(Value::Null);
            }

            let response = match mempool.get_tx_and_blob_idx_by_versioned_hash(*versioned_hash)? {
                Some((tx_hash, blob_idx)) => {
                    mempool.get_blobs_bundle(tx_hash)?.and_then(|bundle| {
                        blob_cells_and_proofs(
                            mempool,
                            tx_hash,
                            blob_idx,
                            &bundle,
                            self.indices_bitarray,
                        )
                    })
                }
                None => None,
            };
            responses.push(response);
        }

        serde_json::to_value(responses).map_err(|e| RpcErr::Internal(e.to_string()))
    }
}

impl RpcHandler for BlobsV4Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 2 {
            return Err(RpcErr::BadParams("Expected 2 params".to_owned()));
        }
        let versioned_blob_hashes = serde_json::from_str::<Vec<String>>(params[0].get())?
            .iter()
            .map(|hash| parse_fixed_data("versioned_blob_hashes item", hash).map(H256))
            .collect::<Result<_, _>>()?;
        let indices_bitarray = parse_indices_bitarray(&params[1])?;
        Ok(BlobsV4Request {
            versioned_blob_hashes,
            indices_bitarray,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        debug!("Received new engine request: getBlobsV4");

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
        // missing (§3). Before our canonical tip is at Amsterdam, including while the local
        // head is still pre-fork during sync, the node does not serve the method.
        let head_ts = context
            .storage
            .get_block_header(context.storage.get_latest_block_number()?)?
            .map(|h| h.timestamp)
            .unwrap_or(0);
        if !context
            .storage
            .get_chain_config()
            .is_amsterdam_activated(head_ts)
        {
            return Ok(Value::Null);
        }

        self.respond_by(
            &context.blockchain.mempool,
            Instant::now() + GET_BLOBS_V4_BUDGET,
        )
    }
}

/// Parses `value` as an Engine API `DATA` of `N` bytes: a lowercase `0x`, then two hex digits
/// per byte, in either case.
fn parse_fixed_data<const N: usize>(name: &str, value: &str) -> Result<[u8; N], RpcErr> {
    let digits = value
        .strip_prefix("0x")
        .ok_or_else(|| RpcErr::BadParams(format!("{name} must start with 0x")))?;
    let mut bytes = [0u8; N];
    hex::decode_to_slice(digits, &mut bytes)
        .map_err(|error| RpcErr::BadParams(format!("{name} must be {N} bytes of hex: {error}")))?;
    Ok(bytes)
}

/// Parse the 16-byte little-endian hex `indices_bitarray` param (column `i` →
/// byte `i/8`, bit `i%8`; same CustodyBitmap layout as `custodyColumns`).
pub(crate) fn parse_indices_bitarray(value: &RawValue) -> Result<u128, RpcErr> {
    let hex_str = serde_json::from_str::<String>(value.get())
        .map_err(|_| RpcErr::BadParams("indices_bitarray must be a hex string".into()))?;
    parse_fixed_data("indices_bitarray", &hex_str).map(u128::from_le_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{TestContext, default_context_with_storage};
    use ethrex_common::{
        Address, H256,
        types::{
            BYTES_PER_BLOB, BlobsBundle, CELLS_PER_EXT_BLOB, ChainConfig, Commitment, Proof,
            kzg_commitment_to_versioned_hash,
        },
    };
    use ethrex_storage::{EngineType, Store};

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

    async fn context_with_chain_config(osaka_active: bool) -> TestContext {
        let mut storage =
            Store::new("test-blobs", EngineType::InMemory).expect("Failed to create test store");
        storage
            .set_chain_config(&chain_config(osaka_active))
            .await
            .expect("Failed to set chain config");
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

    /// A blob whose cells cannot be derived is worth what its stored cells are.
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
        assert_eq!(
            blobs_v4(&context, &hashes, mask).await,
            serde_json::json!([null])
        );

        seed_cells(&context, tx_hash, 1, &[3]);
        let result = blobs_v4(&context, &hashes, mask).await;
        let (cells, _) = v4_entry(&result, 0).expect("column 3 is held");
        assert_eq!(cells, [Some(tagged_cell(0, 3).to_vec()), None]);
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
        assert_eq!(request.respond_by(mempool, expired).unwrap(), Value::Null);

        let distant = Instant::now() + Duration::from_secs(3600);
        let result = request.respond_by(mempool, distant).unwrap();
        assert!(v4_entry(&result, 0).is_some());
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
