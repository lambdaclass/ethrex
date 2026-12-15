//! `conformance emit-vectors bpo2-stateless`: the 0x1401 stateless inputs built from a payload
//! set (the `payloadtest` layout, with its `tests/` and `mutants/` directories), which run
//! mainnet's schema through the guest's own entry point.
//!
//! For the first pre-transition payload of each `BPO2ToAmsterdamAtTime15k` and
//! `BPO2ToBPO3AtTime15k` test, except one whose validation error is `INCORRECT_BLOCK_FORMAT` (an
//! engine-JSON shape a 0x1401 input cannot carry), eth-act's schema crate encodes a
//! `StatelessInputElectraFulu` (`to_schema_prefixed_ssz(ProtocolFork::BPO2)`) of the payload,
//! its versioned hashes, parent beacon root and requests as given, and a witness of every node
//! of the fixture's pre-state tries, every code and the genesis header: a superset of what the
//! block reads, which the spec accepts: `witness_state.py:build_node_db` keys every node by its
//! hash and takes duplicates, extra entries and any order. The node set is checked to hash to
//! the genesis header's state root. The `.out` is the schema crate's root, the fixture's
//! validity, the chain id and `01 14`.
//!
//! Each of the first 10 inputs the fixture expects valid, by name, gives three negatives, each
//! pinned to the stage it targets in `expected-stages.tsv`: the witness without the state-root
//! node (`state-root-lookup`), the genesis header with the last byte of its `requests_hash`
//! flipped, which BPO2's `validate_header` does not read and only the parent-hash link sees
//! (`parent-hash`), and the payload of `<set>/mutants/` with a gas limit one past the 1/1024
//! bound and its block hash recomputed (`header-validation`). Every other input is listed too:
//! `valid` for an expected-true one, and for a fixture's invalid payload the stage its
//! validation error stops at. Names start with `0-` when the expected bit is 1 and `1-` when it
//! is 0.
//!
//! The set `--set` names holds:
//!
//! - `<name>.bin`: each payload, in `payloadtest::read_payload`'s layout.
//! - `manifest.tsv`: one row per payload, the columns `first_payloads` reads.
//! - `tests/<id>.bin`: per test, its chain id, genesis header and pre-state (`read_test`).
//! - `mutants/<name>.bin`: for each expected-valid payload the negatives derive from (at least
//!   the first `DERIVED_FROM` by name), the same payload in `read_payload`'s layout with its gas
//!   limit one past the 1/1024 bound above its parent's (the genesis header's gas limit plus a
//!   1024th of it, which `check_gas_limit` refuses) and its `block_hash` recomputed from the
//!   header that payload implies, so only header validation refuses it.

use std::path::Path;

use crypto::{Crypto, HostCrypto, KECCAK_EMPTY};
use evm::state::Account;
use evm::test_vector::{self, AccountRecord};
use primitives::{B256, U256, rlp};
use ssz::ValidationResult;
use ssz::encode::Input;
use stateless_validator_common::guest::StatelessInput as SchemaInput;
use stateless_validator_common::guest::input::new_payload_request::{
    ConsolidationRequest, DepositRequest, ExecutionPayloadV3, ExecutionRequestsElectraFulu,
    NewPayloadRequest, NewPayloadRequestElectraFulu, Withdrawal, WithdrawalRequest,
};
use stateless_validator_common::guest::input::{ExecutionWitness, ProtocolFork};
use stateless_validator_common::{HashTreeRoot, ProgressiveList, Sha2Hasher, SszList};

use crate::chain::{account_leaf, storage_leaf};
use crate::emit_vectors::{clear, write_manifest, write_pair};
use crate::payloadtest::read_payload;

/// The networks whose payloads the inputs come from.
const NETWORKS: [&str; 2] = ["BPO2ToAmsterdamAtTime15k", "BPO2ToBPO3AtTime15k"];
/// How many expected-true inputs, the first by name, give the derived negatives.
const DERIVED_FROM: usize = 10;

/// One test's first payload, as the set's manifest lists it.
struct Row {
    name: String,
    valid: bool,
    validation_error: String,
    test_file: String,
}

/// What the witness of a test holds.
struct Witness {
    state: Vec<Vec<u8>>,
    codes: Vec<Vec<u8>>,
    genesis: Vec<u8>,
    state_root: B256,
}

/// Writes the vectors of `set` to `out`; returns how many.
pub fn emit(set: &Path, out: &Path) -> Result<usize, String> {
    let rows = first_payloads(set)?;
    let mut vectors: Vec<(String, Vec<u8>, Vec<u8>, String)> = Vec::new();
    let mut sources = Vec::new();
    for row in &rows {
        let payload = std::fs::read(set.join(format!("{}.bin", row.name)))
            .map_err(|error| format!("cannot read {}.bin: {error}", row.name))?;
        let values = read_payload(&payload).map_err(|error| format!("{}: {error}", row.name))?;
        let test = std::fs::read(set.join(&row.test_file))
            .map_err(|error| format!("cannot read {}: {error}", row.test_file))?;
        let (chain_id, witness) =
            read_test(&test).map_err(|error| format!("{}: {error}", row.test_file))?;
        let stage = if row.valid {
            "valid".to_string()
        } else {
            stage_of(&row.validation_error)?.to_string()
        };
        let name = format!("{}-{}", if row.valid { 0 } else { 1 }, row.name);
        let (input, output) = vector(&values, chain_id, &witness, row.valid)
            .map_err(|error| format!("{}: {error}", row.name))?;
        vectors.push((name.clone(), input, output, stage));
        sources.push((name, row, values, chain_id, witness));
    }
    sources.sort_by(|a, b| a.0.cmp(&b.0));
    let derived: Vec<_> = sources
        .iter()
        .filter(|(_, row, ..)| row.valid)
        .take(DERIVED_FROM)
        .collect();
    if derived.len() < DERIVED_FROM {
        return Err(format!("only {} expected-true inputs", derived.len()));
    }
    for (_, row, values, chain_id, witness) in derived {
        let mut without_root = Witness {
            state: witness.state.clone(),
            codes: witness.codes.clone(),
            genesis: witness.genesis.clone(),
            state_root: witness.state_root,
        };
        let crypto = HostCrypto;
        without_root
            .state
            .retain(|node| crypto.keccak256(node) != witness.state_root);
        if without_root.state.len() + 1 != witness.state.len() {
            return Err(format!(
                "{}: the state-root node is not in the witness once",
                row.name
            ));
        }
        let (input, output) = vector(values, *chain_id, &without_root, false)?;
        let name = format!("1-{}-no-state-root", row.name);
        vectors.push((name, input, output, "state-root-lookup".to_string()));

        let mut flipped = Witness {
            state: witness.state.clone(),
            codes: witness.codes.clone(),
            genesis: witness.genesis.clone(),
            state_root: witness.state_root,
        };
        // `requests_hash` is the header's last field, so its last byte is the header's.
        let last = flipped
            .genesis
            .last_mut()
            .ok_or("an empty genesis header")?;
        *last ^= 1;
        let (input, output) = vector(values, *chain_id, &flipped, false)?;
        let name = format!("1-{}-parent-requests-hash", row.name);
        vectors.push((name, input, output, "parent-hash".to_string()));

        let mutant = std::fs::read(set.join("mutants").join(format!("{}.bin", row.name)))
            .map_err(|error| format!("cannot read the mutant of {}: {error}", row.name))?;
        let mutant = read_payload(&mutant).map_err(|error| format!("{}: {error}", row.name))?;
        let (input, output) = vector(&mutant, *chain_id, witness, false)?;
        let name = format!("1-{}-gas-limit", row.name);
        vectors.push((name, input, output, "header-validation".to_string()));
    }

    clear(out)?;
    let mut manifest = String::from("name\texpected_valid\texpected_stage\tbin_len\n");
    let mut stages = String::new();
    for (name, input, output, stage) in &vectors {
        write_pair(out, name, input, output)?;
        let valid = output.get(32).copied().unwrap_or_default();
        manifest.push_str(&format!("{name}\t{valid}\t{stage}\t{}\n", input.len()));
        stages.push_str(&format!("{name}\t{stage}\n"));
    }
    write_manifest(out, &manifest)?;
    let path = out.join("expected-stages.tsv");
    std::fs::write(&path, stages)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(vectors.len())
}

/// The stage a fixture's invalid payload stops at, from its validation error: a transaction
/// the block cannot include fails in execution; a block hash that is not the header's fails
/// there. Any other error is a fixture change this builder has to be told about.
fn stage_of(validation_error: &str) -> Result<&'static str, String> {
    let all = |prefix: &str| {
        validation_error
            .split('|')
            .all(|error| error.starts_with(prefix))
    };
    if all("TransactionException.") {
        return Ok("execution");
    }
    match validation_error {
        "BlockException.INVALID_BLOCK_HASH" => Ok("block-hash"),
        other => Err(format!("no stage for the validation error {other}")),
    }
}

/// The first payload of each BPO2 test in the set's manifest, in the manifest's order, without
/// those an 0x1401 input cannot carry. The manifest is tab-separated with a header line naming
/// at least the columns `name`, `network`, `expected_valid` (`1` or `0`), `validation_error`
/// (the fixture's, empty when valid) and `test_file` (the `tests/<id>.bin` of the payload's
/// test).
fn first_payloads(set: &Path) -> Result<Vec<Row>, String> {
    let path = set.join("manifest.tsv");
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut lines = text.lines();
    let columns: Vec<&str> = lines
        .next()
        .ok_or("an empty manifest")?
        .split('\t')
        .collect();
    let column = |name: &str| {
        columns
            .iter()
            .position(|column| *column == name)
            .ok_or(format!("the manifest has no {name} column"))
    };
    let (name, network, valid, error, test_file) = (
        column("name")?,
        column("network")?,
        column("expected_valid")?,
        column("validation_error")?,
        column("test_file")?,
    );
    let mut seen = std::collections::BTreeSet::new();
    let mut rows = Vec::new();
    for line in lines {
        let fields: Vec<&str> = line.split('\t').collect();
        let field = |index: usize| fields.get(index).copied().ok_or("a short manifest row");
        if !NETWORKS.contains(&field(network)?) || !seen.insert(field(test_file)?.to_string()) {
            continue;
        }
        if field(error)?.contains("INCORRECT_BLOCK_FORMAT") {
            continue;
        }
        rows.push(Row {
            name: field(name)?.to_string(),
            valid: field(valid)? == "1",
            validation_error: field(error)?.to_string(),
            test_file: field(test_file)?.to_string(),
        });
    }
    Ok(rows)
}

/// A test file of the payload set (`tests/<id>.bin`): its chain id and the witness of its
/// pre-state. The layout, integers little-endian, padding zero: `"bpst"`, version 1, three zero
/// bytes; the chain id (u64); the genesis header's RLP length (u32), four zero bytes, the RLP,
/// padded to 8; the pre-state as an account list in `evm::test_vector::parse_accounts`'s
/// layout.
fn read_test(bytes: &[u8]) -> Result<(u64, Witness), String> {
    let rest = bytes
        .strip_prefix(b"bpst\x01\x00\x00\x00")
        .ok_or("not a version 1 test file")?;
    let (chain_id, rest) = rest.split_first_chunk::<8>().ok_or("truncated")?;
    let (len, rest) = rest.split_first_chunk::<8>().ok_or("truncated")?;
    let len = u32::from_le_bytes([len[0], len[1], len[2], len[3]]) as usize;
    let genesis = rest.get(..len).ok_or("truncated")?.to_vec();
    let rest = rest.get(len.next_multiple_of(8)..).ok_or("truncated")?;
    let (accounts, after) =
        test_vector::parse_accounts(rest).map_err(|error| format!("pre-state: {error:?}"))?;
    if !after.is_empty() {
        return Err("bytes after the pre-state".to_string());
    }
    let header = stateless::header::decode_header(&genesis)
        .map_err(|error| format!("the genesis header: {error:?}"))?;
    let (state, codes, root) = pre_state_witness(&accounts);
    if root != header.state_root {
        return Err("the pre-state's nodes do not hash to the genesis state root".to_string());
    }
    Ok((
        u64::from_le_bytes(*chain_id),
        Witness {
            state,
            codes,
            genesis,
            state_root: root,
        },
    ))
}

/// Every node of the pre-state's tries and every code, and the state root.
fn pre_state_witness(accounts: &[AccountRecord<'_>]) -> (Vec<Vec<u8>>, Vec<Vec<u8>>, B256) {
    let crypto = HostCrypto;
    let mut nodes = Vec::new();
    let mut codes: Vec<Vec<u8>> = Vec::new();
    let mut leaves = Vec::new();
    for record in accounts {
        let slots: Vec<([u8; 32], Vec<u8>)> = record
            .slots()
            .map(|(key, value)| (key, U256::from_be_bytes(value)))
            .filter(|(_, value)| !value.is_zero())
            .map(|(key, value)| (crypto.keccak256(key).0, storage_leaf(&value)))
            .collect();
        let storage_root = trie_nodes(slots, &mut nodes);
        let code_hash = crypto.keccak256(record.code);
        if code_hash != KECCAK_EMPTY && !codes.iter().any(|code| code == record.code) {
            codes.push(record.code.to_vec());
        }
        let account = Account {
            nonce: record.nonce,
            balance: record.balance,
            code_hash,
        };
        leaves.push((
            crypto.keccak256(&record.address.0).0,
            account_leaf(&account, &storage_root),
        ));
    }
    let root = trie_nodes(leaves, &mut nodes);
    (nodes, codes, root)
}

/// The root of the secured trie of `leaves` (hashed keys, encoded values), and its nodes
/// appended to `out` as `patricialize` and `encode_internal_node` build them: the root's
/// encoding and every node encoding of 32 bytes or more, which a parent references by hash. The
/// empty trie has no node.
fn trie_nodes(mut leaves: Vec<([u8; 32], Vec<u8>)>, out: &mut Vec<Vec<u8>>) -> B256 {
    let crypto = HostCrypto;
    if leaves.is_empty() {
        return trie::EMPTY_TRIE_ROOT;
    }
    leaves.sort();
    let pairs: Vec<(Vec<u8>, &[u8])> = leaves
        .iter()
        .map(|(key, value)| {
            let nibbles = key
                .iter()
                .flat_map(|byte| [byte >> 4, byte & 0x0f])
                .collect();
            (nibbles, value.as_slice())
        })
        .collect();
    // The root is referenced by its hash whatever its length (`root`).
    let root = patricialize(&pairs, 0, out);
    let hash = crypto.keccak256(&root);
    out.push(root);
    hash
}

/// `encode_internal_node(patricialize(pairs, level))` as the RLP encoding of the node; its
/// children are referenced, those of 32 bytes or more by hash and pushed to `out`.
fn patricialize(pairs: &[(Vec<u8>, &[u8])], level: usize, out: &mut Vec<Vec<u8>>) -> Vec<u8> {
    let mut payload = Vec::new();
    if let [(key, value)] = pairs {
        rlp::write_bytes(
            &mut payload,
            &compact(key.get(level..).unwrap_or_default(), true),
        );
        rlp::write_bytes(&mut payload, value);
        return list(&payload);
    }
    let first = &pairs[0].0;
    let prefix = (level..first.len())
        .take_while(|at| pairs.iter().all(|(key, _)| key.get(*at) == first.get(*at)))
        .count();
    if prefix > 0 {
        rlp::write_bytes(&mut payload, &compact(&first[level..level + prefix], false));
        let child = patricialize(pairs, level + prefix, out);
        payload.extend(reference(child, out));
        return list(&payload);
    }
    for nibble in 0..16u8 {
        let bucket: Vec<(Vec<u8>, &[u8])> = pairs
            .iter()
            .filter(|(key, _)| key.get(level) == Some(&nibble))
            .cloned()
            .collect();
        if bucket.is_empty() {
            rlp::write_bytes(&mut payload, &[]);
        } else {
            let child = patricialize(&bucket, level + 1, out);
            payload.extend(reference(child, out));
        }
    }
    // Secured keys are all 64 nibbles long, so no key ends at a branch.
    rlp::write_bytes(&mut payload, &[]);
    list(&payload)
}

/// How a parent holds a child's encoding: in place under 32 bytes, else as its hash.
fn reference(child: Vec<u8>, out: &mut Vec<Vec<u8>>) -> Vec<u8> {
    if child.len() < 32 {
        return child;
    }
    let mut encoded = Vec::with_capacity(33);
    rlp::write_bytes(&mut encoded, &HostCrypto.keccak256(&child).0);
    out.push(child);
    encoded
}

fn list(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 9);
    rlp::write_list_header(&mut out, payload.len());
    out.extend_from_slice(payload);
    out
}

/// `nibble_list_to_compact`.
fn compact(nibbles: &[u8], is_leaf: bool) -> Vec<u8> {
    let flag = 2 * u8::from(is_leaf);
    let mut out = Vec::with_capacity(nibbles.len() / 2 + 1);
    let rest = if nibbles.len().is_multiple_of(2) {
        out.push(16 * flag);
        nibbles
    } else {
        out.push(16 * (flag + 1) + nibbles[0]);
        &nibbles[1..]
    };
    out.extend(rest.chunks(2).map(|pair| 16 * pair[0] + pair[1]));
    out
}

/// The schema crate's 0x1401 input of `values` with `witness`, and its expected output.
fn vector(
    values: &Input,
    chain_id: u64,
    witness: &Witness,
    valid: bool,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let input = schema_input(values, chain_id, witness)?;
    let root = input.new_payload_request.hash_tree_root(&Sha2Hasher);
    let bytes = input.to_schema_prefixed_ssz(ProtocolFork::BPO2);
    let output = ValidationResult {
        new_payload_request_root: B256(root),
        successful_validation: valid,
        chain_id,
        schema_id: stateless::BPO2_SCHEMA_ID,
    }
    .encode();
    Ok((bytes, output.to_vec()))
}

/// `values` as the schema crate's Electra/Fulu input, with `witness` and `chain_id`.
fn schema_input(values: &Input, chain_id: u64, witness: &Witness) -> Result<SchemaInput, String> {
    let payload = &values.payload;
    let mut extra_data = SszList::new();
    for byte in &payload.extra_data {
        extra_data
            .push(*byte)
            .map_err(|_| "extra data past 32 bytes".to_string())?;
    }
    let split = |bytes: &[u8], at: usize| {
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap_or_default())
    };
    let execution_payload = ExecutionPayloadV3 {
        parent_hash: payload.parent_hash,
        fee_recipient: payload.fee_recipient,
        state_root: payload.state_root,
        receipts_root: payload.receipts_root,
        logs_bloom: payload.logs_bloom,
        prev_randao: payload.prev_randao,
        block_number: payload.block_number,
        gas_limit: payload.gas_limit,
        gas_used: payload.gas_used,
        timestamp: payload.timestamp,
        extra_data,
        base_fee_per_gas: payload.base_fee_per_gas,
        block_hash: payload.block_hash,
        transactions: ProgressiveList::from(
            payload
                .transactions
                .iter()
                .cloned()
                .map(ProgressiveList::from)
                .collect::<Vec<ProgressiveList<u8>>>(),
        ),
        withdrawals: payload
            .withdrawals
            .iter()
            .map(|withdrawal| Withdrawal {
                index: split(withdrawal, 0),
                validator_index: split(withdrawal, 8),
                address: withdrawal[16..36].try_into().unwrap_or_default(),
                amount: split(withdrawal, 36),
            })
            .collect::<Vec<_>>()
            .into(),
        blob_gas_used: payload.blob_gas_used,
        excess_blob_gas: payload.excess_blob_gas,
    };
    let requests = &values.requests;
    let execution_requests = ExecutionRequestsElectraFulu {
        deposits: requests
            .deposits
            .iter()
            .map(|item| DepositRequest {
                pubkey: item[..48].try_into().unwrap_or([0; 48]),
                withdrawal_credentials: item[48..80].try_into().unwrap_or_default(),
                amount: split(item, 80),
                signature: item[88..184].try_into().unwrap_or([0; 96]),
                index: split(item, 184),
            })
            .collect::<Vec<_>>()
            .into(),
        withdrawals: requests
            .withdrawals
            .iter()
            .map(|item| WithdrawalRequest {
                source_address: item[..20].try_into().unwrap_or_default(),
                validator_pubkey: item[20..68].try_into().unwrap_or([0; 48]),
                amount: split(item, 68),
            })
            .collect::<Vec<_>>()
            .into(),
        consolidations: requests
            .consolidations
            .iter()
            .map(|item| ConsolidationRequest {
                source_address: item[..20].try_into().unwrap_or_default(),
                source_pubkey: item[20..68].try_into().unwrap_or([0; 48]),
                target_pubkey: item[68..116].try_into().unwrap_or([0; 48]),
            })
            .collect::<Vec<_>>()
            .into(),
    };
    let request = NewPayloadRequestElectraFulu {
        execution_payload,
        versioned_hashes: values.versioned_hashes.clone().into(),
        parent_beacon_block_root: values.parent_beacon_block_root,
        execution_requests,
    };
    let bounded = |items: &[Vec<u8>]| -> Result<Vec<SszList<u8, 1024>>, String> {
        items
            .iter()
            .map(|item| {
                SszList::try_from(item.clone())
                    .map_err(|_| format!("a {}-byte witness item", item.len()))
            })
            .collect()
    };
    let codes = witness
        .codes
        .iter()
        .map(|code| {
            SszList::<u8, 65_536>::try_from(code.clone())
                .map_err(|_| format!("a {}-byte code", code.len()))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let headers = SszList::try_from(bounded(std::slice::from_ref(&witness.genesis))?)
        .map_err(|_| "the header list".to_string())?;
    let witness = ExecutionWitness {
        state: ProgressiveList::from(bounded(&witness.state)?),
        codes: ProgressiveList::from(codes),
        headers,
    };
    Ok(SchemaInput {
        new_payload_request: NewPayloadRequest::ElectraFulu(request),
        witness,
        chain_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_paths_are_the_specs() {
        // `nibble_list_to_compact` of the spec's docstring examples.
        assert_eq!(compact(&[1, 2, 3, 4, 5], false), [0x11, 0x23, 0x45]);
        assert_eq!(
            compact(&[0, 1, 2, 3, 4, 5], false),
            [0x00, 0x01, 0x23, 0x45]
        );
        assert_eq!(
            compact(&[0, 0xf, 1, 0xc, 0xb, 8], true),
            [0x20, 0x0f, 0x1c, 0xb8]
        );
        assert_eq!(compact(&[0xf, 1, 0xc, 0xb, 8], true), [0x3f, 0x1c, 0xb8]);
    }

    #[test]
    fn the_nodes_hash_to_the_root_builders_root() {
        // Shapes with a leaf root, extensions, branches and nodes under 32 bytes, whose roots
        // the guest's sorted-key builder computes independently.
        let crypto = HostCrypto;
        for count in [1usize, 2, 3, 17, 40, 300] {
            let leaves: Vec<([u8; 32], Vec<u8>)> = (0..count)
                .map(|index| {
                    let key = crypto.keccak256(&(index as u64).to_be_bytes()).0;
                    (key, storage_leaf(&U256::from_u64(index as u64 + 1)))
                })
                .collect();
            let mut nodes = Vec::new();
            let root = trie_nodes(leaves.clone(), &mut nodes);
            let mut sorted = leaves;
            assert_eq!(Some(root), trie::root(&mut sorted, &crypto), "{count}");
            // The root node is in the witness, and every node is referenced by its hash.
            assert!(
                nodes.iter().any(|node| crypto.keccak256(node) == root),
                "{count}"
            );
        }
        let mut nodes = Vec::new();
        assert_eq!(trie_nodes(Vec::new(), &mut nodes), trie::EMPTY_TRIE_ROOT);
        assert!(nodes.is_empty());
    }

    #[test]
    fn validation_errors_map_to_their_stages() {
        assert_eq!(
            stage_of("TransactionException.INTRINSIC_GAS_TOO_LOW"),
            Ok("execution")
        );
        assert_eq!(
            stage_of("TransactionException.INTRINSIC_GAS_TOO_LOW|TransactionException.X"),
            Ok("execution")
        );
        assert_eq!(
            stage_of("BlockException.INVALID_BLOCK_HASH"),
            Ok("block-hash")
        );
        assert!(stage_of("BlockException.INCORRECT_EXCESS_BLOB_GAS").is_err());
        assert!(stage_of("TransactionException.X|BlockException.Y").is_err());
    }
}
