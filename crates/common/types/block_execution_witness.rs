use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;

use crate::rkyv_utils::H256Wrapper;
use crate::serde_utils;
use crate::types::{Block, Code, CodeMetadata};
use crate::{
    constants::EMPTY_KECCAK_HASH,
    types::{AccountState, AccountUpdate, BlockHeader, ChainConfig},
};
use ethereum_types::{Address, H256, U256};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_rlp::error::RLPDecodeError;
use ethrex_rlp::structs::{Decoder, Encoder};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_trie::{
    EMPTY_TRIE_HASH, EmbeddedNodeCache, FxHashMap, Nibbles, Node, NodeHash, NodeRef, Trie,
    TrieError,
};
use rkyv::with::{Identity, MapKV};
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};

/// State produced by the guest program execution inside the zkVM. It is
/// essentially built from the `ExecutionWitness`.
/// This state is used during the stateless validation of the zkVM execution.
/// Some data is prepared before the stateless validation, and some data is
/// built on-demand during the stateless validation.
/// This struct must be instantiated, filled, and consumed inside the zkVM.
pub struct GuestProgramState {
    /// Map of code hashes to their corresponding bytecode.
    /// This is computed during guest program execution inside the zkVM,
    /// before the stateless validation.
    pub codes_hashed: BTreeMap<H256, Code>,
    /// Map of block numbers to their corresponding block headers.
    /// The block headers are pushed to the zkVM RLP-encoded, and then
    /// decoded and stored in this map during guest program execution,
    /// inside the zkVM.
    pub block_headers: BTreeMap<u64, BlockHeader>,
    /// The accounts state trie containing the necessary state for the guest
    /// program execution.
    pub state_trie: Trie,
    /// The parent block header of the first block in the batch.
    pub parent_block_header: BlockHeader,
    /// The block number of the first block in the batch.
    pub first_block_number: u64,
    /// The chain configuration.
    pub chain_config: ChainConfig,
    /// Map of hashed addresses to their corresponding storage tries.
    pub storage_tries: BTreeMap<H256, Trie>,
    /// Map of account addresses to their corresponding hashed addresses.
    /// This is a convenience map to avoid recomputing the hashed address
    /// multiple times during guest program execution.
    /// It is built on-demand during guest program execution, inside the zkVM.
    pub account_hashes_by_address: BTreeMap<Address, H256>,
    /// Map of hashed addresses to booleans, indicating whose account's storage tries were
    /// verified.
    /// Verification is done by hashing the trie and comparing the root hash with the account's storage root.
    pub verified_storage_roots: BTreeMap<H256, bool>,
}

/// Witness data produced by the client and consumed by the guest program
/// inside the zkVM.
///
/// It is essentially an `RpcExecutionWitness` but it also contains `ChainConfig`,
/// and `first_block_number`.
#[derive(
    Default, Serialize, Deserialize, rkyv::Serialize, rkyv::Deserialize, rkyv::Archive, Clone,
)]
pub struct ExecutionWitness {
    // Contract bytecodes needed for stateless execution.
    #[rkyv(with = crate::rkyv_utils::VecVecWrapper)]
    pub codes: Vec<Vec<u8>>,
    /// RLP-encoded block headers needed for stateless execution.
    #[rkyv(with = crate::rkyv_utils::VecVecWrapper)]
    pub block_headers_bytes: Vec<Vec<u8>>,
    /// The block number of the first block
    pub first_block_number: u64,
    // The chain config.
    pub chain_config: ChainConfig,
    /// Root node embedded with the rest of the trie's nodes
    pub state_trie_root: Option<Node>,
    /// Root nodes per account storage embedded with the rest of the trie's nodes,
    /// keyed by the keccak256 hash of the account address.
    #[rkyv(with = MapKV<H256Wrapper, Identity>)]
    pub storage_trie_roots: BTreeMap<H256, Node>,
}

/// RPC-friendly representation of an execution witness.
///
/// This is the format returned by the `debug_executionWitness` RPC method.
/// The trie nodes are pre-serialized (via `encode_subtrie`) to avoid
/// expensive traversal on every RPC request.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RpcExecutionWitness {
    #[serde(
        serialize_with = "serde_utils::bytes::vec::serialize",
        deserialize_with = "serde_utils::bytes::vec::deserialize"
    )]
    pub state: Vec<Bytes>,
    #[serde(
        default,
        serialize_with = "serde_utils::bytes::vec::serialize",
        deserialize_with = "serde_utils::bytes::vec::deserialize"
    )]
    pub keys: Vec<Bytes>,
    #[serde(
        serialize_with = "serde_utils::bytes::vec::serialize",
        deserialize_with = "serde_utils::bytes::vec::deserialize"
    )]
    pub codes: Vec<Bytes>,
    #[serde(
        serialize_with = "serde_utils::bytes::vec::serialize",
        deserialize_with = "serde_utils::bytes::vec::deserialize"
    )]
    pub headers: Vec<Bytes>,
}

impl TryFrom<ExecutionWitness> for RpcExecutionWitness {
    type Error = TrieError;

    fn try_from(value: ExecutionWitness) -> Result<Self, Self::Error> {
        let mut nodes = Vec::new();
        // Accounts sharing a storage root, and tries sharing a subtrie, embed the same nodes:
        // each subtrie is encoded once.
        let mut encoded = FxHashSet::default();
        for root in value
            .state_trie_root
            .iter()
            .chain(value.storage_trie_roots.values())
        {
            encode_subtrie_once(
                root,
                root.compute_hash(&NativeCrypto),
                &mut encoded,
                &mut nodes,
            );
        }
        let mut codes = value.codes;
        let mut headers = value.block_headers_bytes;
        sort_witness_lists(&mut nodes, &mut codes, &mut headers);
        Ok(Self {
            state: nodes.into_iter().map(Bytes::from).collect(),
            keys: Vec::new(),
            codes: codes.into_iter().map(Bytes::from).collect(),
            headers: headers.into_iter().map(Bytes::from).collect(),
        })
    }
}

/// Pushes the encoding of `node`, whose hash is `hash`, and of every node embedded beneath it,
/// as `Node::encode_subtrie` does, unless `encoded` holds `hash`: that subtrie was pushed
/// already. Embedding builds every subtrie from one set of nodes by hash
/// (`Trie::get_embedded_root`), so subtries of equal hash embed the same nodes.
fn encode_subtrie_once(
    node: &Node,
    hash: NodeHash,
    encoded: &mut FxHashSet<NodeHash>,
    nodes: &mut Vec<Vec<u8>>,
) {
    if !encoded.insert(hash) {
        return;
    }
    let children: &[NodeRef] = match node {
        Node::Branch(branch) => &branch.choices,
        Node::Extension(extension) => std::slice::from_ref(&extension.child),
        Node::Leaf(_) => &[],
    };
    for child in children {
        if let NodeRef::Node(child_node, _) = child {
            encode_subtrie_once(
                child_node,
                child.compute_hash(&NativeCrypto),
                encoded,
                nodes,
            );
        }
    }
    nodes.push(node.encode_to_vec());
}

/// Puts a witness's lists in canonical order (EIP-8025, `ExtWitness`): state nodes and
/// codes sorted lexicographically and deduplicated (identical storage subtries would otherwise
/// emit identical nodes twice); headers ascending by block number and deduplicated (the same
/// ancestor header can be referenced by more than one block).
pub fn sort_witness_lists(
    nodes: &mut Vec<Vec<u8>>,
    codes: &mut Vec<Vec<u8>>,
    headers: &mut Vec<Vec<u8>>,
) {
    nodes.sort();
    nodes.dedup();
    codes.sort();
    codes.dedup();
    sort_witness_headers(headers);
}

/// Puts a witness's headers in canonical order, as [`sort_witness_lists`] does: ascending by
/// block number and deduplicated.
pub fn sort_witness_headers(headers: &mut Vec<Vec<u8>>) {
    headers.sort_by_cached_key(|bytes| {
        // Undecodable headers sort last; consumers reject them on decode anyway.
        BlockHeader::decode(bytes)
            .map(|header| header.number)
            .unwrap_or(u64::MAX)
    });
    // Identical headers share a block number, so they are now adjacent.
    headers.dedup();
}

impl RpcExecutionWitness {
    /// The witness as JSON, byte for byte what `serde_json::to_vec` writes, built in one
    /// buffer sized up front with each item's hex written straight into it.
    pub fn to_json_bytes(&self) -> Vec<u8> {
        write_witness_json(&self.state, &self.keys, &self.codes, &self.headers)
    }
}

/// Writes `{"state":[..],"keys":[..],"codes":[..],"headers":[..]}`, each item a `0x`-prefixed
/// lowercase hex string: an [`RpcExecutionWitness`] of these lists, serialized exactly as
/// `serde_json::to_vec` does, without building one.
pub fn write_witness_json<S, K, C, H>(
    state: &[S],
    keys: &[K],
    codes: &[C],
    headers: &[H],
) -> Vec<u8>
where
    S: AsRef<[u8]>,
    K: AsRef<[u8]>,
    C: AsRef<[u8]>,
    H: AsRef<[u8]>,
{
    // Each item takes its hex, the `0x` prefix, two quotes and a comma.
    fn list_len<T: AsRef<[u8]>>(items: &[T]) -> usize {
        2 + items
            .iter()
            .map(|item| 2 * item.as_ref().len() + 5)
            .sum::<usize>()
    }
    fn write_list<T: AsRef<[u8]>>(out: &mut Vec<u8>, items: &[T]) {
        out.push(b'[');
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            out.push(b'"');
            serde_utils::push_hex_prefixed(out, item.as_ref());
            out.push(b'"');
        }
        out.push(b']');
    }

    let mut out = Vec::with_capacity(
        40 + list_len(state) + list_len(keys) + list_len(codes) + list_len(headers),
    );
    out.extend_from_slice(b"{\"state\":");
    write_list(&mut out, state);
    out.extend_from_slice(b",\"keys\":");
    write_list(&mut out, keys);
    out.extend_from_slice(b",\"codes\":");
    write_list(&mut out, codes);
    out.extend_from_slice(b",\"headers\":");
    write_list(&mut out, headers);
    out.push(b'}');
    out
}

/// Geth's `ExtWitness` wire shape, returned by
/// `engine_newPayloadWithWitness*`: an RLP list of
/// `(headers, codes, state, keys)`, with headers ascending by block number
/// and code/state byte lists sorted lexicographically. Geth currently emits
/// empty `keys`, but the trailing field is part of the RLP shape.
/// Reference:
/// https://github.com/ethereum/go-ethereum/blob/4daaaadfc4706b0a49d4dfde3559de7be968c28a/core/stateless/encoding.go#L30-L52
#[derive(Debug, Clone)]
pub struct ExtWitness {
    pub headers: Vec<BlockHeader>,
    pub codes: Vec<Bytes>,
    pub state: Vec<Bytes>,
    pub keys: Vec<Bytes>,
}

impl RLPEncode for ExtWitness {
    fn encode(&self, buf: &mut dyn bytes::BufMut) {
        Encoder::new(buf)
            .encode_field(&self.headers)
            .encode_field(&self.codes)
            .encode_field(&self.state)
            .encode_field(&self.keys)
            .finish();
    }
}

impl RLPDecode for ExtWitness {
    fn decode_unfinished(rlp: &[u8]) -> Result<(Self, &[u8]), RLPDecodeError> {
        let decoder = Decoder::new(rlp)?;
        let (headers, decoder) = decoder.decode_field("headers")?;
        let (codes, decoder) = decoder.decode_field("codes")?;
        let (state, decoder) = decoder.decode_field("state")?;
        let (keys, decoder) = decoder.decode_field("keys")?;
        let remaining = decoder.finish()?;
        Ok((
            ExtWitness {
                headers,
                codes,
                state,
                keys,
            },
            remaining,
        ))
    }
}

impl RpcExecutionWitness {
    /// Convert an RPC execution witness into the internal [`ExecutionWitness`]
    /// format by rebuilding trie structures from the flat node list.
    /// `decoded_headers` is reused (typically from [`decode_witness_headers`])
    /// to avoid a second RLP decode.
    pub fn into_execution_witness(
        self,
        chain_config: ChainConfig,
        first_block_number: u64,
        decoded_headers: &[BlockHeader],
        crypto: &dyn Crypto,
    ) -> Result<ExecutionWitness, GuestProgramStateError> {
        let initial_state_root = find_parent_state_root(decoded_headers, first_block_number)?;
        // Drop nodes shorter than a hash, as `rebuild_state_and_storage_tries` explains,
        // which also drops the `0x80` Null-node sentinel some `debug_executionWitness`
        // producers emit. Undecodable/unused nodes are dropped per EELS
        // `test_validation_state_extra_unused_trie_node`; missing needed nodes surface
        // later as `RootNotFound` from `get_embedded_root_committed`.
        let nodes: FxHashMap<H256, Node> = self
            .state
            .into_iter()
            .filter_map(|b| {
                if b.len() < 32 {
                    return None;
                }
                let node = Node::decode(&b).ok()?;
                Some((H256(crypto.keccak256(&b)), node))
            })
            .collect();

        // get state trie root and embed the rest of the trie into it
        let state_trie_root = if let NodeRef::Node(state_trie_root, _) =
            Trie::get_embedded_root_committed(
                &nodes,
                initial_state_root,
                crypto,
                SECURED_TRIE_KEY_NIBBLES,
            )? {
            Some((*state_trie_root).clone())
        } else {
            None
        };

        // Walk the state trie to discover accounts and their storage roots,
        // instead of relying on the keys field which is being removed from the RPC spec.
        let mut storage_trie_roots = BTreeMap::new();
        if let Some(state_trie_root) = &state_trie_root {
            let mut accounts = Vec::new();
            collect_accounts_from_trie(
                state_trie_root,
                Nibbles::from_raw(&[], false),
                &mut accounts,
                &nodes,
                crypto,
            );

            for (hashed_address, storage_root_hash) in accounts {
                if storage_root_hash == EMPTY_TRIE_HASH {
                    continue;
                }
                if !nodes.contains_key(&storage_root_hash) {
                    continue;
                }
                let node = Trie::get_embedded_root_committed(
                    &nodes,
                    storage_root_hash,
                    crypto,
                    SECURED_TRIE_KEY_NIBBLES,
                )?;
                let NodeRef::Node(node, _) = node else {
                    return Err(GuestProgramStateError::Custom(
                        "execution witness does not contain non-empty storage trie".to_string(),
                    ));
                };
                storage_trie_roots.insert(hashed_address, (*node).clone());
            }
        }

        Ok(ExecutionWitness {
            codes: self.codes.into_iter().map(|b| b.to_vec()).collect(),
            chain_config,
            first_block_number,
            block_headers_bytes: self.headers.into_iter().map(|b| b.to_vec()).collect(),
            state_trie_root,
            storage_trie_roots,
        })
    }
}

impl ExecutionWitness {
    /// Build an `ExecutionWitness` from an SSZ stateless input. Used by the
    /// stateless validator (EXECUTE precompile and zkVM guest program).
    ///
    /// `first_block_number` is taken from the payload's block number, and
    /// `initial_state_root` is recovered by finding the parent header
    /// (`number == first_block_number - 1`) among the witness headers — same
    /// convention as `RpcExecutionWitness::into_execution_witness`.
    ///
    /// The `ChainConfig` is derived from the input's `chain_id` alone via
    /// [`amsterdam_chain_config`]; #3278 removed chain configuration from the
    /// wire, so the fork comes from the schema-id prefix instead.
    pub fn from_ssz(
        input: &crate::types::stateless_ssz::SszStatelessInput,
        crypto: &dyn Crypto,
    ) -> Result<Self, GuestProgramStateError> {
        let first_block_number = input.new_payload_request.execution_payload.block_number;

        // In wire order, before any sort or dedup: reordering hides violations.
        // Without this a witness whose headers do not form a chain is accepted,
        // and a guest that accepts a payload the spec rejects can prove an
        // invalid state transition (`test_validation_headers_non_contiguous_chain`).
        // Extracted once and reused: `headers_as_vecs` copies every header out of
        // the SSZ list (up to `MAX_WITNESS_HEADERS`), and the same bytes are also
        // what `block_headers_bytes` below is built from.
        let block_headers_bytes = input.witness.headers_as_vecs();
        let headers = decode_witness_headers(&block_headers_bytes)?;
        validate_witness_headers_chain(&headers, crypto)?;

        let initial_state_root = find_parent_state_root(&headers, first_block_number)?;

        let (state_trie_root, storage_trie_roots) = rebuild_state_and_storage_tries(
            input.witness.state_as_vecs(),
            initial_state_root,
            crypto,
        )?;

        Ok(Self {
            codes: input.witness.codes_as_vecs(),
            block_headers_bytes,
            first_block_number,
            chain_config: amsterdam_chain_config(input.chain_id),
            state_trie_root,
            storage_trie_roots,
        })
    }
}

/// Rebuild the embedded state trie and per-account storage tries from a flat
/// list of trie-node preimages (same format as `debug_executionWitness.state`
/// and SSZ `ExecutionWitness.state`).
fn rebuild_state_and_storage_tries<I, B>(
    state_bytes: I,
    initial_state_root: H256,
    crypto: &dyn Crypto,
) -> Result<(Option<Node>, BTreeMap<H256, Node>), GuestProgramStateError>
where
    I: IntoIterator<Item = B>,
    B: AsRef<[u8]>,
{
    // `crypto`, not the free `keccak`: on RISC-V the latter falls through to the
    // software `tiny_keccak` (see `ethrex_crypto::keccak`), so hashing every witness
    // node here would bypass the zkVM's accelerated keccak in the guest.
    let nodes: FxHashMap<H256, Node> = state_bytes
        .into_iter()
        .filter_map(|b| {
            let bytes = b.as_ref();
            // An entry that does not decode as a trie node is skipped rather
            // than rejected. Witnesses legitimately carry such entries: the
            // `Null` node (single byte 0x80) some `debug_executionWitness`
            // implementations emit, and unused nodes the spec explicitly
            // tolerates (`test_validation_state_extra_unused_trie_node`).
            //
            // Skipping is safe because it only makes a node unavailable. If the
            // trie walk actually needs it, `get_embedded_root` fails there — the
            // correct place to reject — and the post-execution state-root check
            // still binds the result either way. Hard-failing here rejected
            // witnesses the spec accepts.
            //
            // A node shorter than 32 bytes is skipped the same way. Such a node is
            // embedded in its parent, so the only way to reach it by hash is a
            // malformed reference, which the spec rejects once the block reaches it
            // (execution-specs #3934). Without the node that reference is just
            // missing and fails there too. A root is the one node referenced by
            // hash whatever its length, but no root of a secured trie is that
            // short: the encoding has to carry a whole 64-nibble key.
            if bytes.len() < 32 {
                return None;
            }
            Some((H256(crypto.keccak256(bytes)), Node::decode(bytes).ok()?))
        })
        .collect();

    // `_committed` pre-seeds each node's hash slot, so later hashing of the subtree
    // reuses the known value instead of re-encoding and re-hashing the whole trie.
    // Sound here because `nodes` is keyed by the hash of the very bytes it decodes.
    // Shared by the state trie and every storage trie, so that a node is embedded
    // once however many of them name it. Without it, accounts that all name one
    // storage root would each embed their own copy of that trie.
    let mut cache = EmbeddedNodeCache::default();
    let state_trie_root = if let NodeRef::Node(state_trie_root, _) =
        Trie::get_embedded_root_committed_cached(
            &nodes,
            initial_state_root,
            crypto,
            SECURED_TRIE_KEY_NIBBLES,
            &mut cache,
        )? {
        Some((*state_trie_root).clone())
    } else {
        None
    };

    // Walk the state trie to discover accounts and their storage roots,
    // instead of relying on the keys field which is being removed from the
    // RPC spec.
    let mut storage_trie_roots = BTreeMap::new();
    if let Some(root) = &state_trie_root {
        let accounts = collect_accounts_from_embedded_trie(root, &nodes, crypto);
        for (hashed_address, storage_root_hash) in accounts {
            if storage_root_hash == EMPTY_TRIE_HASH || !nodes.contains_key(&storage_root_hash) {
                continue;
            }
            let node = Trie::get_embedded_root_committed_cached(
                &nodes,
                storage_root_hash,
                crypto,
                SECURED_TRIE_KEY_NIBBLES,
                &mut cache,
            )?;
            let NodeRef::Node(node, _) = node else {
                return Err(GuestProgramStateError::Custom(
                    "execution witness does not contain non-empty storage trie".to_string(),
                ));
            };
            storage_trie_roots.insert(hashed_address, (*node).clone());
        }
    }

    Ok((state_trie_root, storage_trie_roots))
}

/// RLP-decode the raw header byte slices into a `Vec<BlockHeader>`.
pub fn decode_witness_headers<B: AsRef<[u8]>>(
    headers_bytes: &[B],
) -> Result<Vec<BlockHeader>, GuestProgramStateError> {
    headers_bytes
        .iter()
        .map(|b| BlockHeader::decode(b.as_ref()).map_err(GuestProgramStateError::from))
        .collect()
}

/// Locate the parent block's state root from a slice of decoded headers.
/// Returns an error if `first_block_number == 0` (no parent possible) or if the
/// parent header is not in the slice.
fn find_parent_state_root(
    headers: &[BlockHeader],
    first_block_number: u64,
) -> Result<H256, GuestProgramStateError> {
    let parent_number = first_block_number
        .checked_sub(1)
        .ok_or(GuestProgramStateError::Custom(
            "first_block_number must be > 0 (need parent header)".to_string(),
        ))?;
    headers
        .iter()
        .find(|h| h.number == parent_number)
        .map(|h| h.state_root)
        .ok_or_else(|| {
            GuestProgramStateError::Custom(format!("header for block {parent_number} not found"))
        })
}

/// Check that `headers[1..]` link via `parent_hash == keccak(RLP(prev))` AND
/// `number == prev.number + 1`, in input order. The first header is
/// intentionally unanchored here; the parent end is bound by the post-execution
/// state-root check in `execute_blocks`.
///
/// Call before any dedup, and before any sort where the order is part of the format, since
/// they hide violations.
pub fn validate_witness_headers_chain(
    headers: &[BlockHeader],
    crypto: &dyn Crypto,
) -> Result<(), GuestProgramStateError> {
    for pair in headers.windows(2) {
        let (prev, next) = (&pair[0], &pair[1]);
        if prev.number.checked_add(1) != Some(next.number)
            || next.parent_hash != prev.compute_block_hash(crypto)
        {
            return Err(GuestProgramStateError::NoncontiguousBlockHeaders);
        }
    }
    Ok(())
}

/// Recursively walks an embedded state trie node and collects
/// `(hashed_address, storage_root)` pairs from leaf nodes.
fn collect_accounts_from_trie(
    node: &Node,
    path: Nibbles,
    accounts: &mut Vec<(H256, H256)>,
    nodes: &FxHashMap<H256, Node>,
    crypto: &dyn Crypto,
) {
    match node {
        Node::Branch(branch) => {
            for (i, child) in branch.choices.iter().enumerate() {
                let child_node: Option<&Node> = match child {
                    NodeRef::Node(n, _) => Some(n),
                    NodeRef::Hash(hash) if hash.is_valid() => nodes.get(&hash.finalize(crypto)),
                    _ => None,
                };
                if let Some(child_node) = child_node {
                    collect_accounts_from_trie(
                        child_node,
                        path.append_new(i as u8),
                        accounts,
                        nodes,
                        crypto,
                    );
                }
            }
        }
        Node::Extension(ext) => {
            let child_node: Option<&Node> = match &ext.child {
                NodeRef::Node(n, _) => Some(n),
                NodeRef::Hash(hash) if hash.is_valid() => nodes.get(&hash.finalize(crypto)),
                _ => None,
            };
            if let Some(child_node) = child_node {
                collect_accounts_from_trie(
                    child_node,
                    path.concat(&ext.prefix),
                    accounts,
                    nodes,
                    crypto,
                );
            }
        }
        Node::Leaf(leaf) => {
            let full_path = path.concat(&leaf.partial);
            let path_bytes = full_path.to_bytes();
            if path_bytes.len() == 32 {
                let hashed_address = H256::from_slice(&path_bytes);
                match AccountState::decode(&leaf.value) {
                    Ok(account_state) => {
                        accounts.push((hashed_address, account_state.storage_root));
                    }
                    Err(e) => {
                        tracing::debug!(
                            ?hashed_address,
                            error = %e,
                            "Skipping leaf with un-decodable account state"
                        );
                    }
                }
            } else {
                tracing::debug!(
                    path_len = path_bytes.len(),
                    "Skipping leaf with unexpected path length (expected 32)"
                );
            }
        }
    }
}

/// Nibbles in a secured trie key: the keccak of an address or of a storage slot.
/// Embedding rejects a witness trie whose paths do not end there
/// (`test_witness_state_rejects_overlength_secured_trie_path`).
const SECURED_TRIE_KEY_NIBBLES: usize = 64;

#[derive(thiserror::Error, Debug)]
pub enum GuestProgramStateError {
    #[error("Failed to rebuild tries: {0}")]
    RebuildTrie(String),
    #[error("Failed to apply account updates {0}")]
    ApplyAccountUpdates(String),
    #[error("DB error: {0}")]
    Database(String),
    #[error("No block headers stored, should at least store parent header")]
    NoBlockHeaders,
    #[error("Parent block header of block {0} was not found")]
    MissingParentHeaderOf(u64),
    #[error("Non-contiguous block headers")]
    NoncontiguousBlockHeaders,
    #[error("Bytecode for code hash {0} was not found in witness")]
    MissingBytecode(H256),
    #[error("Trie error: {0}")]
    Trie(#[from] TrieError),
    #[error("RLP Decode: {0}")]
    RLPDecode(#[from] RLPDecodeError),
    #[error("Unreachable code reached: {0}")]
    Unreachable(String),
    #[error("Custom error: {0}")]
    Custom(String),
}

impl GuestProgramState {
    pub fn from_witness(
        value: ExecutionWitness,
        crypto: &dyn Crypto,
    ) -> Result<Self, GuestProgramStateError> {
        let mut block_headers = decode_witness_headers(&value.block_headers_bytes)?;
        // An `ExecutionWitness` lists its headers in no set order: the host collects them newest
        // first. Sorted, two headers of one height are next to each other and break the chain,
        // where the map below would keep one of them unseen.
        block_headers.sort_by_key(|header| header.number);
        validate_witness_headers_chain(&block_headers, crypto)?;
        let block_headers: BTreeMap<u64, BlockHeader> = block_headers
            .into_iter()
            .map(|header| (header.number, header))
            .collect();

        let parent_number =
            value
                .first_block_number
                .checked_sub(1)
                .ok_or(GuestProgramStateError::Custom(
                    "First block number cannot be zero".to_string(),
                ))?;

        let parent_header = block_headers.get(&parent_number).cloned().ok_or(
            GuestProgramStateError::MissingParentHeaderOf(value.first_block_number),
        )?;

        // hash state trie nodes
        let state_trie = if let Some(state_trie_root) = value.state_trie_root {
            Trie::new_temp_with_root(state_trie_root.into())
        } else {
            Trie::new_temp()
        };
        state_trie.hash_no_commit(crypto);

        let mut storage_tries = BTreeMap::new();
        for (hashed_address, storage_trie_root) in value.storage_trie_roots {
            // hash storage trie nodes
            let storage_trie = Trie::new_temp_with_root(storage_trie_root.into());
            storage_trie.hash_no_commit(crypto);
            storage_tries.insert(hashed_address, storage_trie);
        }

        // hash codes
        // TODO: codes here probably needs to be Vec<Code>, rather than recomputing here. This requires rkyv implementation.
        let codes_hashed = value
            .codes
            .into_iter()
            .map(|code| {
                let code = Code::from_bytecode(code.into(), crypto);
                (code.hash, code)
            })
            .collect();

        Ok(GuestProgramState {
            codes_hashed,
            state_trie,
            storage_tries,
            block_headers,
            parent_block_header: parent_header,
            first_block_number: value.first_block_number,
            chain_config: value.chain_config,
            account_hashes_by_address: BTreeMap::new(),
            verified_storage_roots: BTreeMap::new(),
        })
    }
}

impl GuestProgramState {
    /// Helper function to apply account updates to the execution witness
    /// It updates the state trie and storage tries with the given account updates
    /// Returns an error if the updates cannot be applied
    pub fn apply_account_updates(
        &mut self,
        account_updates: &[AccountUpdate],
        crypto: &dyn Crypto,
    ) -> Result<(), GuestProgramStateError> {
        // Apply in address order, as the host does while recording the witness. A removal
        // that leaves a branch with one child reads that child, so the order decides which
        // nodes the witness must hold; the list comes from a seeded map, so it is not sorted.
        let mut ordered: Vec<&AccountUpdate> = account_updates.iter().collect();
        ordered.sort_unstable_by_key(|update| update.address);

        // Pre-resolve hashed addresses once for all ordered updates, batching uncached
        // addresses via SIMD keccak256_batch.
        let mut hashed_addresses: Vec<H256> = vec![H256::zero(); ordered.len()];
        let mut missing_addr_indices: Vec<usize> = Vec::new();
        for (idx, update) in ordered.iter().enumerate() {
            if let Some(&cached) = self.account_hashes_by_address.get(&update.address) {
                hashed_addresses[idx] = cached;
            } else {
                missing_addr_indices.push(idx);
            }
        }
        if !missing_addr_indices.is_empty() {
            let mut raw_addrs: Vec<[u8; 20]> = Vec::with_capacity(missing_addr_indices.len());
            for &idx in &missing_addr_indices {
                raw_addrs.push(ordered[idx].address.to_fixed_bytes());
            }
            let mut digests = vec![[0u8; 32]; raw_addrs.len()];
            let slices: Vec<&[u8]> = raw_addrs.iter().map(|a| a.as_slice()).collect();
            crypto.keccak256_batch(&slices, &mut digests);
            for (&idx, digest) in missing_addr_indices.iter().zip(digests) {
                let h = H256(digest);
                self.account_hashes_by_address
                    .insert(ordered[idx].address, h);
                hashed_addresses[idx] = h;
            }
        }

        // Under native rayon execution, update and hash independent per-account storage
        // tries in parallel before applying state_trie mutations. Require unique account
        // addresses so multiple updates targeting the same account are serialized in order.
        #[cfg(feature = "rayon")]
        let all_unique_addrs = {
            let mut seen = rustc_hash::FxHashSet::with_capacity_and_hasher(
                hashed_addresses.len(),
                Default::default(),
            );
            hashed_addresses.iter().all(|h| seen.insert(*h))
        };

        #[cfg(feature = "rayon")]
        let parallel_storage_roots: Option<rustc_hash::FxHashMap<H256, H256>> = if all_unique_addrs
        {
            use rayon::prelude::*;
            let mut tasks: Vec<(H256, Trie, &AccountUpdate)> = Vec::new();
            for (update, &hashed_address) in ordered.iter().zip(&hashed_addresses) {
                if !update.removed && !update.added_storage.is_empty() {
                    let trie = if update.removed_storage {
                        Trie::default()
                    } else {
                        self.storage_tries
                            .remove(&hashed_address)
                            .unwrap_or_default()
                    };
                    tasks.push((hashed_address, trie, *update));
                }
            }
            if tasks.len() >= 2 {
                let results: Result<Vec<(H256, Trie, H256)>, GuestProgramStateError> = tasks
                    .into_par_iter()
                    .map(|(hashed_address, mut storage_trie, update)| {
                        apply_storage_updates(&mut storage_trie, &update.added_storage, crypto)?;
                        let storage_root = storage_trie.hash_no_commit(crypto);
                        Ok((hashed_address, storage_trie, storage_root))
                    })
                    .collect();
                let results = results?;
                let mut roots = rustc_hash::FxHashMap::with_capacity_and_hasher(
                    results.len(),
                    Default::default(),
                );
                for (hashed_address, storage_trie, storage_root) in results {
                    self.storage_tries.insert(hashed_address, storage_trie);
                    roots.insert(hashed_address, storage_root);
                }
                Some(roots)
            } else {
                for (hashed_address, trie, update) in tasks {
                    if !update.removed_storage {
                        self.storage_tries.insert(hashed_address, trie);
                    }
                }
                None
            }
        } else {
            None
        };

        // Fast path under std+rayon: when all addresses are unique, no accounts are removed,
        // and the state trie root is a branch node, update all 16 top-level state-trie subtrees
        // in parallel. Check eligibility before precomputing single-storage roots to avoid
        // repeating work if the serial fallback is needed.
        #[cfg(feature = "rayon")]
        if all_unique_addrs
            && ordered.len() >= 16
            && !ordered.iter().any(|u| u.removed)
            && self.state_trie.can_update_branch_buckets_parallel()?
        {
            let mut precomputed_storage_roots: Vec<Option<H256>> =
                Vec::with_capacity(ordered.len());
            for (update, &hashed_address) in ordered.iter().zip(&hashed_addresses) {
                if let Some(info) = &update.info
                    && let Some(code) = &update.code
                {
                    self.codes_hashed.insert(info.code_hash, code.clone());
                }
                if update.removed_storage {
                    self.verified_storage_roots.remove(&hashed_address);
                    if update.added_storage.is_empty() {
                        self.storage_tries.remove(&hashed_address);
                    }
                }
                if update.added_storage.is_empty() {
                    precomputed_storage_roots.push(None);
                } else if let Some(storage_root) = parallel_storage_roots
                    .as_ref()
                    .and_then(|roots| roots.get(&hashed_address).copied())
                {
                    precomputed_storage_roots.push(Some(storage_root));
                } else {
                    if update.removed_storage {
                        self.storage_tries.remove(&hashed_address);
                    }
                    let storage_trie = self.storage_tries.entry(hashed_address).or_default();
                    apply_storage_updates(storage_trie, &update.added_storage, crypto)?;
                    precomputed_storage_roots.push(Some(storage_trie.hash_no_commit(crypto)));
                }
            }
            let entries: Vec<_> = ordered
                .iter()
                .zip(&hashed_addresses)
                .zip(precomputed_storage_roots)
                .map(|((&update, &hashed_address), storage_root)| {
                    (hashed_address.0, (update, storage_root))
                })
                .collect();
            let applied = self.state_trie.try_update_branch_buckets_parallel(
                &entries,
                crypto,
                |existing, &(update, storage_root)| -> Result<Vec<u8>, GuestProgramStateError> {
                    let mut account_state = match existing {
                        Some(encoded_state) => AccountState::decode(&encoded_state)?,
                        None => AccountState::default(),
                    };
                    if update.removed_storage {
                        account_state.storage_root = EMPTY_TRIE_HASH;
                    }
                    if let Some(info) = &update.info {
                        account_state.nonce = info.nonce;
                        account_state.balance = info.balance;
                        account_state.code_hash = info.code_hash;
                    }
                    if let Some(root) = storage_root {
                        account_state.storage_root = root;
                    }
                    Ok(account_state.encode_to_vec())
                },
            )?;
            if applied {
                return Ok(());
            }
        }

        for (update, hashed_address) in ordered.into_iter().zip(hashed_addresses) {
            if update.removed {
                // Remove account from trie and invalidate any cached/verified storage trie so
                // post-execution reads never observe stale pre-deletion storage.
                self.state_trie.remove(hashed_address.as_bytes())?;
                self.storage_tries.remove(&hashed_address);
                self.verified_storage_roots.remove(&hashed_address);
            } else {
                // Add or update AccountState in the trie
                // Fetch current state or create a new state to be inserted
                let mut account_state = match self.state_trie.get(hashed_address.as_bytes())? {
                    Some(encoded_state) => AccountState::decode(&encoded_state)?,
                    None => AccountState::default(),
                };
                if update.removed_storage {
                    account_state.storage_root = EMPTY_TRIE_HASH;
                    self.verified_storage_roots.remove(&hashed_address);
                    if update.added_storage.is_empty() {
                        self.storage_tries.remove(&hashed_address);
                    }
                }
                if let Some(info) = &update.info {
                    account_state.nonce = info.nonce;
                    account_state.balance = info.balance;
                    account_state.code_hash = info.code_hash;
                    // Store updated code in DB
                    if let Some(code) = &update.code {
                        self.codes_hashed.insert(info.code_hash, code.clone());
                    }
                }
                // Store the added storage in the account's storage trie and compute its new root
                if !update.added_storage.is_empty() {
                    #[cfg(feature = "rayon")]
                    if let Some(storage_root) = parallel_storage_roots
                        .as_ref()
                        .and_then(|roots| roots.get(&hashed_address).copied())
                    {
                        account_state.storage_root = storage_root;
                    } else {
                        if update.removed_storage {
                            self.storage_tries.remove(&hashed_address);
                        }
                        let storage_trie = self.storage_tries.entry(hashed_address).or_default();
                        apply_storage_updates(storage_trie, &update.added_storage, crypto)?;
                        account_state.storage_root = storage_trie.hash_no_commit(crypto);
                    }

                    #[cfg(not(feature = "rayon"))]
                    {
                        if update.removed_storage {
                            self.storage_tries.remove(&hashed_address);
                        }
                        let storage_trie = self.storage_tries.entry(hashed_address).or_default();
                        apply_storage_updates(storage_trie, &update.added_storage, crypto)?;
                        account_state.storage_root = storage_trie.hash_no_commit(crypto);
                    }
                }

                self.state_trie.insert(
                    hashed_address.as_bytes().to_vec(),
                    account_state.encode_to_vec(),
                )?;
            }
        }
        Ok(())
    }

    /// Returns the root hash of the state trie
    /// Returns an error if the state trie is not built yet
    pub fn state_trie_root(&self, crypto: &dyn Crypto) -> Result<H256, GuestProgramStateError> {
        Ok(self.state_trie.hash_no_commit(crypto))
    }

    /// Returns Some(block_number) if the hash for block_number is not the parent
    /// hash of block_number + 1. None if there's no such hash.
    ///
    /// Keep in mind that the last block hash (which is a batch's parent hash)
    /// can't be validated against the next header, because it has no successor.
    pub fn get_first_invalid_block_hash(
        &self,
        crypto: &dyn Crypto,
    ) -> Result<Option<u64>, GuestProgramStateError> {
        // Enforces there's at least one block header, so windows() call doesn't panic.
        if self.block_headers.is_empty() {
            return Err(GuestProgramStateError::NoBlockHeaders);
        };

        // Sort in ascending order
        let mut block_headers: Vec<_> = self.block_headers.iter().collect();
        block_headers.sort_by_key(|(number, _)| *number);

        // Validate hashes
        for window in block_headers.windows(2) {
            let (Some((number, header)), Some((next_number, next_header))) =
                (window.first().cloned(), window.get(1).cloned())
            else {
                // windows() returns an empty iterator in this case.
                return Err(GuestProgramStateError::Unreachable(
                    "block header window len is < 2".to_string(),
                ));
            };
            if *next_number != *number + 1 {
                return Err(GuestProgramStateError::NoncontiguousBlockHeaders);
            }

            if next_header.parent_hash != header.compute_block_hash(crypto) {
                return Ok(Some(*number));
            }
        }

        Ok(None)
    }

    /// Retrieves the parent block header for the specified block number
    /// Searches within `self.block_headers`
    pub fn get_block_parent_header(
        &self,
        block_number: u64,
    ) -> Result<&BlockHeader, GuestProgramStateError> {
        self.block_headers
            .get(&block_number.saturating_sub(1))
            .ok_or(GuestProgramStateError::MissingParentHeaderOf(block_number))
    }

    /// Read-only account state lookup for concurrent readers (e.g. `RwLock`-backed witness DB).
    ///
    /// Uses `account_hashes_by_address` if already populated, otherwise hashes `address` on the
    /// fly without requiring `&mut self`.
    pub fn get_account_state_readonly(
        &self,
        address: Address,
        crypto: &dyn Crypto,
    ) -> Result<Option<AccountState>, GuestProgramStateError> {
        let hashed_address = self
            .account_hashes_by_address
            .get(&address)
            .copied()
            .unwrap_or_else(|| hash_address(&address, crypto));

        let encoded_state = match self.state_trie.get(hashed_address.as_bytes()) {
            Ok(None) => return Ok(None),
            Ok(Some(encoded_state)) => encoded_state,
            Err(e) => return Err(GuestProgramStateError::Database(e.to_string())),
        };
        let state = AccountState::decode(&encoded_state).map_err(|_| {
            GuestProgramStateError::Database("Failed to get decode account from trie".to_string())
        })?;

        Ok(Some(state))
    }

    /// Read-only storage slot lookup for concurrent readers when `address`'s storage trie root
    /// has already been verified. Returns `Ok(None)` if the caller must take a write lock once
    /// to verify and record `verified_storage_roots[hashed_address]`.
    pub fn try_get_storage_slot_readonly(
        &self,
        address: Address,
        key: H256,
        crypto: &dyn Crypto,
    ) -> Result<Option<Option<U256>>, GuestProgramStateError> {
        let hashed_address = self
            .account_hashes_by_address
            .get(&address)
            .copied()
            .unwrap_or_else(|| hash_address(&address, crypto));

        if !self
            .verified_storage_roots
            .get(&hashed_address)
            .copied()
            .unwrap_or(false)
        {
            return Ok(None);
        }

        let Some(storage_trie) = self.storage_tries.get(&hashed_address) else {
            return Ok(Some(None));
        };
        let hashed_key = hash_key(&key, crypto);
        if let Some(encoded_key) = storage_trie
            .get(&hashed_key)
            .map_err(|e| GuestProgramStateError::Database(e.to_string()))?
        {
            let val = U256::decode(&encoded_key).map_err(|_| {
                GuestProgramStateError::Database("failed to read storage from trie".to_string())
            })?;
            Ok(Some(Some(val)))
        } else {
            Ok(Some(None))
        }
    }

    /// Strictly read-only, cache-neutral storage slot lookup for post-execution snapshots.
    ///
    /// Always checks current account existence in `state_trie` first (so deleted or non-existent
    /// accounts immediately return `Ok(None)` without consulting any cached storage trie), verifies
    /// the storage trie root against `account.storage_root` without mutating internal caches, and
    /// fails closed on missing or inconsistent trie branches.
    pub fn get_storage_slot_readonly(
        &self,
        address: Address,
        key: H256,
        crypto: &dyn Crypto,
    ) -> Result<Option<U256>, GuestProgramStateError> {
        let Some(account_state) = self.get_account_state_readonly(address, crypto)? else {
            return Ok(None);
        };
        if account_state.storage_root == EMPTY_TRIE_HASH {
            return Ok(None);
        }
        let hashed_address = self
            .account_hashes_by_address
            .get(&address)
            .copied()
            .unwrap_or_else(|| hash_address(&address, crypto));
        let Some(storage_trie) = self.storage_tries.get(&hashed_address) else {
            return Err(GuestProgramStateError::Custom(format!(
                "missing storage trie for account {address}"
            )));
        };
        let root_verified = self
            .verified_storage_roots
            .get(&hashed_address)
            .copied()
            .unwrap_or(false)
            || storage_trie.hash_no_commit(crypto) == account_state.storage_root;
        if !root_verified {
            return Err(GuestProgramStateError::Custom(format!(
                "invalid storage trie for account {address}"
            )));
        }
        let hashed_key = hash_key(&key, crypto);
        if let Some(encoded_val) = storage_trie
            .get(&hashed_key)
            .map_err(|e| GuestProgramStateError::Database(e.to_string()))?
        {
            let val = U256::decode(&encoded_val).map_err(|_| {
                GuestProgramStateError::Database("failed to read storage from trie".to_string())
            })?;
            Ok(Some(val))
        } else {
            Ok(None)
        }
    }

    /// Retrieves the account state from the state trie.
    /// Returns an error if decoding the account state fails.
    pub fn get_account_state(
        &mut self,
        address: Address,
        crypto: &dyn Crypto,
    ) -> Result<Option<AccountState>, GuestProgramStateError> {
        let hashed_address = *self
            .account_hashes_by_address
            .entry(address)
            .or_insert_with(|| hash_address(&address, crypto));

        let encoded_state = match self.state_trie.get(hashed_address.as_bytes()) {
            // The witness proves the account is absent.
            Ok(None) => return Ok(None),
            Ok(Some(encoded_state)) => encoded_state,
            // A missing trie node means the witness lacks the proof needed to
            // resolve this account. Surface it as an error rather than silently
            // treating the account as absent, otherwise a read of an unmodified
            // account (e.g. a failed CALL's target) would pass replay against an
            // incomplete witness (EIP-8025 `witness_validation_state` tests).
            Err(e) => return Err(GuestProgramStateError::Database(e.to_string())),
        };
        let state = AccountState::decode(&encoded_state).map_err(|_| {
            GuestProgramStateError::Database("Failed to get decode account from trie".to_string())
        })?;

        Ok(Some(state))
    }

    /// Fetches the block hash for a specific block number.
    /// Looks up `self.block_headers` and computes the hash if it is not already computed.
    pub fn get_block_hash(
        &self,
        block_number: u64,
        crypto: &dyn Crypto,
    ) -> Result<H256, GuestProgramStateError> {
        // BLOCKHASH can ask for one header a million times in a block, and a guest's heap often
        // never frees, so keep the hash in the header's cache rather than re-encoding it each time.
        self.block_headers
            .get(&block_number)
            .map(|header| {
                *header
                    .hash
                    .get_or_init(|| header.compute_block_hash(crypto))
            })
            .ok_or_else(|| {
                GuestProgramStateError::Database(format!(
                    "Block hash not found for block number {block_number}"
                ))
            })
    }

    /// Retrieves a storage slot value for an account in its storage trie.
    pub fn get_storage_slot(
        &mut self,
        address: Address,
        key: H256,
        crypto: &dyn Crypto,
    ) -> Result<Option<U256>, GuestProgramStateError> {
        let hashed_key = hash_key(&key, crypto);
        let Some(storage_trie) = self.get_valid_storage_trie(address, crypto)? else {
            return Ok(None);
        };
        if let Some(encoded_key) = storage_trie
            .get(&hashed_key)
            .map_err(|e| GuestProgramStateError::Database(e.to_string()))?
        {
            U256::decode(&encoded_key)
                .map_err(|_| {
                    GuestProgramStateError::Database("failed to read storage from trie".to_string())
                })
                .map(Some)
        } else {
            Ok(None)
        }
    }

    /// Retrieves the chain configuration for the execution witness.
    pub fn get_chain_config(&self) -> Result<ChainConfig, GuestProgramStateError> {
        Ok(self.chain_config)
    }

    /// Retrieves the account code for a specific account.
    ///
    /// A missing code hash is always an error: ethrex's own witness producers
    /// include every byte of code the VM reads, and EIP-8025 stateless
    /// validation requires the same.
    pub fn get_account_code(&self, code_hash: H256) -> Result<Code, GuestProgramStateError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        self.codes_hashed
            .get(&code_hash)
            .cloned()
            .ok_or(GuestProgramStateError::MissingBytecode(code_hash))
    }

    /// Retrieves code metadata (length) for a specific code hash.
    /// This is an optimized path for EXTCODESIZE opcode.
    pub fn get_code_metadata(
        &self,
        code_hash: H256,
    ) -> Result<CodeMetadata, GuestProgramStateError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(CodeMetadata { length: 0 });
        }
        self.codes_hashed
            .get(&code_hash)
            .map(|code| CodeMetadata {
                length: code.len() as u64,
            })
            .ok_or(GuestProgramStateError::MissingBytecode(code_hash))
    }

    /// When executing multiple blocks in the L2 it happens that the headers in block_headers correspond to the same block headers that we have in the blocks array. The main goal is to hash these only once and set them in both places.
    /// We also initialize the remaining block headers hashes. If they are set, we check their validity.
    ///
    /// Fails if a header in `block_headers` isn't the one of the block with its number: the hash of the block would be taken for the one of a header that nobody hashed.
    pub fn initialize_block_header_hashes(
        &self,
        blocks: &[Block],
        crypto: &dyn Crypto,
    ) -> Result<(), GuestProgramStateError> {
        let mut block_numbers_in_common = BTreeSet::new();
        for block in blocks {
            let hash = block.header.compute_block_hash(crypto);
            set_hash_or_validate(&block.header, hash)?;

            let number = block.header.number;
            if let Some(header) = self.block_headers.get(&number) {
                // This looks at every field but the hash.
                if *header != block.header {
                    return Err(GuestProgramStateError::Custom(format!(
                        "The witness has another header for block {number}"
                    )));
                }
                block_numbers_in_common.insert(number);
                set_hash_or_validate(header, hash)?;
            }
        }

        for header in self.block_headers.values() {
            if block_numbers_in_common.contains(&header.number) {
                // We have already set this hash in the previous step
                continue;
            }
            let hash = header.compute_block_hash(crypto);
            set_hash_or_validate(header, hash)?;
        }

        Ok(())
    }

    pub fn get_valid_storage_trie(
        &mut self,
        address: Address,
        crypto: &dyn Crypto,
    ) -> Result<Option<&Trie>, GuestProgramStateError> {
        let hashed_address = *self
            .account_hashes_by_address
            .entry(address)
            .or_insert_with(|| hash_address(&address, crypto));

        let is_storage_verified = *self
            .verified_storage_roots
            .get(&hashed_address)
            .unwrap_or(&false);
        if is_storage_verified {
            Ok(self.storage_tries.get(&hashed_address))
        } else {
            let Some(storage_root) = self
                .get_account_state(address, crypto)?
                .map(|a| a.storage_root)
            else {
                // empty account
                return Ok(None);
            };
            let storage_trie = match self.storage_tries.get(&hashed_address) {
                None if storage_root == EMPTY_TRIE_HASH => return Ok(None),
                Some(trie) if trie.hash_no_commit(crypto) == storage_root => trie,
                _ => {
                    return Err(GuestProgramStateError::Custom(format!(
                        "invalid storage trie for account {address}"
                    )));
                }
            };
            self.verified_storage_roots.insert(hashed_address, true);
            Ok(Some(storage_trie))
        }
    }
}

/// Walk an embedded state trie and collect `(hashed_address, storage_root)` pairs
/// from leaf nodes. Resolves `NodeRef::Hash` references using the flat `nodes` map.
///
/// BTreeMap-based counterpart of the `FxHashMap`-based `collect_accounts_from_trie`
/// used by `into_execution_witness`; this one backs the SSZ `from_ssz` path.
pub fn collect_accounts_from_embedded_trie(
    root: &Node,
    nodes: &FxHashMap<H256, Node>,
    crypto: &dyn Crypto,
) -> Vec<(H256, H256)> {
    let mut accounts = Vec::new();
    collect_accounts_from_node(root, Nibbles::default(), &mut accounts, nodes, crypto);
    accounts
}

fn collect_accounts_from_node(
    node: &Node,
    path: ethrex_trie::Nibbles,
    accounts: &mut Vec<(H256, H256)>,
    nodes: &FxHashMap<H256, Node>,
    crypto: &dyn Crypto,
) {
    use ethrex_trie::NodeRef;

    match node {
        Node::Branch(branch) => {
            for (i, child) in branch.choices.iter().enumerate() {
                let child_node: Option<&Node> = match child {
                    NodeRef::Node(n, _) => Some(n),
                    NodeRef::Hash(hash) if hash.is_valid() => nodes.get(&hash.finalize(crypto)),
                    _ => None,
                };
                if let Some(child_node) = child_node {
                    collect_accounts_from_node(
                        child_node,
                        path.append_new(i as u8),
                        accounts,
                        nodes,
                        crypto,
                    );
                }
            }
        }
        Node::Extension(ext) => {
            let child_node: Option<&Node> = match &ext.child {
                NodeRef::Node(n, _) => Some(n),
                NodeRef::Hash(hash) if hash.is_valid() => nodes.get(&hash.finalize(crypto)),
                _ => None,
            };
            if let Some(child_node) = child_node {
                collect_accounts_from_node(
                    child_node,
                    path.concat(&ext.prefix),
                    accounts,
                    nodes,
                    crypto,
                );
            }
        }
        Node::Leaf(leaf) => {
            let full_path = path.concat(&leaf.partial);
            let path_bytes = full_path.to_bytes();
            if path_bytes.len() == 32 {
                let hashed_address = H256::from_slice(&path_bytes);
                match AccountState::decode(&leaf.value) {
                    Ok(account_state) => {
                        accounts.push((hashed_address, account_state.storage_root));
                    }
                    Err(e) => {
                        tracing::debug!(
                            ?hashed_address,
                            error = %e,
                            "Skipping leaf with un-decodable account state"
                        );
                    }
                }
            } else {
                tracing::debug!(
                    path_len = path_bytes.len(),
                    "Skipping leaf with unexpected path length (expected 32)"
                );
            }
        }
    }
}

fn apply_storage_updates(
    storage_trie: &mut Trie,
    added_storage: &crate::seeded_hash::SeededHashMap<H256, U256>,
    crypto: &dyn Crypto,
) -> Result<(), GuestProgramStateError> {
    if added_storage.len() >= 2 {
        let mut keys: Vec<&H256> = Vec::with_capacity(added_storage.len());
        let mut vals: Vec<&U256> = Vec::with_capacity(added_storage.len());
        for (k, v) in added_storage {
            keys.push(k);
            vals.push(v);
        }
        let slices: Vec<&[u8]> = keys.iter().map(|k| k.as_bytes()).collect();
        let mut digests = vec![[0u8; 32]; keys.len()];
        crypto.keccak256_batch(&slices, &mut digests);
        let mut deletes: Vec<[u8; 32]> = Vec::new();
        for (digest, &val) in digests.into_iter().zip(&vals) {
            if val.is_zero() {
                deletes.push(digest);
            } else {
                storage_trie.insert(digest.to_vec(), val.encode_to_vec())?;
            }
        }
        for digest in deletes {
            storage_trie.remove(&digest)?;
        }
    } else {
        for (k, v) in added_storage {
            let hashed_key = hash_key(k, crypto);
            if v.is_zero() {
                storage_trie.remove(&hashed_key)?;
            } else {
                storage_trie.insert(hashed_key, v.encode_to_vec())?;
            }
        }
    }
    Ok(())
}

fn hash_address(address: &Address, crypto: &dyn Crypto) -> H256 {
    H256(crypto.keccak256(&address.to_fixed_bytes()))
}

pub fn hash_key(key: &H256, crypto: &dyn Crypto) -> Vec<u8> {
    crypto.keccak256(&key.to_fixed_bytes()).to_vec()
}

/// Initializes hash of header or validates the hash is correct in case it's already set
/// Note that header doesn't need to be mutable because the hash is a OnceCell
fn set_hash_or_validate(header: &BlockHeader, hash: H256) -> Result<(), GuestProgramStateError> {
    // `set` wouldn't do: if there is a hash already, it gives back the new one.
    if *header.hash.get_or_init(|| hash) != hash {
        return Err(GuestProgramStateError::Custom(format!(
            "Block header hash was previously set for {} with the wrong value. It should be set correctly or left unset.",
            header.number
        )));
    }
    Ok(())
}

/// Build the `ChainConfig` for a stateless input, from its `chain_id` alone.
///
/// execution-specs #3278 removed `ChainConfig` from the wire: activation info and
/// blob schedules are guest-internal knowledge, keyed by `(chain_id, fork)`, with
/// the fork fixed by the schema-id prefix — always Amsterdam (`0x1501`) at that
/// pin, since `deserialize_stateless_input` rejects every other id.
///
/// Every fork up to and including Amsterdam is activated at 0 and no
/// payload-timestamp-versus-activation check is performed. That mirrors EEST,
/// which ships one implementation per fork and therefore skips the check — and
/// matching it is what keeps ethrex byte-identical to the conformance vectors
/// generated from the reference.
///
/// TODO(upstream): `verify_stateless_new_payload` in `stateless.py` comments that
/// "a real implementation MUST do these checks", but #3278 leaves no activation
/// data on the wire to check against. Revisit if upstream reintroduces one, or
/// specifies where a real client should source it. See
/// https://github.com/ethereum/execution-specs/pull/3278
pub fn amsterdam_chain_config(chain_id: u64) -> ChainConfig {
    ChainConfig {
        chain_id,
        homestead_block: Some(0),
        eip150_block: Some(0),
        eip155_block: Some(0),
        eip158_block: Some(0),
        byzantium_block: Some(0),
        constantinople_block: Some(0),
        petersburg_block: Some(0),
        istanbul_block: Some(0),
        berlin_block: Some(0),
        london_block: Some(0),
        terminal_total_difficulty: Some(U256::zero()),
        terminal_total_difficulty_passed: true,
        shanghai_time: Some(0),
        cancun_time: Some(0),
        prague_time: Some(0),
        osaka_time: Some(0),
        // The BPO forks must be activated too, not just the named ones. EIP-7892
        // gives named forks no blob params of their own: `get_fork_blob_schedule`
        // walks the BPO chain and Amsterdam inherits the highest activated entry.
        // Leaving these `None` made that walk fall through to Osaka's schedule
        // (target 6 / max 9 / fraction 5007716) instead of BPO2's (14 / 21 /
        // 11684671), so the guest recomputed a different `excess_blob_gas` than
        // the header carried and rejected valid blob-bearing blocks with
        // `ExcessBlobGasIncorrect`.
        //
        // Only BPO1 and BPO2, matching the `AMSTERDAM_CONFIG` these fixtures are
        // filled against. BPO3-5 have no default `blob_schedule` entry, and a BPO
        // time set without one is rejected as invalid genesis config
        // (`genesis.rs`), so activating them would be both wrong and unresolvable.
        // `hegota`/`lstar` stay unset: they are later than Amsterdam.
        bpo1_time: Some(0),
        bpo2_time: Some(0),
        amsterdam_time: Some(0),
        // NOT `Default` (which is `Address::zero()`). `Requests::from_deposit_receipts`
        // selects deposit logs by `log.address == deposit_contract_address`, so a zero
        // address matches nothing: every deposit in the block is dropped, the recomputed
        // `requests_hash` disagrees with the header's, and a valid block is committed as
        // `successful_validation = false`. The conformance set is
        // `eip8025_optional_proofs`, which carries no deposit case, so no fixture covers
        // this — see `amsterdam_chain_config_sets_deposit_contract` below.
        //
        // #3278 leaves only `chain_id` on the wire, so this cannot be chain-specific.
        // Mainnet's address is used, which is also what EEST fills against
        // (`tooling/ef_tests/blockchain/fork.rs`).
        deposit_contract_address: crate::constants::MAINNET_DEPOSIT_CONTRACT_ADDRESS,
        ..Default::default()
    }
}

#[cfg(test)]
mod amsterdam_chain_config_tests {
    use super::*;

    #[test]
    fn activates_every_fork_through_amsterdam_at_zero() {
        let cfg = amsterdam_chain_config(1);
        assert_eq!(cfg.chain_id, 1);
        for (name, v) in [
            ("shanghai", cfg.shanghai_time),
            ("cancun", cfg.cancun_time),
            ("prague", cfg.prague_time),
            ("osaka", cfg.osaka_time),
            ("amsterdam", cfg.amsterdam_time),
        ] {
            assert_eq!(v, Some(0), "{name} must be active from 0");
        }
        assert!(cfg.terminal_total_difficulty_passed);
    }

    /// Forks past Amsterdam must stay unscheduled: the schema id pins Amsterdam,
    /// so activating a later fork would apply rules the input never asked for.
    #[test]
    fn leaves_post_amsterdam_forks_unscheduled() {
        let cfg = amsterdam_chain_config(1);
        assert_eq!(cfg.hegota_time, None);
        assert_eq!(cfg.lstar_time, None);
    }

    /// Amsterdam must resolve to BPO2's blob schedule, not Osaka's.
    ///
    /// EIP-7892 gives named forks no blob params of their own, so
    /// `get_fork_blob_schedule` walks the BPO chain and Amsterdam inherits the
    /// highest activated entry. When `bpo1_time`/`bpo2_time` were left `None`
    /// here that walk fell through to Osaka, and the guest recomputed
    /// `excess_blob_gas` against target 6 instead of 14 — rejecting valid
    /// blob-bearing blocks with `ExcessBlobGasIncorrect` while the stateful path,
    /// which gets a config with the BPO times set, accepted them. It cost 18
    /// fixture files in the stateless EF run.
    #[test]
    fn resolves_the_bpo2_blob_schedule_at_amsterdam() {
        let cfg = amsterdam_chain_config(1);
        let schedule = cfg
            .get_fork_blob_schedule(0)
            .expect("Amsterdam must resolve a blob schedule");
        let bpo2 = crate::types::BlobSchedule::default().bpo2;
        assert_eq!(
            schedule, bpo2,
            "Amsterdam must inherit BPO2's blob schedule; falling through to \
             Osaka's changes target/max and the base-fee update fraction"
        );
    }

    #[test]
    fn carries_the_chain_id_through() {
        assert_eq!(amsterdam_chain_config(u64::MAX).chain_id, u64::MAX);
    }

    /// A zero `deposit_contract_address` silently drops every deposit in a block:
    /// `Requests::from_deposit_receipts` filters logs by that address, so the
    /// recomputed `requests_hash` disagrees with the header's and the guest commits
    /// `successful_validation = false` for a valid block. The
    /// `eip8025_optional_proofs` conformance set has no deposit case, so this test
    /// is the only thing standing between that and a silent regression.
    #[test]
    fn amsterdam_chain_config_sets_deposit_contract() {
        let config = amsterdam_chain_config(1);
        assert_ne!(
            config.deposit_contract_address,
            crate::Address::zero(),
            "a zero deposit contract address makes every deposit-bearing block invalid"
        );
        assert_eq!(
            config.deposit_contract_address,
            crate::constants::MAINNET_DEPOSIT_CONTRACT_ADDRESS
        );
    }
}

#[cfg(test)]
mod storage_leaf_decoding_tests {
    use super::*;
    use ethrex_crypto::NativeCrypto;

    /// A state holding one account whose storage trie maps `slot` to `leaf`,
    /// stored verbatim as the trie value so malformed encodings reach the reader.
    fn state_with_storage_leaf(address: Address, slot: H256, leaf: Vec<u8>) -> GuestProgramState {
        let crypto = &NativeCrypto;
        let mut storage_trie = Trie::new_temp();
        storage_trie
            .insert(hash_key(&slot, crypto), leaf)
            .expect("insert storage leaf");
        let storage_root = storage_trie.hash_no_commit(crypto);

        let hashed_address = hash_address(&address, crypto);
        let account = AccountState {
            storage_root,
            ..Default::default()
        };
        let mut state_trie = Trie::new_temp();
        state_trie
            .insert(hashed_address.as_bytes().to_vec(), account.encode_to_vec())
            .expect("insert account");

        GuestProgramState {
            codes_hashed: BTreeMap::new(),
            block_headers: BTreeMap::new(),
            state_trie,
            parent_block_header: BlockHeader::default(),
            first_block_number: 0,
            chain_config: ChainConfig::default(),
            storage_tries: BTreeMap::from([(hashed_address, storage_trie)]),
            account_hashes_by_address: BTreeMap::new(),
            verified_storage_roots: BTreeMap::new(),
        }
    }

    fn read(leaf: &[u8]) -> Result<Option<U256>, GuestProgramStateError> {
        let address = Address::from_low_u64_be(0xaa);
        let slot = H256::from_low_u64_be(1);
        state_with_storage_leaf(address, slot, leaf.to_vec()).get_storage_slot(
            address,
            slot,
            &NativeCrypto,
        )
    }

    /// A storage leaf must decode as a canonical RLP `U256` or the read fails.
    ///
    /// execution-specs #3659 (tests-zkevm@v21.0.1) replaced a lenient decode that
    /// returned zero for a list-shaped leaf with `rlp.decode_to(U256, leaf)`, so a
    /// malformed leaf now fails validation. No conformance fixture carries one,
    /// which leaves this test as the only guard: a reader that fell back to zero
    /// would let a witness forge an empty slot. The cases mirror what
    /// `rlp.decode_to(U256, ...)` accepts and rejects.
    #[test]
    fn malformed_storage_leaves_fail_instead_of_reading_as_zero() {
        for (leaf, expected) in [
            (&[0x80][..], U256::zero()),
            (&[0x01][..], U256::one()),
            (&[0x82, 0x01, 0x00][..], U256::from(256)),
        ] {
            assert_eq!(
                read(leaf).expect("canonical leaf must decode"),
                Some(expected),
                "leaf 0x{}",
                hex::encode(leaf)
            );
        }

        let oversized: Vec<u8> = [&[0xa1u8][..], &[0x01; 33][..]].concat();
        for (leaf, what) in [
            (&[0x82, 0x00, 0x01][..], "leading zero byte"),
            (&[0x81, 0x01][..], "single byte wrapped in a length prefix"),
            (&[0xc0][..], "empty list"),
            (&[0xc1, 0x01][..], "list holding a value"),
            (&oversized[..], "33-byte value"),
            (&[0x01, 0x01][..], "trailing byte"),
        ] {
            assert!(
                read(leaf).is_err(),
                "a {what} leaf (0x{}) must fail the read, not decode",
                hex::encode(leaf)
            );
        }
    }
}

#[cfg(test)]
mod secured_trie_path_tests {
    use super::*;
    use ethrex_crypto::NativeCrypto;
    use ethrex_trie::NodeHash;
    use ethrex_trie::node::{BranchNode, ExtensionNode, LeafNode};

    /// Builds a trie mapping every key to an empty account and returns its root plus
    /// the nodes on the keys' paths, which is what a witness carries for them.
    fn trie_over(keys: &[Vec<u8>]) -> (H256, BTreeSet<Vec<u8>>) {
        let mut trie = Trie::new_temp();
        for key in keys {
            trie.insert(key.clone(), AccountState::default().encode_to_vec())
                .expect("insert");
        }
        let mut nodes = BTreeSet::new();
        for key in keys {
            nodes.extend(trie.get_proof(key).expect("proof"));
        }
        (trie.hash_no_commit(&NativeCrypto), nodes)
    }

    fn rebuild(root: H256, nodes: BTreeSet<Vec<u8>>) -> Result<(), GuestProgramStateError> {
        rebuild_state_and_storage_tries(nodes, root, &NativeCrypto).map(|_| ())
    }

    fn assert_rejected(result: Result<(), GuestProgramStateError>) {
        assert!(
            matches!(
                result,
                Err(GuestProgramStateError::Trie(TrieError::KeyLengthMismatch))
            ),
            "expected the secured-path check to reject the trie, got {result:?}"
        );
    }

    #[test]
    fn accepts_a_trie_keyed_by_hashes() {
        let (root, nodes) = trie_over(&[vec![0x11; 32], vec![0x22; 32]]);
        rebuild(root, nodes).expect("64-nibble keys are the secured key length");
    }

    #[test]
    fn rejects_a_leaf_past_the_key_length() {
        // One key, so the root itself is a 66-nibble leaf.
        let (root, nodes) = trie_over(&[vec![0x11; 33]]);
        assert_rejected(rebuild(root, nodes));
    }

    #[test]
    fn rejects_leaves_that_run_past_the_key_length_below_a_branch() {
        // The keys split at the first nibble, so a branch holds two 65-nibble leaves
        // that each end one nibble past the key.
        let (root, nodes) = trie_over(&[vec![0x11; 33], vec![0x22; 33]]);
        assert_rejected(rebuild(root, nodes));
    }

    #[test]
    fn rejects_a_leaf_short_of_the_key_length() {
        let (root, nodes) = trie_over(&[vec![0x11; 31]]);
        assert_rejected(rebuild(root, nodes));
    }

    #[test]
    fn rejects_an_overlength_storage_trie() {
        let crypto = &NativeCrypto;
        let (storage_root, storage_nodes) = trie_over(&[vec![0x33; 33]]);
        let mut state_trie = Trie::new_temp();
        let hashed_address = vec![0x44; 32];
        let account = AccountState {
            storage_root,
            ..Default::default()
        };
        state_trie
            .insert(hashed_address.clone(), account.encode_to_vec())
            .expect("insert account");
        let mut nodes = storage_nodes;
        nodes.extend(state_trie.get_proof(&hashed_address).expect("proof"));
        assert_rejected(rebuild(state_trie.hash_no_commit(crypto), nodes));
    }

    // The shapes below are built by hand, since a trie built by inserting keys never
    // has them. Each one sits on the path to every key, as in execution-specs #3934's
    // `test_witness_state_malformed_nodes.py`.

    /// A leaf whose path is `nibbles` zero nibbles long.
    fn leaf(nibbles: usize, value: Vec<u8>) -> Node {
        let mut path = vec![0; nibbles];
        path.push(16);
        LeafNode::new(Nibbles::from_hex(path), value).into()
    }

    fn account_leaf(nibbles: usize) -> Node {
        leaf(nibbles, AccountState::default().encode_to_vec())
    }

    fn branch(children: Vec<(usize, NodeRef)>, value: Vec<u8>) -> Node {
        let mut choices = BranchNode::EMPTY_CHOICES;
        for (index, child) in children {
            choices[index] = child;
        }
        BranchNode { choices, value }.into()
    }

    fn extension(nibbles: usize, child: NodeRef) -> Node {
        ExtensionNode::new(Nibbles::from_hex(vec![0; nibbles]), child).into()
    }

    /// Adds `node` to the witness and returns how its parent refers to it.
    fn add(nodes: &mut BTreeSet<Vec<u8>>, node: Node) -> NodeRef {
        let encoded = node.encode_to_vec();
        let reference = NodeHash::from_encoded(&encoded, &NativeCrypto);
        nodes.insert(encoded);
        reference.into()
    }

    /// Adds `root` to the witness and returns its hash.
    fn add_root(nodes: &mut BTreeSet<Vec<u8>>, root: Node) -> H256 {
        let encoded = root.encode_to_vec();
        let hash = H256(NativeCrypto.keccak256(&encoded));
        nodes.insert(encoded);
        hash
    }

    fn assert_malformed(result: Result<(), GuestProgramStateError>, reason: &str) {
        assert!(
            matches!(
                &result,
                Err(GuestProgramStateError::Trie(TrieError::MalformedNode(r))) if *r == reason
            ),
            "expected the trie to be rejected with {reason:?}, got {result:?}"
        );
    }

    /// A witness with a branch at the root over two 63-nibble leaves.
    fn branch_root(value: Vec<u8>, children: &[usize]) -> (H256, BTreeSet<Vec<u8>>) {
        let mut nodes = BTreeSet::new();
        let children = children
            .iter()
            .map(|&i| (i, add(&mut nodes, account_leaf(63))))
            .collect();
        let root = add_root(&mut nodes, branch(children, value));
        (root, nodes)
    }

    #[test]
    fn rejects_a_branch_holding_a_value() {
        let (root, nodes) = branch_root(vec![], &[1, 2]);
        rebuild(root, nodes).expect("a branch over two leaves is well-formed");

        let (root, nodes) = branch_root(vec![0x01], &[1, 2]);
        assert_malformed(rebuild(root, nodes), "branch holds a value");
    }

    #[test]
    fn rejects_a_branch_with_one_child() {
        let (root, nodes) = branch_root(vec![], &[1]);
        assert_malformed(rebuild(root, nodes), "branch has fewer than two children");
    }

    #[test]
    fn rejects_an_extension_to_a_leaf() {
        let mut nodes = BTreeSet::new();
        let below = branch(
            vec![
                (1, add(&mut nodes, account_leaf(62))),
                (2, add(&mut nodes, account_leaf(62))),
            ],
            vec![],
        );
        let below = add(&mut nodes, below);
        let root = add_root(&mut nodes, extension(1, below));
        rebuild(root, nodes).expect("an extension to a branch is well-formed");

        let mut nodes = BTreeSet::new();
        let below = add(&mut nodes, account_leaf(63));
        let root = add_root(&mut nodes, extension(1, below));
        assert_malformed(rebuild(root, nodes), "extension child is not a branch");
    }

    /// 64 branches, each with the next one in all 16 slots, are 65 witness entries
    /// that stand for 16^64 accounts.
    #[test]
    fn rejects_exponential_node_sharing() {
        let mut nodes = BTreeSet::new();
        let mut node = account_leaf(0);
        for _ in 0..64 {
            let child = add(&mut nodes, node);
            node = branch((0..16).map(|i| (i, child.clone())).collect(), vec![]);
        }
        let root = add_root(&mut nodes, node);
        assert_malformed(rebuild(root, nodes), "node is shared between key positions");
    }

    /// Accounts that name one storage root share its embedded trie, so the
    /// memory and work don't grow with the number of accounts.
    #[test]
    fn accounts_with_one_storage_root_share_its_trie() {
        let slot = |i: u8| NativeCrypto.keccak256(&[i]).to_vec();
        let mut storage = Trie::new_temp();
        for i in 0u8..32 {
            storage
                .insert(slot(i), vec![i.wrapping_add(1); 33])
                .expect("insert");
        }
        let mut nodes = BTreeSet::new();
        for i in 0u8..32 {
            nodes.extend(storage.get_proof(&slot(i)).expect("proof"));
        }
        let account = AccountState {
            storage_root: storage.hash_no_commit(&NativeCrypto),
            ..Default::default()
        }
        .encode_to_vec();

        let keys: Vec<Vec<u8>> = (0u8..64)
            .map(|i| NativeCrypto.keccak256(&[0xaa, i]).to_vec())
            .collect();
        let mut state = Trie::new_temp();
        for key in &keys {
            state.insert(key.clone(), account.clone()).expect("insert");
        }
        for key in &keys {
            nodes.extend(state.get_proof(key).expect("proof"));
        }
        let root = state.hash_no_commit(&NativeCrypto);

        let (_, storage_tries) =
            rebuild_state_and_storage_tries(nodes, root, &NativeCrypto).expect("rebuild");
        assert_eq!(storage_tries.len(), keys.len());
        let children = |node: &Node| match node {
            Node::Branch(branch) => branch.choices.clone(),
            _ => panic!("the storage root must be a branch"),
        };
        let first = children(storage_tries.values().next().expect("has tries"));
        let mut shared = 0;
        for trie in storage_tries.values() {
            for (a, b) in first.iter().zip(children(trie).iter()) {
                if let (NodeRef::Node(a, _), NodeRef::Node(b, _)) = (a, b) {
                    assert!(std::sync::Arc::ptr_eq(a, b));
                    shared += 1;
                }
            }
        }
        assert!(shared > 0, "the storage trie's children must be embedded");
    }

    #[test]
    fn does_not_resolve_a_hash_reference_to_a_short_node() {
        // A branch 60 nibbles down holds two 3-nibble leaves, each shorter than a
        // hash: one embedded as it should be, the other referenced by its hash.
        let short_leaf = leaf(3, vec![0x01]);
        let encoded = short_leaf.encode_to_vec();
        assert!(encoded.len() < 32);
        let mut nodes = BTreeSet::from([encoded.clone()]);
        let by_hash = NodeRef::from(NodeHash::Hashed(H256(NativeCrypto.keccak256(&encoded))));
        let below = branch(
            vec![
                (1, NodeHash::from_encoded(&encoded, &NativeCrypto).into()),
                (2, by_hash),
            ],
            vec![],
        );
        let below = add(&mut nodes, below);
        let root = add_root(&mut nodes, extension(60, below));

        let (Some(Node::Extension(root)), _) =
            rebuild_state_and_storage_tries(nodes, root, &NativeCrypto).expect("rebuild")
        else {
            panic!("the root must be the extension");
        };
        let NodeRef::Node(below, _) = &root.child else {
            panic!("the branch is in the witness and must be embedded");
        };
        let Node::Branch(below) = &**below else {
            panic!("the extension's child must be the branch");
        };
        // Left as a reference, it fails like a missing node once the block reaches it.
        assert!(matches!(
            below.choices[2],
            NodeRef::Hash(NodeHash::Hashed(_))
        ));
    }
}

#[cfg(test)]
mod block_hash_tests {
    use super::*;
    use ethrex_crypto::NativeCrypto;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Hashes as `NativeCrypto` does and counts the Keccak calls.
    #[derive(Debug, Default)]
    struct CountingCrypto(AtomicUsize);

    impl Crypto for CountingCrypto {
        fn keccak256(&self, input: &[u8]) -> [u8; 32] {
            self.0.fetch_add(1, Ordering::Relaxed);
            NativeCrypto.keccak256(input)
        }
    }

    #[test]
    fn get_block_hash_hashes_each_header_once() {
        let header = BlockHeader {
            number: 7,
            ..Default::default()
        };
        let expected = header.compute_block_hash(&NativeCrypto);
        let state = GuestProgramState {
            codes_hashed: BTreeMap::new(),
            block_headers: BTreeMap::from([(7, header)]),
            state_trie: Trie::new_temp(),
            parent_block_header: BlockHeader::default(),
            first_block_number: 0,
            chain_config: ChainConfig::default(),
            storage_tries: BTreeMap::new(),
            account_hashes_by_address: BTreeMap::new(),
            verified_storage_roots: BTreeMap::new(),
        };
        let crypto = CountingCrypto::default();

        // BLOCKHASH can ask for the same header many times within one block.
        for _ in 0..3 {
            assert_eq!(state.get_block_hash(7, &crypto).unwrap(), expected);
        }
        assert_eq!(crypto.0.load(Ordering::Relaxed), 1);
    }
}

#[cfg(test)]
mod witness_header_tests {
    use super::*;
    use crate::types::BlockBody;
    use ethrex_crypto::NativeCrypto;

    /// Linked headers from number 0 on.
    fn chain<const N: usize>() -> [BlockHeader; N] {
        let mut parent_hash = H256::zero();
        std::array::from_fn(|number| {
            let header = BlockHeader {
                number: number as u64,
                parent_hash,
                ..Default::default()
            };
            parent_hash = header.compute_block_hash(&NativeCrypto);
            header
        })
    }

    /// The state for the block after the headers of [`chain`], from a witness with `headers`.
    fn state(headers: &[&BlockHeader]) -> Result<GuestProgramState, GuestProgramStateError> {
        let witness = ExecutionWitness {
            block_headers_bytes: headers.iter().map(|h| h.encode_to_vec()).collect(),
            first_block_number: 3,
            ..Default::default()
        };
        GuestProgramState::from_witness(witness, &NativeCrypto)
    }

    #[test]
    fn linked_headers_are_accepted_in_any_order() {
        let [first, second, parent] = &chain::<3>();
        for headers in [
            vec![parent],
            vec![parent, second, first],
            vec![first, second, parent],
        ] {
            let state = state(&headers).expect("a chain");
            assert_eq!(state.block_headers.len(), headers.len());
            assert_eq!(state.parent_block_header.number, 2);
        }
    }

    /// The map of headers holds one per height, the last. A second one, the same or another,
    /// is refused wherever it is, and not only when the one kept breaks the chain.
    #[test]
    fn second_header_of_a_height_is_refused() {
        let [first, second, parent] = &chain::<3>();
        let other = &BlockHeader {
            extra_data: Bytes::from_static(b"another"),
            ..second.clone()
        };
        for headers in [
            [first, second, second, parent],
            [first, other, second, parent],
            [first, second, other, parent],
            [other, parent, second, first],
            [parent, second, first, other],
        ] {
            assert!(matches!(
                state(&headers),
                Err(GuestProgramStateError::NoncontiguousBlockHeaders)
            ));
        }
        let other_parent = &BlockHeader {
            state_root: H256::repeat_byte(1),
            ..parent.clone()
        };
        for headers in [[parent, other_parent], [other_parent, parent]] {
            assert!(matches!(
                state(&headers),
                Err(GuestProgramStateError::NoncontiguousBlockHeaders)
            ));
        }
    }

    /// The last header has no other one after it to be checked against, so only the block tells
    /// that it isn't its header.
    #[test]
    fn a_header_that_is_not_the_one_of_its_block_does_not_get_its_hash() {
        let [first, second, parent, header, next] = chain::<5>();
        let blocks = [&header, &next].map(|h| Block::new(h.clone(), BlockBody::empty()));
        let another = BlockHeader {
            state_root: H256::repeat_byte(1),
            ..header.clone()
        };
        let initialize = |header: &BlockHeader| {
            let state = state(&[&first, &second, &parent, header]).expect("a chain");
            let result = state.initialize_block_header_hashes(&blocks, &NativeCrypto);
            result.map(|()| state)
        };

        let error = initialize(&another).map(drop).unwrap_err();
        assert!(error.to_string().contains("another header for block 3"));

        let state = initialize(&header).expect("it is the header of the block");
        for header in [&first, &second, &parent, &header] {
            assert_eq!(
                state.get_block_hash(header.number, &NativeCrypto).unwrap(),
                header.compute_block_hash(&NativeCrypto)
            );
        }
    }

    /// A hash that was set before is not trusted, whether it is in a block or in the witness.
    #[test]
    fn a_wrong_hash_that_is_already_set_is_refused() {
        let [first, second, parent, header] = chain::<4>();
        let wrong_hash = || H256::repeat_byte(1).into();
        for number in 0..=3 {
            let mut state = state(&[&first, &second, &parent, &header]).expect("a chain");
            state.block_headers.get_mut(&number).unwrap().hash = wrong_hash();
            let block = Block::new(header.clone(), BlockBody::empty());
            let result = state.initialize_block_header_hashes(&[block], &NativeCrypto);
            assert!(result.is_err(), "header {number}");
        }

        let mut block = Block::new(header, BlockBody::empty());
        block.header.hash = wrong_hash();
        let state = state(&[&parent]).expect("a chain");
        let result = state.initialize_block_header_hashes(&[block], &NativeCrypto);
        assert!(result.is_err());
    }

    #[test]
    fn headers_that_do_not_link_are_refused() {
        let [first, second, parent] = &chain::<3>();
        let unlinked = &BlockHeader {
            extra_data: Bytes::from_static(b"another"),
            ..second.clone()
        };
        for headers in [vec![first, parent], vec![first, unlinked, parent]] {
            assert!(matches!(
                state(&headers),
                Err(GuestProgramStateError::NoncontiguousBlockHeaders)
            ));
        }
    }
}

#[cfg(test)]
mod witness_json_tests {
    use super::*;

    fn witness(
        state: &[&[u8]],
        keys: &[&[u8]],
        codes: &[&[u8]],
        headers: &[&[u8]],
    ) -> RpcExecutionWitness {
        let to_bytes = |items: &[&[u8]]| {
            items
                .iter()
                .map(|item| Bytes::copy_from_slice(item))
                .collect()
        };
        RpcExecutionWitness {
            state: to_bytes(state),
            keys: to_bytes(keys),
            codes: to_bytes(codes),
            headers: to_bytes(headers),
        }
    }

    #[test]
    fn direct_json_matches_serde_byte_for_byte() {
        let large: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
        let cases = [
            witness(&[], &[], &[], &[]),
            witness(&[b""], &[], &[b""], &[]),
            witness(
                &[&[0x00], &[0xff, 0x0a]],
                &[&[0x22, 0x5c]],
                &[&large],
                &[&[0xf9, 0x02]],
            ),
            witness(&[&large, &[0x80]], &[], &[&[0x60, 0x00]], &[&large, &large]),
        ];
        for witness in cases {
            assert_eq!(
                witness.to_json_bytes(),
                serde_json::to_vec(&witness).unwrap(),
            );
        }
    }

    #[test]
    fn direct_json_round_trips_through_serde() {
        let witness = witness(&[&[1, 2, 3]], &[], &[&[0x60]], &[&[0xc0]]);
        let parsed: RpcExecutionWitness = serde_json::from_slice(&witness.to_json_bytes()).unwrap();
        assert_eq!(parsed.state, witness.state);
        assert_eq!(parsed.codes, witness.codes);
        assert_eq!(parsed.headers, witness.headers);
        assert!(parsed.keys.is_empty());
    }
}

#[cfg(test)]
mod witness_state_tests {
    use super::*;

    /// The root of a trie holding `keys`, hashed, with every node of it embedded beneath.
    fn embedded_trie(keys: impl Iterator<Item = u64>) -> Node {
        let mut trie = Trie::new_temp();
        for key in keys {
            trie.insert(
                NativeCrypto.keccak256(&key.to_be_bytes()).to_vec(),
                U256::from(key + 1).encode_to_vec(),
            )
            .expect("insert");
        }
        Node::clone(&trie.root_node().expect("root read").expect("a root"))
    }

    /// The state nodes of `witness` as encoding each embedded trie whole, then sorting and
    /// deduplicating, lists them.
    fn encoded_whole(witness: &ExecutionWitness) -> Vec<Vec<u8>> {
        let mut nodes = Vec::new();
        for root in witness
            .state_trie_root
            .iter()
            .chain(witness.storage_trie_roots.values())
        {
            root.encode_subtrie(&mut nodes).expect("encode");
        }
        nodes.sort();
        nodes.dedup();
        nodes
    }

    /// Storage tries that are the same trie, embedded as clones of one root and as copies
    /// embedded apart, and tries sharing a subtrie, SHALL have each of their nodes encoded and
    /// pushed once, and the witness SHALL list the state nodes that encoding each trie whole
    /// lists.
    #[test]
    fn shared_subtries_are_encoded_once() {
        let shared = embedded_trie(0..200);
        let mut storage_trie_roots = BTreeMap::new();
        for n in 0..4 {
            storage_trie_roots.insert(H256::from_low_u64_be(n), shared.clone());
        }
        storage_trie_roots.insert(H256::from_low_u64_be(10), embedded_trie(0..200));
        storage_trie_roots.insert(H256::from_low_u64_be(11), embedded_trie(0..201));
        let witness = ExecutionWitness {
            state_trie_root: Some(embedded_trie(1000..1100)),
            storage_trie_roots,
            ..Default::default()
        };
        let expected = encoded_whole(&witness);

        let mut encoded = FxHashSet::default();
        let mut nodes = Vec::new();
        for root in witness
            .state_trie_root
            .iter()
            .chain(witness.storage_trie_roots.values())
        {
            encode_subtrie_once(
                root,
                root.compute_hash(&NativeCrypto),
                &mut encoded,
                &mut nodes,
            );
        }
        let pushed = nodes.len();
        nodes.sort();
        nodes.dedup();
        assert_eq!(pushed, nodes.len(), "no node is pushed twice");
        assert_eq!(nodes, expected);

        let rpc = RpcExecutionWitness::try_from(witness).expect("rpc witness");
        let state: Vec<Vec<u8>> = rpc.state.iter().map(|node| node.to_vec()).collect();
        assert_eq!(state, expected);
    }
}
