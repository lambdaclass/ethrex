//! The precompiles (`evm::precompiles`) against the spec, and through whole transactions.
//!
//! `tests/data/precompiles.tsv` holds the spec's own result for each input, from the precompile
//! functions of execution-specs at tests-zkevm@v21.0.7 (`vm/precompiled_contracts/`): the
//! output or the exception, and the gas charged before either. Every vector must give the
//! same with ample gas, the same again with exactly the gas charged, and an out-of-gas halt with
//! one gas less; the last two pin where each length or encoding check falls against the charge,
//! which decides the exception a frame reports.
//!
//! The transaction tests cover what the frame stack adds (`vm/interpreter.py:process_call`): a
//! precompile's output becomes the return data, its halt consumes the forwarded gas and undoes
//! the value sent with the call, it runs under DELEGATECALL and as a transaction's target, and a
//! delegation to it runs nothing.

mod common;

use common::Source;
use crypto::HostCrypto;
use evm::interpreter::Exception;
use evm::logs::TRANSFER_TOPIC;
use evm::precompiles::{self, OUTPUT_MAX, Output, Precompile};
use primitives::{Address, U256, hex};

const VECTORS: &str = include_str!("data/precompiles.tsv");

struct Vector<'a> {
    name: &'a str,
    precompile: Precompile,
    input: Vec<u8>,
    charged: u64,
    expected: Result<Vec<u8>, Exception>,
}

fn exception(name: &str) -> Exception {
    match name {
        "OutOfGasError" => Exception::OutOfGas,
        "InvalidParameter" => Exception::InvalidParameter,
        "KZGProofError" => Exception::KzgProofError,
        "ExceptionalHalt" => Exception::ExceptionalHalt,
        other => panic!("no exception named {other}"),
    }
}

fn vectors() -> Vec<Vector<'static>> {
    VECTORS
        .lines()
        .map(|line| {
            let [name, address, input, charged, result] = line.split('\t').collect::<Vec<_>>()[..]
            else {
                panic!("malformed vector line {line}");
            };
            let address = u16::from_str_radix(address, 16).expect("address");
            let precompile = Precompile::ALL
                .into_iter()
                .find(|precompile| precompile.address() == address)
                .expect("a precompile");
            Vector {
                name,
                precompile,
                input: hex::decode(input).expect("input"),
                charged: charged.parse().expect("gas"),
                expected: match result.strip_prefix('!') {
                    Some(name) => Err(exception(name)),
                    None => Ok(hex::decode(result).expect("output")),
                },
            }
        })
        .collect()
}

/// The precompile's result and the gas it left out of `gas`.
fn run(precompile: Precompile, input: &[u8], gas: u64) -> (Result<Vec<u8>, Exception>, u64) {
    let mut gas_left = gas;
    let mut output = [0u8; OUTPUT_MAX];
    let result =
        precompiles::run(precompile, input, &mut gas_left, &HostCrypto, &mut output).map(|kind| {
            match kind {
                Output::Input => input.to_vec(),
                Output::Buffer(len) => output[..len].to_vec(),
            }
        });
    (result, gas_left)
}

#[test]
fn every_vector_gives_the_spec_result_and_charge() {
    let vectors = vectors();
    assert!(vectors.len() > 1000, "{} vectors", vectors.len());
    let mut failures = Vec::new();
    for vector in &vectors {
        let ample = 1u64 << 62;
        let (result, left) = run(vector.precompile, &vector.input, ample);
        if result != vector.expected || ample - left != vector.charged {
            failures.push(format!(
                "{}: got {result:?} charging {}, want {:?} charging {}",
                vector.name,
                ample - left,
                vector.expected,
                vector.charged
            ));
            continue;
        }
        let (exact, left) = run(vector.precompile, &vector.input, vector.charged);
        if exact != vector.expected || left != 0 {
            failures.push(format!(
                "{}: with exactly {} gas got {exact:?}, {left} left",
                vector.name, vector.charged
            ));
        }
        if vector.charged > 0 {
            let (short, left) = run(vector.precompile, &vector.input, vector.charged - 1);
            if short != Err(Exception::OutOfGas) || left != vector.charged - 1 {
                failures.push(format!(
                    "{}: one gas short got {short:?}, {left} left",
                    vector.name
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} vectors differ from the spec:\n{}",
        failures.len(),
        vectors.len(),
        failures.join("\n")
    );
}

#[test]
fn the_vectors_reach_every_precompile_and_every_failure_kind() {
    let vectors = vectors();
    for precompile in Precompile::ALL {
        let of: Vec<&Vector> = vectors
            .iter()
            .filter(|vector| vector.precompile == precompile)
            .collect();
        assert!(
            of.iter().filter(|vector| vector.expected.is_ok()).count() >= 5,
            "{precompile:?}"
        );
    }
    // Length checks come before the charge and encoding checks after it; BN254 halts only after
    // its charge, MODEXP's length limit only before.
    let raised = |kind: Exception, charged: bool| {
        vectors
            .iter()
            .any(|vector| vector.expected == Err(kind) && (vector.charged > 0) == charged)
    };
    for kind in [Exception::InvalidParameter, Exception::KzgProofError] {
        assert!(raised(kind, false) && raised(kind, true), "{kind:?}");
    }
    assert!(raised(Exception::OutOfGas, true));
    assert!(raised(Exception::ExceptionalHalt, false));
}

const CALLER: Address = Address([0xa0; 20]);

fn word(value: u64) -> U256 {
    U256::from_u64(value)
}

fn precompile_address(precompile: Precompile) -> Address {
    let mut address = [0u8; 20];
    address[18..].copy_from_slice(&precompile.address().to_be_bytes());
    Address(address)
}

/// Copies its call data to memory, sends it with `op` to `to` with all its gas (and `value` for
/// CALL and CALLCODE), and returns the call's success word followed by the return data.
fn forwarding_code(op: u8, to: &Address, value: u8) -> Vec<u8> {
    let mut code = vec![0x36, 0x5f, 0x5f, 0x37, 0x5f, 0x5f, 0x36, 0x5f];
    if matches!(op, 0xf1 | 0xf2) {
        code.extend([0x60, value]);
    }
    code.push(0x73);
    code.extend_from_slice(&to.0);
    code.extend([0x5a, op]);
    // MSTORE(0, success); RETURNDATACOPY(32, 0, RETURNDATASIZE); RETURN(0, 32 + RETURNDATASIZE).
    code.extend([0x5f, 0x52, 0x3d, 0x5f, 0x60, 0x20, 0x3e]);
    code.extend([0x3d, 0x60, 0x20, 0x01, 0x5f, 0xf3]);
    code
}

/// The forwarding code's output: whether the call succeeded and its return data.
fn forwarded(output: &[u8]) -> (bool, Vec<u8>) {
    let (flag, data) = output.split_at(32);
    assert_eq!(flag[..31], [0; 31]);
    (flag[31] == 1, data.to_vec())
}

#[test]
fn a_precompiles_output_is_the_callers_return_data() {
    let input: Vec<u8> = (1..=100).collect();
    for op in [0xf1, 0xf2, 0xf4, 0xfa] {
        let mut source = Source::default();
        source.account(
            CALLER,
            word(0),
            &forwarding_code(op, &precompile_address(Precompile::Identity), 0),
        );
        let run = common::run(source, Some(&CALLER), 200_000, 0, &input);
        assert!(run.executed.unwrap().succeeded, "{op:#x}");
        assert_eq!(forwarded(run.pool.last_output()), (true, input.clone()));
    }
    let mut source = Source::default();
    source.account(
        CALLER,
        word(0),
        &forwarding_code(0xfa, &precompile_address(Precompile::Sha256), 0),
    );
    let run = common::run(source, Some(&CALLER), 200_000, 0, b"abc");
    let (succeeded, hash) = forwarded(run.pool.last_output());
    assert!(succeeded);
    assert_eq!(
        hex::encode(&hash),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn value_sent_to_a_precompile_moves_unless_it_halts() {
    // IDENTITY succeeds: the five wei stay with it and the transfer is logged. Sending value to
    // the absent account costs the new account's state gas.
    let identity = precompile_address(Precompile::Identity);
    let mut source = Source::default();
    source.account(CALLER, word(10), &forwarding_code(0xf1, &identity, 5));
    let mut run = common::run(source, Some(&CALLER), 1_000_000, 0, b"xy");
    assert!(run.executed.unwrap().succeeded);
    assert_eq!(forwarded(run.pool.last_output()), (true, b"xy".to_vec()));
    assert_eq!(run.account(identity).unwrap().balance, word(5));
    assert_eq!(run.logs.len(), 1);
    assert_eq!(run.logs.iter().next().unwrap().topics[0], TRANSFER_TOPIC);

    // BLAKE2F halts on a short input: the call fails, the wei come back, no log is left.
    let blake2f = precompile_address(Precompile::Blake2f);
    let mut source = Source::default();
    source.account(CALLER, word(10), &forwarding_code(0xf1, &blake2f, 5));
    let mut run = common::run(source, Some(&CALLER), 1_000_000, 0, &[1; 10]);
    assert!(run.executed.unwrap().succeeded);
    assert_eq!(forwarded(run.pool.last_output()), (false, Vec::new()));
    assert!(run.account(blake2f).is_none());
    assert_eq!(run.account(CALLER).unwrap().balance, word(10));
    assert!(run.logs.is_empty());
}

#[test]
fn a_halting_precompile_consumes_the_gas_it_was_forwarded() {
    // One STATICCALL to BN254 ADD with a valid point and one with a point off the curve: the
    // failing one spends the 63/64 of the caller's gas it was given, the other only its 150.
    let add = precompile_address(Precompile::Bn254Add);
    let used = |input: &[u8]| {
        let mut source = Source::default();
        source.account(CALLER, word(0), &forwarding_code(0xfa, &add, 0));
        let run = common::run(source, Some(&CALLER), 1_000_000, 0, input);
        let executed = run.executed.unwrap();
        (forwarded(run.pool.last_output()).0, executed.gas_used)
    };
    let mut valid = vec![0u8; 128];
    valid[31] = 1;
    valid[63] = 2;
    let mut invalid = valid.clone();
    invalid[63] = 3;
    let (ok, low) = used(&valid);
    let (failed, high) = used(&invalid);
    assert!(ok && !failed);
    // The output copy (64 bytes, 6 gas) is the only other difference.
    assert!(high - low > 900_000, "{low} {high}");
}

/// Runs a transaction with `data` straight to `precompile`: how it ended and the gas it used.
fn top_level(precompile: Precompile, data: &[u8], gas: u64) -> (bool, Option<Exception>, u64) {
    let run = common::run(
        Source::default(),
        Some(&precompile_address(precompile)),
        gas,
        0,
        data,
    );
    let executed = run.executed.unwrap();
    (executed.succeeded, executed.exception, executed.gas_used)
}

#[test]
fn a_transaction_to_a_precompile_pays_its_gas_to_the_unit() {
    let mut point = vec![0u8; 96];
    point[31] = 1;
    point[63] = 2;
    point[95] = 3;
    let (succeeded, exception, used) = top_level(Precompile::Bn254Mul, &point, 100_000);
    assert!(succeeded && exception.is_none());
    assert_eq!(
        top_level(Precompile::Bn254Mul, &point, used),
        (true, None, used)
    );
    assert_eq!(
        top_level(Precompile::Bn254Mul, &point, used - 1),
        (false, Some(Exception::OutOfGas), used - 1)
    );
}

#[test]
fn a_transaction_to_a_precompile_reports_the_spec_exception() {
    for (precompile, data, kind) in [
        (
            Precompile::PointEvaluation,
            vec![0u8; 191],
            Exception::KzgProofError,
        ),
        (
            Precompile::Blake2f,
            vec![0u8; 212],
            Exception::InvalidParameter,
        ),
        (
            Precompile::Bls12G1Add,
            vec![0u8; 255],
            Exception::InvalidParameter,
        ),
        (
            Precompile::Bn254Pairing,
            vec![0u8; 191],
            Exception::OutOfGas,
        ),
        (
            Precompile::Modexp,
            {
                let mut lengths = vec![0u8; 96];
                lengths[30] = 4;
                lengths[31] = 1;
                lengths
            },
            Exception::ExceptionalHalt,
        ),
    ] {
        assert_eq!(
            top_level(precompile, &data, 1_000_000),
            (false, Some(kind), 1_000_000),
            "{precompile:?}"
        );
    }
    // A soft failure succeeds: ECRECOVER with v = 0.
    let (succeeded, exception, used) = top_level(Precompile::Ecrecover, &[0u8; 128], 100_000);
    assert!(succeeded && exception.is_none() && used < 100_000);
}

#[test]
fn a_delegation_to_a_precompile_runs_nothing() {
    // An account delegated to IDENTITY returns no data, as an account without code would.
    let delegated = Address([0xd0; 20]);
    let mut designator = vec![0xef, 0x01, 0x00];
    designator.extend_from_slice(&precompile_address(Precompile::Identity).0);
    let mut source = Source::default();
    source
        .account(CALLER, word(0), &forwarding_code(0xf1, &delegated, 0))
        .account(delegated, word(0), &designator);
    let run = common::run(source, Some(&CALLER), 200_000, 0, b"echo");
    assert_eq!(forwarded(run.pool.last_output()), (true, Vec::new()));
}
