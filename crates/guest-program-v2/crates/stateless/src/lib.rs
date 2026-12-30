//! The guest's entry point (`stateless_guest.py:run_stateless_guest`): a schema-prefixed
//! stateless input in, the 43-byte `StatelessValidationResult` out. Every failure is a value:
//! an input that does not decode gives the sentinel, and no input reaches a panic. The schema
//! id selects Amsterdam (0x1501) or BPO2 (0x1401, eth-act's `StatelessInputElectraFulu`
//! validated under the spec's BPO2 rules) once, at entry ([`schema`]).
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod block;
pub mod execution;
pub mod header;
pub mod header_validation;
pub mod payload_check;
pub mod receipts;
pub mod requests;
pub mod schema;
pub mod stage;

/// Payload transactions decode with the EVM's decoder, the one the transaction layer runs.
pub use evm::transaction;
pub use primitives::uint;

use crypto::Crypto;
use evm::fork::{Amsterdam, Bpo2};
use evm::state::Diff;
use ssz::{OUTPUT_SIZE, SENTINEL, StatelessInput, ValidationResult};
use trie::{StateError, WitnessIndex, WitnessState};

pub use payload_check::check_payload;
pub use schema::{Presize, Schema};
pub use stage::Stage;

/// `(ProtocolFork.Amsterdam << 8) | 0x01`, big-endian in front of the SSZ body
/// (`stateless.py:STATELESS_INPUT_SCHEMA_ID`).
pub const AMSTERDAM_SCHEMA_ID: u16 = <Amsterdam as Schema>::ID;

/// eth-act's `ProtocolFork::BPO2` schema id: an Electra/Fulu input, which the spec does not
/// define, validated by the spec's BPO2 state transition over Amsterdam's witness state.
pub const BPO2_SCHEMA_ID: u16 = <Bpo2 as Schema>::ID;

pub fn run<C: Crypto>(input: &[u8], crypto: &C) -> [u8; OUTPUT_SIZE] {
    run_with_stage(input, crypto).0
}

/// [`run`], and the stage the input stopped at ([`Stage`]), for callers that want the check a
/// false input failed. The stage is a byte the ZisK guest drops; nothing is formatted or
/// allocated for it.
pub fn run_with_stage<C: Crypto>(input: &[u8], crypto: &C) -> ([u8; OUTPUT_SIZE], Stage) {
    run_with_diff(input, crypto, |_| {})
}

/// [`run_with_stage`], handing `on_diff` the block diff where the post-state root is computed
/// from it, when execution gets that far, for callers that want the block diff.
pub fn run_with_diff<C: Crypto>(
    input: &[u8],
    crypto: &C,
    on_diff: impl FnOnce(&Diff<'_>),
) -> ([u8; OUTPUT_SIZE], Stage) {
    let Some((schema_id, body)) = input.split_first_chunk::<2>() else {
        return (SENTINEL, Stage::Decode);
    };
    match u16::from_be_bytes(*schema_id) {
        AMSTERDAM_SCHEMA_ID => run_schema::<Amsterdam, C>(body, crypto, on_diff),
        BPO2_SCHEMA_ID => run_schema::<Bpo2, C>(body, crypto, on_diff),
        _ => (SENTINEL, Stage::Decode),
    }
}

fn run_schema<S: Schema, C: Crypto>(
    body: &[u8],
    crypto: &C,
    on_diff: impl FnOnce(&Diff<'_>),
) -> ([u8; OUTPUT_SIZE], Stage) {
    let Ok(stateless_input) = ssz::decode_stateless_input_as(body, S::PAYLOAD) else {
        return (SENTINEL, Stage::Decode);
    };
    let root = ssz::new_payload_request_root(&stateless_input.new_payload_request, crypto);
    let (successful_validation, stage) = match validate::<S, C>(&stateless_input, crypto, on_diff) {
        Ok(()) => (true, Stage::Bal),
        Err(stage) => (false, stage),
    };
    let output = ValidationResult {
        new_payload_request_root: root,
        successful_validation,
        chain_id: stateless_input.chain_id,
        schema_id: S::ID,
    }
    .encode();
    (output, stage)
}

/// `verify_stateless_new_payload`'s inner `try`, in the spec's order, so a false input stops
/// at the check the spec stops at.
fn validate<S: Schema, C: Crypto>(
    input: &StatelessInput<'_>,
    crypto: &C,
    on_diff: impl FnOnce(&Diff<'_>),
) -> Result<(), Stage> {
    let chain = header::validate_headers(&input.witness.headers, crypto).ok_or(Stage::Headers)?;
    let request = &input.new_payload_request;
    let payload = &request.execution_payload;

    if block::has_empty_transaction(&payload.transactions) {
        return Err(Stage::EmptyTransaction);
    }
    let requests_hash = block::requests_hash(&request.execution_requests, crypto);
    let header_rlp =
        block::rebuild_header_with(request, &requests_hash, crypto).ok_or(Stage::BlockHash)?;
    if crypto.keccak256(&header_rlp) != payload.block_hash {
        return Err(Stage::BlockHash);
    }
    if !block::transactions_match_versioned_hashes(&payload.transactions, &request.versioned_hashes)
    {
        return Err(Stage::VersionedHashes);
    }

    // fork.py:execute_block (bpo2: state_transition), whose header checks are the same.
    if !block::block_fits(header_rlp.len(), payload) {
        return Err(Stage::BlockSize);
    }
    let parent = header_validation::Parent::of(&chain.parent).ok_or(Stage::HeaderValidation)?;
    if !header_validation::validate_header::<S>(&parent, payload) {
        return Err(Stage::HeaderValidation);
    }
    if chain.parent_hash() != Some(&payload.parent_hash) {
        return Err(Stage::ParentHash);
    }
    // A block built from a payload has no ommers (`fork.py:execute_block`).

    // The spec builds both witness databases before anything else, but no input can fail
    // there, so they are built only for inputs that get this far. The state trie is decoded
    // where the spec's first account read does it: in the first system call, before anything
    // else can fail.
    let presize = S::presize(payload);
    let index = WitnessIndex::build_within(
        input.witness.state.iter(),
        input.witness.codes.iter(),
        presize.witness,
        crypto,
    );
    let mut pre_state = WitnessState::with_capacity(
        index,
        chain.parent.state_root,
        presize.accounts,
        presize.slots,
    );
    pre_state.decode_state_trie().map_err(|error| match error {
        StateError::MissingStateRoot => Stage::StateRootLookup,
        _ => Stage::TrieDecode,
    })?;
    S::execute(
        input,
        &chain.block_hashes,
        pre_state,
        presize,
        &requests_hash,
        crypto,
        on_diff,
    )
}
