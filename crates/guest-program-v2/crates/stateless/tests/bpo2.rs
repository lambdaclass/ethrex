//! Schema 0x1401 (BPO2, eth-act's `StatelessInputElectraFulu`) through `stateless::run`: the schema
//! id picks the body's shape, a body of the other shape is the sentinel, and a BPO2 input runs
//! Amsterdam's stateless procedure (header chain, block hash over BPO2's 21-field header, versioned
//! hashes, header validation, witness) up to execution, with `01 14` in its output.

mod common;

use common::*;
use crypto::{Crypto, HostCrypto};
use primitives::{hex, rlp};
use ssz::encode::Input;
use ssz::{PayloadFork, SENTINEL};
use stateless::Stage;

fn bpo2(values: &Input) -> Vec<u8> {
    [&[0x14, 0x01][..], &values.body()].concat()
}

fn run(input: &[u8]) -> ([u8; 43], Stage) {
    stateless::run_with_stage(input, &HostCrypto)
}

/// Sets the block hash to the hash of the header the payload implies.
fn seal(values: &mut Input) {
    let body = values.body();
    let decoded = ssz::decode_stateless_input_as(&body, PayloadFork::ElectraFulu).unwrap();
    let header = stateless::block::rebuild_header(&decoded.new_payload_request, &HostCrypto)
        .expect("the payload implies a header");
    values.payload.block_hash = HostCrypto.keccak256(&header).0;
}

/// A 0x1401 input whose payload follows the last of `headers` and passes every check before
/// execution. The parent's state is empty, so its state trie decodes without a witness node.
fn passing(mut headers: Vec<TestHeader>) -> Input {
    if let Some(parent) = headers.last_mut() {
        parent.fields[STATE_ROOT] = trie::EMPTY_TRIE_ROOT.0.to_vec();
    }
    let headers = chain(headers);
    let mut values = Input::empty(PayloadFork::ElectraFulu);
    values.payload.parent_hash = HostCrypto.keccak256(headers.last().unwrap()).0;
    values.payload.block_number = 100;
    values.payload.gas_limit = 30_000_000;
    values.payload.gas_used = 21_000;
    values.payload.timestamp = 1012;
    values.payload.base_fee_per_gas = uint256_le(7);
    values.headers = headers;
    values.chain_id = 1;
    seal(&mut values);
    values
}

fn passing_input() -> Input {
    passing(vec![TestHeader::bpo5(), TestHeader::bpo5()])
}

#[test]
fn amsterdam_body_under_0x1401_and_bpo2_body_under_0x1501_are_the_sentinel() {
    // Each body runs to execution under its own schema id.
    let amsterdam = common::passing_input();
    assert_eq!(common::run(&amsterdam).1, Stage::Execution);
    let values = passing_input();
    assert_eq!(run(&bpo2(&values)).1, Stage::Execution);

    let amsterdam_body = amsterdam.body();
    let swapped = [&[0x14, 0x01][..], &amsterdam_body].concat();
    assert_eq!(run(&swapped), (SENTINEL, Stage::Decode));
    let bpo2_body = values.body();
    let swapped = [&[0x15, 0x01][..], &bpo2_body].concat();
    assert_eq!(run(&swapped), (SENTINEL, Stage::Decode));
    // Neither revision nor byte order is lenient for BPO2 either.
    for schema in [[0x14, 0x00], [0x14, 0x02], [0x01, 0x14], [0x13, 0x01]] {
        let input = [&schema[..], &bpo2_body].concat();
        assert_eq!(run(&input), (SENTINEL, Stage::Decode), "{schema:?}");
    }
}

#[test]
fn a_bpo2_input_echoes_its_root_chain_id_and_schema_id() {
    let mut values = passing_input();
    values.chain_id = 0x0102_0304_0506_0708;
    seal(&mut values);
    let input = bpo2(&values);
    let (output, stage) = run(&input);
    let decoded = ssz::decode_stateless_input_as(&input[2..], PayloadFork::ElectraFulu).unwrap();
    let root = ssz::new_payload_request_root(&decoded.new_payload_request, &HostCrypto);
    assert_eq!(output[..32], root.0);
    // BPO2's execution rules are not in place, so no block is valid yet; the stage says how
    // far the shared procedure got.
    assert_eq!(output[32], 0);
    assert_eq!(stage, Stage::Execution);
    assert_eq!(output[33..41], 0x0102_0304_0506_0708u64.to_le_bytes());
    assert_eq!(output[41..], [0x01, 0x14]);
    // An Amsterdam parent is a witness header too (`stateless.py:_decode_header`).
    let amsterdam_parent = passing(vec![TestHeader::bpo5(), TestHeader::amsterdam()]);
    assert_eq!(run(&bpo2(&amsterdam_parent)).1, Stage::Execution);
}

#[test]
fn bpo2_inputs_stop_where_the_shared_procedure_stops() {
    let with = |change: &dyn Fn(&mut Input), reseal: bool| {
        let mut values = passing_input();
        change(&mut values);
        if reseal {
            seal(&mut values);
        }
        let (output, stage) = run(&bpo2(&values));
        assert_eq!(output[32], 0);
        assert_eq!(output[41..], [0x01, 0x14]);
        stage
    };
    assert_eq!(with(&|values| values.headers.clear(), true), Stage::Headers);
    assert_eq!(
        with(&|values| values.headers[0][0] = 0xc0, true),
        Stage::Headers
    );
    assert_eq!(
        with(
            &|values| values.payload.transactions = vec![Vec::new()],
            false
        ),
        Stage::EmptyTransaction
    );
    // Any payload field the header commits to, without a new block hash.
    assert_eq!(
        with(&|values| values.payload.gas_used = 21_001, false),
        Stage::BlockHash
    );
    assert_eq!(
        with(
            &|values| values.requests.consolidations = vec![[1; 116]],
            false
        ),
        Stage::BlockHash
    );
    assert_eq!(
        with(&|values| values.versioned_hashes = vec![[1; 32]], true),
        Stage::VersionedHashes
    );
    assert_eq!(
        with(&|values| values.payload.excess_blob_gas = 1, true),
        Stage::HeaderValidation
    );
    assert_eq!(
        with(&|values| values.payload.gas_limit = 30_029_296, true),
        Stage::HeaderValidation
    );
    assert_eq!(
        with(&|values| values.payload.timestamp = 1000, true),
        Stage::HeaderValidation
    );
    assert_eq!(
        with(&|values| values.payload.parent_hash = [9; 32], true),
        Stage::ParentHash
    );
    // A parent whose state root has no node in the witness.
    let mut missing_root = TestHeader::bpo5();
    missing_root.fields[STATE_ROOT] = vec![0x5a; 32];
    let headers = chain(vec![TestHeader::bpo5(), missing_root]);
    assert_eq!(
        with(
            &|values| {
                values.payload.parent_hash = HostCrypto.keccak256(headers.last().unwrap()).0;
                values.headers = headers.clone();
            },
            true
        ),
        Stage::StateRootLookup
    );
}

fn pattern(seed: usize, size: usize) -> Vec<u8> {
    (0..size).map(|k| ((seed + k) % 256) as u8).collect()
}

/// A payload with every list in use: three transactions (one legacy), two withdrawals, and a
/// deposit, a withdrawal request and two consolidations.
fn spec_payload() -> Input {
    let mut values = Input::empty(PayloadFork::ElectraFulu);
    let payload = &mut values.payload;
    payload.parent_hash = [0x11; 32];
    payload.fee_recipient = [0x22; 20];
    payload.state_root = [0x33; 32];
    payload.receipts_root = [0x44; 32];
    payload.logs_bloom = [0x55; 256];
    payload.prev_randao = [0x66; 32];
    payload.block_number = 100;
    payload.gas_limit = 30_000_000;
    payload.gas_used = 21_000;
    payload.timestamp = 1012;
    payload.extra_data = b"bpo2".to_vec();
    payload.base_fee_per_gas = uint256_le(7);
    payload.transactions = vec![
        hex::decode("cb010a8252088005801b0102").unwrap(),
        [vec![2], pattern(0x40, 120)].concat(),
        [vec![1], pattern(0x90, 30)].concat(),
    ];
    let withdrawal = |index: u64, validator: u64, address: u8, amount: u64| -> [u8; 44] {
        [
            index.to_le_bytes().to_vec(),
            validator.to_le_bytes().to_vec(),
            vec![address; 20],
            amount.to_le_bytes().to_vec(),
        ]
        .concat()
        .try_into()
        .unwrap()
    };
    payload.withdrawals = vec![withdrawal(0, 5, 0xaa, 1), withdrawal(1, 300, 0xbb, 1 << 40)];
    payload.blob_gas_used = 0x20000;
    payload.excess_blob_gas = 0x40000;
    values.parent_beacon_block_root = [0x88; 32];
    values.requests.deposits = vec![pattern(0, 192).try_into().unwrap()];
    values.requests.withdrawals = vec![pattern(16, 76).try_into().unwrap()];
    values.requests.consolidations = vec![
        pattern(32, 116).try_into().unwrap(),
        pattern(33, 116).try_into().unwrap(),
    ];
    values
}

#[test]
fn the_rebuilt_header_is_the_specs_bpo2_header() {
    let values = spec_payload();
    let body = values.body();
    let decoded = ssz::decode_stateless_input_as(&body, PayloadFork::ElectraFulu).unwrap();
    let header =
        stateless::block::rebuild_header(&decoded.new_payload_request, &HostCrypto).unwrap();
    // keccak256(rlp(bpo2.blocks.Header)) of this payload, computed with execution-specs.
    assert_eq!(
        hex::encode(&HostCrypto.keccak256(&header).0),
        "947932b72255c0a0999837dfa351869cf5bead93ad320882ded873574815382d"
    );
    let mut fields = rlp::Decoder::new(&header).list().unwrap();
    let mut count = 0;
    while !fields.is_empty() {
        fields.skip().unwrap();
        count += 1;
    }
    assert_eq!(count, 21);
}

#[test]
fn no_panic_on_truncated_or_corrupted_bpo2_inputs() {
    let input = bpo2(&passing_input());
    let check = |mutated: &[u8]| {
        let output = stateless::run(mutated, &HostCrypto);
        if output != SENTINEL {
            assert_eq!(output[32], 0);
            assert_eq!(output[41..], [0x01, 0x14]);
        }
    };
    for length in 0..=input.len() {
        check(&input[..length]);
    }
    for position in 0..input.len() {
        for flip in [0x01, 0x80, 0xff] {
            let mut mutated = input.clone();
            mutated[position] ^= flip;
            check(&mutated);
        }
    }
}
