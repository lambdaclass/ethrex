#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! Pure-Rust Ethereum cryptographic verification primitives:
//! - Direct iterative Merkle-Patricia Trie (MPT) inclusion & non-inclusion proof verification
//!   (Yellow Paper Appendix D / EIP-1186) with strict node-count, node-size, canonical RLP,
//!   inline-vs-hashed `<32B` discipline, and zero-recursion depth bounds.
//! - Account state proof verification (`state_root` -> `Option<AccountState>`).
//! - Storage slot proof verification (`storage_root` -> `U256`, rejecting explicit zero leaves).
//! - Contract bytecode verification (`keccak256(code) == code_hash`).
//! - Strict JSON-RPC `BlockHeader` parsing & RLP block-hash verification
//!   (`keccak256(rlp(header)) == trusted_block_hash`).

use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use ethrex_common::{
    Address, Bloom, H256, U256,
    constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH},
    types::{AccountState, BlockHeader},
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_trie::{Nibbles, Node, NodeHash, NodeRef};
use serde_json::Value;

use crate::error::VerifiedRpcError;

/// Maximum MPT proof nodes accepted from an untrusted upstream RPC (64-nibble key => <= 65 nodes).
pub const MAX_MPT_PROOF_NODES: usize = 128;
/// Maximum byte length of a single RLP-encoded MPT node (branch with 16x32B hashes + overhead < 1 KiB).
pub const MAX_MPT_NODE_BYTES: usize = 4096;
/// Expected nibble length of Keccak256-hashed state and storage trie keys.
const SECURED_KEY_NIBBLES: usize = 64;

/// Cryptographically verify an EIP-1186 `eth_getProof` account proof against `state_root`.
///
/// Returns `Ok(Some(AccountState))` if proven present, `Ok(None)` if proven absent, or
/// `Err(VerifiedRpcError::ProofIntegrity(_))` on ANY tampering, missing proof node, malformed or
/// non-canonical RLP, or root mismatch.
pub fn verify_account_proof(
    state_root: H256,
    address: Address,
    account_proof_nodes: &[Bytes],
) -> Result<Option<AccountState>, VerifiedRpcError> {
    let key = H256(keccak_hash(address.as_bytes()));
    let value_rlp = verify_mpt_proof(state_root, key, account_proof_nodes, "account")?;
    match value_rlp {
        None => Ok(None),
        Some(rlp) => {
            let state = AccountState::decode(&rlp).map_err(|e| {
                VerifiedRpcError::ProofIntegrity(format!(
                    "proven account RLP for {address:#x} failed decode: {e}"
                ))
            })?;
            // Reject non-canonical account RLP encodings (e.g., leading zero bytes on nonce/balance).
            if state.encode_to_vec() != rlp {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "non-canonical account RLP encoding for {address:#x}"
                )));
            }
            Ok(Some(state))
        }
    }
}

/// Cryptographically verify an EIP-1186 `eth_getProof` storage proof against `storage_root`.
///
/// Returns the proven `U256` value (`U256::zero()` when proven absent) or fails closed with
/// [`VerifiedRpcError::ProofIntegrity`]. Rejects explicitly encoded zero leaves (Ethereum never
/// stores `0` as a leaf in a storage trie).
pub fn verify_storage_proof(
    storage_root: H256,
    slot: H256,
    storage_proof_nodes: &[Bytes],
) -> Result<U256, VerifiedRpcError> {
    if storage_root == *EMPTY_TRIE_HASH {
        if !storage_proof_nodes.is_empty() {
            return Err(VerifiedRpcError::ProofIntegrity(format!(
                "non-empty storage proof ({} nodes) provided for EMPTY_TRIE_HASH on slot {slot:#x}",
                storage_proof_nodes.len()
            )));
        }
        return Ok(U256::zero());
    }
    let key = H256(keccak_hash(slot.as_bytes()));
    let value_rlp = verify_mpt_proof(storage_root, key, storage_proof_nodes, "storage")?;
    match value_rlp {
        None => Ok(U256::zero()),
        Some(rlp) => {
            let val = U256::decode(&rlp).map_err(|e| {
                VerifiedRpcError::ProofIntegrity(format!(
                    "proven storage RLP for slot {slot:#x} failed decode: {e}"
                ))
            })?;
            if val.encode_to_vec() != rlp {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "non-canonical storage RLP encoding for slot {slot:#x}"
                )));
            }
            if val.is_zero() {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "illegal zero value stored explicitly as storage trie leaf for slot {slot:#x}"
                )));
            }
            Ok(val)
        }
    }
}

/// Cryptographically verify that fetched contract bytecode hashes to `expected_code_hash`.
pub fn verify_bytecode(expected_code_hash: H256, bytecode: &[u8]) -> Result<(), VerifiedRpcError> {
    if expected_code_hash == *EMPTY_KECCAK_HASH {
        if bytecode.is_empty() {
            return Ok(());
        }
        return Err(VerifiedRpcError::BytecodeMismatch(format!(
            "expected empty bytecode for EMPTY_KECCAK_HASH, got {} bytes",
            bytecode.len()
        )));
    }
    let actual = H256(keccak_hash(bytecode));
    if actual != expected_code_hash {
        return Err(VerifiedRpcError::BytecodeMismatch(format!(
            "bytecode keccak256 mismatch: expected {expected_code_hash:#x}, got {actual:#x}"
        )));
    }
    Ok(())
}

/// Verify that `header` obeys strict Ethereum optional-field progression and that
/// `keccak256(rlp(header)) == trusted_block_hash`.
pub fn verify_block_header_hash(
    header: &BlockHeader,
    trusted_block_hash: H256,
) -> Result<(), VerifiedRpcError> {
    validate_header_optional_field_progression(
        header.base_fee_per_gas,
        header.withdrawals_root,
        header.blob_gas_used,
        header.excess_blob_gas,
        header.parent_beacon_block_root,
        header.requests_hash,
        header.block_access_list_hash,
        header.slot_number,
        header.burned_fees,
    )?;
    let computed = header.compute_block_hash(&NativeCrypto);
    if computed != trusted_block_hash {
        return Err(VerifiedRpcError::HeaderMismatch(format!(
            "block #{} header hash mismatch: expected {trusted_block_hash:#x}, computed {computed:#x}",
            header.number
        )));
    }
    Ok(())
}

/// Direct, iterative, stack-safe Yellow-Paper Appendix D MPT inclusion/non-inclusion verifier.
///
/// Enforces:
/// - Hard caps on proof node count (`<= 128`) and single node size (`<= 4096` B).
/// - Root node hash binding (`keccak256(root_rlp) == root`, even when `< 32` B).
/// - Non-root hash-referenced nodes MUST have `encoded.len() >= 32` (shorter nodes must be inline).
/// - Inline embedded nodes MUST have `encoded.len() < 32`.
/// - Missing child hash along the lookup path fails closed (`Err`), never silently returning `None`.
/// - Structural invariants for 64-nibble secured tries: Branch has empty value & `>= 2` children,
///   Extension has non-empty prefix `< remaining` and its child resolves to a Branch, Leaf has
///   `partial.is_leaf()` and exact remaining nibble length.
fn verify_mpt_proof(
    root: H256,
    hashed_key: H256,
    encoded_nodes: &[Bytes],
    kind: &str,
) -> Result<Option<Vec<u8>>, VerifiedRpcError> {
    if encoded_nodes.len() > MAX_MPT_PROOF_NODES {
        return Err(VerifiedRpcError::ProofIntegrity(format!(
            "{kind} MPT proof has {} nodes (exceeds hard limit {MAX_MPT_PROOF_NODES})",
            encoded_nodes.len()
        )));
    }
    if root == *EMPTY_TRIE_HASH {
        if !encoded_nodes.is_empty() {
            return Err(VerifiedRpcError::ProofIntegrity(format!(
                "non-empty {kind} proof ({} nodes) for EMPTY_TRIE_HASH",
                encoded_nodes.len()
            )));
        }
        return Ok(None);
    }
    if encoded_nodes.is_empty() {
        return Err(VerifiedRpcError::ProofIntegrity(format!(
            "empty {kind} proof for non-empty root {root:#x}"
        )));
    }

    // Index raw proof nodes by exact keccak256 digest while enforcing size limits and rejecting duplicates.
    let mut nodes_by_hash: BTreeMap<H256, &[u8]> = BTreeMap::new();
    for raw in encoded_nodes {
        if raw.is_empty() || raw.len() > MAX_MPT_NODE_BYTES {
            return Err(VerifiedRpcError::ProofIntegrity(format!(
                "{kind} MPT node size {} out of valid range 1..={MAX_MPT_NODE_BYTES}",
                raw.len()
            )));
        }
        let digest = H256(keccak_hash(raw));
        if nodes_by_hash.insert(digest, raw.as_ref()).is_some() {
            return Err(VerifiedRpcError::ProofIntegrity(format!(
                "{kind} MPT proof contains duplicate node {digest:#x}"
            )));
        }
    }

    let root_raw = nodes_by_hash.get(&root).copied().ok_or_else(|| {
        VerifiedRpcError::ProofIntegrity(format!(
            "{kind} MPT proof does not contain root node {root:#x}"
        ))
    })?;
    let mut visited_hashes: BTreeSet<H256> = BTreeSet::new();
    visited_hashes.insert(root);
    let mut current_node = decode_canonical_mpt_node(root_raw, kind)?;

    let key_nibbles = Nibbles::from_bytes(hashed_key.as_bytes());
    let mut cursor = 0usize;
    let mut must_be_branch = false;

    for _step in 0..=SECURED_KEY_NIBBLES {
        let remaining = SECURED_KEY_NIBBLES.checked_sub(cursor).ok_or_else(|| {
            VerifiedRpcError::ProofIntegrity(format!("{kind} MPT cursor overflow"))
        })?;

        if must_be_branch && !matches!(current_node, Node::Branch(_)) {
            return Err(VerifiedRpcError::ProofIntegrity(format!(
                "{kind} MPT extension child must be a branch node"
            )));
        }
        must_be_branch = false;

        match current_node {
            Node::Branch(branch) => {
                if remaining == 0 {
                    return Err(VerifiedRpcError::ProofIntegrity(format!(
                        "{kind} MPT branch reached at full 64-nibble key depth"
                    )));
                }
                if !branch.value.is_empty() {
                    return Err(VerifiedRpcError::ProofIntegrity(format!(
                        "{kind} MPT branch node unexpectedly carries a value in 64-nibble trie"
                    )));
                }
                let valid_children = branch.choices.iter().filter(|c| c.is_valid()).count();
                if valid_children < 2 {
                    return Err(VerifiedRpcError::ProofIntegrity(format!(
                        "{kind} MPT branch node has fewer than 2 children ({valid_children})"
                    )));
                }
                let nibble = key_nibbles.at(cursor);
                let Some(child_ref) = branch.choices.get(nibble) else {
                    return Err(VerifiedRpcError::ProofIntegrity(format!(
                        "{kind} MPT nibble {nibble} out of range"
                    )));
                };
                if !child_ref.is_valid() {
                    // Empty branch slot cryptographically proves non-inclusion!
                    ensure_all_nodes_visited(&nodes_by_hash, &visited_hashes, kind)?;
                    return Ok(None);
                }
                cursor += 1;
                current_node =
                    resolve_child_node(child_ref, &nodes_by_hash, &mut visited_hashes, kind)?;
            }
            Node::Extension(ext) => {
                if ext.prefix.is_leaf() {
                    return Err(VerifiedRpcError::ProofIntegrity(format!(
                        "{kind} MPT extension carries leaf flag"
                    )));
                }
                let prefix_len = ext.prefix.len();
                if prefix_len == 0 || prefix_len >= remaining {
                    return Err(VerifiedRpcError::ProofIntegrity(format!(
                        "{kind} MPT extension prefix length {prefix_len} invalid for remaining {remaining} nibbles"
                    )));
                }
                if !ext.child.is_valid() {
                    return Err(VerifiedRpcError::ProofIntegrity(format!(
                        "{kind} MPT extension has empty child"
                    )));
                }
                for i in 0..prefix_len {
                    if key_nibbles.at(cursor + i) != ext.prefix.at(i) {
                        // Diverging extension prefix cryptographically proves non-inclusion!
                        ensure_all_nodes_visited(&nodes_by_hash, &visited_hashes, kind)?;
                        return Ok(None);
                    }
                }
                cursor += prefix_len;
                must_be_branch = true;
                current_node =
                    resolve_child_node(&ext.child, &nodes_by_hash, &mut visited_hashes, kind)?;
            }
            Node::Leaf(leaf) => {
                if !leaf.partial.is_leaf() {
                    return Err(VerifiedRpcError::ProofIntegrity(format!(
                        "{kind} MPT leaf missing terminator flag"
                    )));
                }
                let leaf_len = leaf.partial.len().saturating_sub(1);
                if leaf_len != remaining {
                    return Err(VerifiedRpcError::ProofIntegrity(format!(
                        "{kind} MPT leaf nibble length {leaf_len} != remaining {remaining}"
                    )));
                }
                for i in 0..leaf_len {
                    if key_nibbles.at(cursor + i) != leaf.partial.at(i) {
                        // Diverging leaf path cryptographically proves non-inclusion!
                        ensure_all_nodes_visited(&nodes_by_hash, &visited_hashes, kind)?;
                        return Ok(None);
                    }
                }
                ensure_all_nodes_visited(&nodes_by_hash, &visited_hashes, kind)?;
                return Ok(Some(leaf.value));
            }
        }
    }

    Err(VerifiedRpcError::ProofIntegrity(format!(
        "{kind} MPT proof exceeded maximum depth {SECURED_KEY_NIBBLES}"
    )))
}

fn ensure_all_nodes_visited(
    nodes_by_hash: &BTreeMap<H256, &[u8]>,
    visited_hashes: &BTreeSet<H256>,
    kind: &str,
) -> Result<(), VerifiedRpcError> {
    if visited_hashes.len() != nodes_by_hash.len() {
        return Err(VerifiedRpcError::ProofIntegrity(format!(
            "{kind} MPT proof contains {} unused node(s)",
            nodes_by_hash.len().saturating_sub(visited_hashes.len())
        )));
    }
    Ok(())
}

fn decode_canonical_mpt_node(raw: &[u8], kind: &str) -> Result<Node, VerifiedRpcError> {
    let node = Node::decode(raw).map_err(|e| {
        VerifiedRpcError::ProofIntegrity(format!("malformed {kind} MPT node RLP: {e}"))
    })?;
    if node.encode_to_vec() != raw {
        return Err(VerifiedRpcError::ProofIntegrity(format!(
            "non-canonical {kind} MPT node RLP or compact path encoding"
        )));
    }
    Ok(node)
}

fn resolve_child_node(
    child_ref: &NodeRef,
    nodes_by_hash: &BTreeMap<H256, &[u8]>,
    visited_hashes: &mut BTreeSet<H256>,
    kind: &str,
) -> Result<Node, VerifiedRpcError> {
    match child_ref {
        NodeRef::Node(node, _) => Ok((**node).clone()),
        NodeRef::Hash(NodeHash::Hashed(h)) => {
            let raw = nodes_by_hash.get(h).copied().ok_or_else(|| {
                VerifiedRpcError::ProofIntegrity(format!(
                    "{kind} MPT proof missing child node {h:#x}"
                ))
            })?;
            if raw.len() < 32 {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "{kind} MPT non-root node {h:#x} is {} bytes (< 32 B must be embedded inline)",
                    raw.len()
                )));
            }
            if !visited_hashes.insert(*h) {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "{kind} MPT proof contains cycle referencing node {h:#x}"
                )));
            }
            decode_canonical_mpt_node(raw, kind)
        }
        NodeRef::Hash(NodeHash::Inline((buf, len))) => {
            let len_usize = usize::from(*len);
            if len_usize == 0 || len_usize >= 32 {
                return Err(VerifiedRpcError::ProofIntegrity(format!(
                    "{kind} MPT inline node has invalid length {len_usize}"
                )));
            }
            let slice = buf.get(..len_usize).ok_or_else(|| {
                VerifiedRpcError::ProofIntegrity(format!(
                    "{kind} MPT inline node length {len_usize} out of bounds"
                ))
            })?;
            decode_canonical_mpt_node(slice, kind)
        }
    }
}

/// Parse a strict Ethereum JSON-RPC block object (`eth_getBlockByHash` / `eth_getBlockByNumber`)
/// into a [`BlockHeader`]. Every mandatory Ethereum header field MUST be present and valid hex.
pub fn parse_rpc_block_header(v: &Value) -> Result<BlockHeader, VerifiedRpcError> {
    let req_str = |name: &str| -> Result<&str, VerifiedRpcError> {
        v.get(name)
            .and_then(|x| x.as_str())
            .ok_or_else(|| VerifiedRpcError::RpcResponse(format!("block header missing '{name}'")))
    };
    let opt_str = |name: &str| -> Result<Option<&str>, VerifiedRpcError> {
        match v.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.as_str())),
            Some(other) => Err(VerifiedRpcError::RpcResponse(format!(
                "block header field '{name}' expected hex string or null, got {other}"
            ))),
        }
    };

    let parent_hash = parse_hex_h256(req_str("parentHash")?)?;
    let ommers_hash = parse_hex_h256(req_str("sha3Uncles")?)?;
    let coinbase = parse_hex_address(req_str("miner")?)?;
    let state_root = parse_hex_h256(req_str("stateRoot")?)?;
    let transactions_root = parse_hex_h256(req_str("transactionsRoot")?)?;
    let receipts_root = parse_hex_h256(req_str("receiptsRoot")?)?;

    let bloom_bytes = parse_hex_bytes(req_str("logsBloom")?)?;
    if bloom_bytes.len() != 256 {
        return Err(VerifiedRpcError::RpcResponse(format!(
            "block header logsBloom expected 256 bytes, got {}",
            bloom_bytes.len()
        )));
    }
    let logs_bloom = Bloom::from_slice(&bloom_bytes);

    let difficulty = parse_hex_u256(req_str("difficulty")?)?;
    let number = parse_hex_u64(req_str("number")?)?;
    let gas_limit = parse_hex_u64(req_str("gasLimit")?)?;
    let gas_used = parse_hex_u64(req_str("gasUsed")?)?;
    let timestamp = parse_hex_u64(req_str("timestamp")?)?;
    let extra_data = parse_hex_bytes(req_str("extraData")?)?;
    let prev_randao = parse_hex_h256(req_str("mixHash")?)?;
    let nonce = parse_hex_u64(req_str("nonce")?)?;

    let base_fee_per_gas = opt_str("baseFeePerGas")?.map(parse_hex_u64).transpose()?;
    let withdrawals_root = opt_str("withdrawalsRoot")?
        .map(parse_hex_h256)
        .transpose()?;
    let blob_gas_used = opt_str("blobGasUsed")?.map(parse_hex_u64).transpose()?;
    let excess_blob_gas = opt_str("excessBlobGas")?.map(parse_hex_u64).transpose()?;
    let parent_beacon_block_root = opt_str("parentBeaconBlockRoot")?
        .map(parse_hex_h256)
        .transpose()?;
    let requests_hash = opt_str("requestsHash")?.map(parse_hex_h256).transpose()?;
    let block_access_list_hash = opt_str("blockAccessListHash")?
        .map(parse_hex_h256)
        .transpose()?;
    let slot_number = opt_str("slotNumber")?.map(parse_hex_u64).transpose()?;
    let burned_fees = opt_str("burnedFees")?.map(parse_hex_u64).transpose()?;

    // Enforce strict cumulative Ethereum fork header progression BEFORE hashing so optional RLP
    // fields can never be positionally aliased (e.g., mapping Cancun parentBeaconBlockRoot into
    // Prague requestsHash by omitting earlier optional fields).
    validate_header_optional_field_progression(
        base_fee_per_gas,
        withdrawals_root,
        blob_gas_used,
        excess_blob_gas,
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash,
        slot_number,
        burned_fees,
    )?;

    Ok(BlockHeader {
        parent_hash,
        ommers_hash,
        coinbase,
        state_root,
        transactions_root,
        receipts_root,
        logs_bloom,
        difficulty,
        number,
        gas_limit,
        gas_used,
        timestamp,
        extra_data,
        prev_randao,
        nonce,
        base_fee_per_gas,
        withdrawals_root,
        blob_gas_used,
        excess_blob_gas,
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash,
        slot_number,
        burned_fees,
        ..Default::default()
    })
}

#[allow(clippy::too_many_arguments)]
fn validate_header_optional_field_progression(
    base_fee_per_gas: Option<u64>,
    withdrawals_root: Option<H256>,
    blob_gas_used: Option<u64>,
    excess_blob_gas: Option<u64>,
    parent_beacon_block_root: Option<H256>,
    requests_hash: Option<H256>,
    block_access_list_hash: Option<H256>,
    slot_number: Option<u64>,
    burned_fees: Option<u64>,
) -> Result<(), VerifiedRpcError> {
    if withdrawals_root.is_some() && base_fee_per_gas.is_none() {
        return Err(VerifiedRpcError::HeaderMismatch(
            "header specifies withdrawalsRoot without baseFeePerGas".into(),
        ));
    }
    let cancun_present = [
        blob_gas_used.is_some(),
        excess_blob_gas.is_some(),
        parent_beacon_block_root.is_some(),
    ];
    let any_cancun = cancun_present.iter().any(|&b| b);
    let all_cancun = cancun_present.iter().all(|&b| b);
    if any_cancun && !all_cancun {
        return Err(VerifiedRpcError::HeaderMismatch(
            "header must specify blobGasUsed, excessBlobGas, and parentBeaconBlockRoot together"
                .into(),
        ));
    }
    if all_cancun && withdrawals_root.is_none() {
        return Err(VerifiedRpcError::HeaderMismatch(
            "header specifies Cancun blob/beacon fields without withdrawalsRoot".into(),
        ));
    }
    if requests_hash.is_some() && !all_cancun {
        return Err(VerifiedRpcError::HeaderMismatch(
            "header specifies requestsHash without Cancun fields".into(),
        ));
    }
    if block_access_list_hash.is_some() && requests_hash.is_none() {
        return Err(VerifiedRpcError::HeaderMismatch(
            "header specifies blockAccessListHash without requestsHash".into(),
        ));
    }
    if slot_number.is_some() && block_access_list_hash.is_none() {
        return Err(VerifiedRpcError::HeaderMismatch(
            "header specifies slotNumber without blockAccessListHash".into(),
        ));
    }
    if burned_fees.is_some() && slot_number.is_none() {
        return Err(VerifiedRpcError::HeaderMismatch(
            "header specifies burnedFees without slotNumber".into(),
        ));
    }
    Ok(())
}

pub fn parse_hex_bytes(s: &str) -> Result<Bytes, VerifiedRpcError> {
    let stripped = s.strip_prefix("0x").ok_or_else(|| {
        VerifiedRpcError::RpcResponse(format!("hex string missing 0x prefix: {s:?}"))
    })?;
    if !stripped.len().is_multiple_of(2) {
        return Err(VerifiedRpcError::RpcResponse(format!(
            "odd-length hex byte string: {s:?}"
        )));
    }
    let decoded = hex::decode(stripped)
        .map_err(|e| VerifiedRpcError::RpcResponse(format!("invalid hex bytes {s:?}: {e}")))?;
    Ok(Bytes::from(decoded))
}

pub fn parse_hex_h256(s: &str) -> Result<H256, VerifiedRpcError> {
    let bytes = parse_hex_bytes(s)?;
    if bytes.len() != 32 {
        return Err(VerifiedRpcError::RpcResponse(format!(
            "expected 32-byte H256, got {} bytes ({s:?})",
            bytes.len()
        )));
    }
    Ok(H256::from_slice(&bytes))
}

/// Parse an EIP-1186 storage proof key (which may be a quantity `"0x0"`, `"0x1"` OR a 32-byte
/// padded hex string `"0x0000...0001"` depending on the upstream RPC client!).
pub fn parse_hex_slot_key(s: &str) -> Result<H256, VerifiedRpcError> {
    let stripped = s.strip_prefix("0x").ok_or_else(|| {
        VerifiedRpcError::RpcResponse(format!("slot key missing 0x prefix: {s:?}"))
    })?;
    if stripped.is_empty() || stripped.len() > 64 {
        return Err(VerifiedRpcError::RpcResponse(format!(
            "slot key hex length {} out of range 1..=64 ({s:?})",
            stripped.len()
        )));
    }
    let padded = format!("{stripped:0>64}");
    let decoded = hex::decode(&padded)
        .map_err(|e| VerifiedRpcError::RpcResponse(format!("invalid slot key hex {s:?}: {e}")))?;
    Ok(H256::from_slice(&decoded))
}

pub fn parse_hex_address(s: &str) -> Result<Address, VerifiedRpcError> {
    let bytes = parse_hex_bytes(s)?;
    if bytes.len() != 20 {
        return Err(VerifiedRpcError::RpcResponse(format!(
            "expected 20-byte Address, got {} bytes ({s:?})",
            bytes.len()
        )));
    }
    Ok(Address::from_slice(&bytes))
}

pub fn parse_hex_u64(s: &str) -> Result<u64, VerifiedRpcError> {
    let stripped = s.strip_prefix("0x").ok_or_else(|| {
        VerifiedRpcError::RpcResponse(format!("u64 quantity missing 0x prefix: {s:?}"))
    })?;
    if stripped.is_empty() || stripped.len() > 16 {
        return Err(VerifiedRpcError::RpcResponse(format!(
            "u64 quantity hex out of range: {s:?}"
        )));
    }
    u64::from_str_radix(stripped, 16)
        .map_err(|e| VerifiedRpcError::RpcResponse(format!("invalid u64 hex {s:?}: {e}")))
}

pub fn parse_hex_u256(s: &str) -> Result<U256, VerifiedRpcError> {
    let stripped = s.strip_prefix("0x").ok_or_else(|| {
        VerifiedRpcError::RpcResponse(format!("u256 quantity missing 0x prefix: {s:?}"))
    })?;
    if stripped.is_empty() || stripped.len() > 64 {
        return Err(VerifiedRpcError::RpcResponse(format!(
            "u256 quantity hex out of range: {s:?}"
        )));
    }
    U256::from_str_radix(stripped, 16)
        .map_err(|e| VerifiedRpcError::RpcResponse(format!("invalid u256 hex {s:?}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_trie::Trie;

    #[test]
    fn verifies_inclusion_non_inclusion_and_rejects_tampering() {
        let addr_present = Address::from_low_u64_be(0xBEEF);
        let addr_absent = Address::from_low_u64_be(0xCAFE);
        let slot_present = H256::from_low_u64_be(42);
        let slot_absent = H256::from_low_u64_be(99);
        let val = U256::from(123_456_789u64);

        let mut storage_trie = Trie::empty_in_memory();
        let slot_key = keccak_hash(slot_present.as_bytes()).to_vec();
        storage_trie
            .insert(slot_key.clone(), val.encode_to_vec())
            .expect("insert slot");
        // Insert a second slot so the storage trie has a real Branch node!
        let slot2_key = keccak_hash(H256::from_low_u64_be(7).as_bytes()).to_vec();
        storage_trie
            .insert(slot2_key, U256::from(777u64).encode_to_vec())
            .expect("insert slot2");
        let storage_root = storage_trie.hash(&NativeCrypto).expect("storage root");

        let storage_proof: Vec<Bytes> = storage_trie
            .get_proof(&slot_key)
            .expect("storage proof")
            .into_iter()
            .map(Bytes::from)
            .collect();
        let absent_slot_proof: Vec<Bytes> = storage_trie
            .get_proof(&keccak_hash(slot_absent.as_bytes()))
            .expect("absent slot proof")
            .into_iter()
            .map(Bytes::from)
            .collect();

        let code_bytes: &[u8] = &[0x60, 0x00, 0x60, 0x00, 0xf3];
        let code_hash = H256(keccak_hash(code_bytes));
        let acct = AccountState {
            nonce: 9,
            balance: U256::from(777_000u64),
            storage_root,
            code_hash,
        };

        let mut state_trie = Trie::empty_in_memory();
        let addr_key = keccak_hash(addr_present.as_bytes()).to_vec();
        state_trie
            .insert(addr_key.clone(), acct.encode_to_vec())
            .expect("insert acct");
        let addr2_key = keccak_hash(Address::from_low_u64_be(0x1234).as_bytes()).to_vec();
        state_trie
            .insert(
                addr2_key,
                AccountState {
                    nonce: 1,
                    balance: U256::from(100u64),
                    storage_root: *EMPTY_TRIE_HASH,
                    code_hash: *EMPTY_KECCAK_HASH,
                }
                .encode_to_vec(),
            )
            .expect("insert acct2");
        let state_root = state_trie.hash(&NativeCrypto).expect("state root");

        let acct_proof: Vec<Bytes> = state_trie
            .get_proof(&addr_key)
            .expect("acct proof")
            .into_iter()
            .map(Bytes::from)
            .collect();
        let absent_acct_proof: Vec<Bytes> = state_trie
            .get_proof(&keccak_hash(addr_absent.as_bytes()))
            .expect("absent acct proof")
            .into_iter()
            .map(Bytes::from)
            .collect();

        // 1. Inclusion & non-inclusion proofs pass cleanly.
        assert_eq!(
            verify_account_proof(state_root, addr_present, &acct_proof).expect("verify acct"),
            Some(acct)
        );
        assert_eq!(
            verify_account_proof(state_root, addr_absent, &absent_acct_proof)
                .expect("verify absent acct"),
            None
        );
        assert_eq!(
            verify_storage_proof(storage_root, slot_present, &storage_proof).expect("verify slot"),
            val
        );
        assert_eq!(
            verify_storage_proof(storage_root, slot_absent, &absent_slot_proof)
                .expect("verify absent slot"),
            U256::zero()
        );
        verify_bytecode(code_hash, code_bytes).expect("verify bytecode");

        // 2. Truncated proof (missing leaf node!) MUST fail closed, NEVER silently return None!
        assert!(acct_proof.len() >= 2);
        let truncated = &acct_proof[..acct_proof.len() - 1];
        assert!(matches!(
            verify_account_proof(state_root, addr_present, truncated),
            Err(VerifiedRpcError::ProofIntegrity(_))
        ));

        // 3. Flipped byte in proof node MUST fail closed!
        let mut tampered = storage_proof;
        let mut raw = tampered[0].to_vec();
        raw[0] ^= 0x01;
        tampered[0] = Bytes::from(raw);
        assert!(matches!(
            verify_storage_proof(storage_root, slot_present, &tampered),
            Err(VerifiedRpcError::ProofIntegrity(_))
        ));

        // 4. Spoofed bytecode MUST fail closed!
        assert!(matches!(
            verify_bytecode(code_hash, &[0x60, 0x01, 0x60, 0x00, 0xf3]),
            Err(VerifiedRpcError::BytecodeMismatch(_))
        ));

        // 5. Block header hash verification catches any 1-bit header mutation!
        let hdr = BlockHeader {
            number: 42,
            state_root,
            ..Default::default()
        };
        let real_hash = hdr.compute_block_hash(&NativeCrypto);
        verify_block_header_hash(&hdr, real_hash).expect("real header hash");
        let mut bad_hdr = hdr;
        bad_hdr.state_root = H256::from_low_u64_be(0xDEAD);
        assert!(matches!(
            verify_block_header_hash(&bad_hdr, real_hash),
            Err(VerifiedRpcError::HeaderMismatch(_))
        ));
    }

    #[test]
    fn rejects_oversized_proofs_and_non_empty_proof_for_empty_root() {
        let root = H256::from_low_u64_be(1);
        let addr = Address::from_low_u64_be(2);
        let many: Vec<Bytes> = (0..=MAX_MPT_PROOF_NODES)
            .map(|_| Bytes::from_static(&[0xc0]))
            .collect();
        assert!(matches!(
            verify_account_proof(root, addr, &many),
            Err(VerifiedRpcError::ProofIntegrity(_))
        ));
        let giant = vec![Bytes::from(vec![0xaa; MAX_MPT_NODE_BYTES + 1])];
        assert!(matches!(
            verify_account_proof(root, addr, &giant),
            Err(VerifiedRpcError::ProofIntegrity(_))
        ));
        assert!(matches!(
            verify_storage_proof(
                *EMPTY_TRIE_HASH,
                H256::zero(),
                &[Bytes::from_static(&[0xc0])]
            ),
            Err(VerifiedRpcError::ProofIntegrity(_))
        ));
    }

    #[test]
    fn rejects_header_optional_field_aliasing_and_unused_or_non_canonical_mpt_nodes() {
        use serde_json::json;

        let zero_hash = format!("{:#x}", H256::zero());
        let zero_bloom = format!("0x{}", "00".repeat(256));
        let base_header = json!({
            "parentHash": zero_hash,
            "sha3Uncles": zero_hash,
            "miner": "0x0000000000000000000000000000000000000000",
            "stateRoot": zero_hash,
            "transactionsRoot": zero_hash,
            "receiptsRoot": zero_hash,
            "logsBloom": zero_bloom,
            "difficulty": "0x0",
            "number": "0x1",
            "gasLimit": "0x1c9c380",
            "gasUsed": "0x0",
            "timestamp": "0x66000000",
            "extraData": "0x",
            "mixHash": zero_hash,
            "nonce": "0x0000000000000000",
            "baseFeePerGas": "0x1",
            "withdrawalsRoot": zero_hash,
            "blobGasUsed": "0x0",
            "excessBlobGas": "0x0",
            // Omitting parentBeaconBlockRoot while setting requestsHash MUST fail closed!
            "requestsHash": zero_hash,
        });
        assert!(matches!(
            parse_rpc_block_header(&base_header),
            Err(VerifiedRpcError::HeaderMismatch(_))
        ));

        // Withdrawals root without baseFeePerGas MUST fail closed!
        let bad_shanghai = json!({
            "parentHash": zero_hash,
            "sha3Uncles": zero_hash,
            "miner": "0x0000000000000000000000000000000000000000",
            "stateRoot": zero_hash,
            "transactionsRoot": zero_hash,
            "receiptsRoot": zero_hash,
            "logsBloom": zero_bloom,
            "difficulty": "0x0",
            "number": "0x1",
            "gasLimit": "0x1c9c380",
            "gasUsed": "0x0",
            "timestamp": "0x66000000",
            "extraData": "0x",
            "mixHash": zero_hash,
            "nonce": "0x0000000000000000",
            "withdrawalsRoot": zero_hash,
        });
        assert!(matches!(
            parse_rpc_block_header(&bad_shanghai),
            Err(VerifiedRpcError::HeaderMismatch(_))
        ));

        // Unused extra garbage proof node accompanying a valid proof MUST fail closed!
        let mut storage_trie = Trie::new_temp();
        let slot = H256::from_low_u64_be(5);
        let slot_key = keccak_hash(slot.as_bytes());
        storage_trie
            .insert(slot_key.to_vec(), U256::from(77u64).encode_to_vec())
            .expect("insert slot");
        let root = storage_trie.hash_no_commit(&NativeCrypto);
        let mut proof: Vec<Bytes> = storage_trie
            .get_proof(&slot_key)
            .expect("proof")
            .into_iter()
            .map(Bytes::from)
            .collect();
        proof.push(Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef]));
        assert!(matches!(
            verify_storage_proof(root, slot, &proof),
            Err(VerifiedRpcError::ProofIntegrity(_))
        ));

        // Explicit zero value stored as a storage trie leaf MUST fail closed!
        let mut zero_trie = Trie::new_temp();
        zero_trie
            .insert(slot_key.to_vec(), U256::zero().encode_to_vec())
            .expect("insert explicit zero");
        let zero_root = zero_trie.hash_no_commit(&NativeCrypto);
        let zero_proof: Vec<Bytes> = zero_trie
            .get_proof(&slot_key)
            .expect("zero proof")
            .into_iter()
            .map(Bytes::from)
            .collect();
        assert!(matches!(
            verify_storage_proof(zero_root, slot, &zero_proof),
            Err(VerifiedRpcError::ProofIntegrity(_))
        ));

        // Non-canonical compact path (nonzero low nibble in even-length leaf header byte 0x2f) MUST fail closed!
        let mut bad_compact = Vec::with_capacity(33);
        bad_compact.push(0x2f); // even leaf flag 0x20 with illegal nonzero padding nibble 0x0f
        bad_compact.extend_from_slice(&slot_key);
        let mut bad_leaf_rlp = Vec::new();
        ethrex_rlp::structs::Encoder::new(&mut bad_leaf_rlp)
            .encode_field(&bad_compact)
            .encode_field(&U256::from(1u64).encode_to_vec())
            .finish();
        let bad_leaf_root = H256(keccak_hash(&bad_leaf_rlp));
        assert!(matches!(
            verify_storage_proof(bad_leaf_root, slot, &[Bytes::from(bad_leaf_rlp)]),
            Err(VerifiedRpcError::ProofIntegrity(_))
        ));
    }
}
