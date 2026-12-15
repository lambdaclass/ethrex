//! `conformance payloadtest`: engine payloads in the layout `read_payload` gives, each encoded with
//! the ssz crate's encoder as a 0x1401 `NewPayloadRequest` in a schema-prefixed input with an empty
//! witness, run through `stateless::check_payload` (the guest's decoder and its 21-field BPO2
//! header rebuild, the `payload-test` ZisK build's code), and judged by whether the rebuilt header
//! hashes to the payload's `block_hash` exactly when the spec's BPO2 rebuild does (the `.out`
//! byte).
//!
//!   conformance payloadtest --set <name> | --inputs <dir> [--min-tests N]
//!                           [--expect-match M --expect-mismatch K]
//!
//! Prints `PASS <name>` or `FAIL <name> <reason>` per `<name>.bin`, in name order, then
//! `summary passed= failed= total=` and `verdicts match= mismatch=`, the counts of `.out`
//! bytes 1 and 0. Exits 1 when a payload fails, when fewer than N ran, or when the `.out` bytes
//! are not exactly M ones and K zeros; 2 on bad arguments or an unreadable input directory.
//! Only the directory's own `.bin` files are payloads; nothing below it is read.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crypto::HostCrypto;
use ssz::PayloadFork;
use ssz::encode::Input;
use stateless::payload_check::{CHECK_SIZE, NOT_DECODED};

/// The chain id of the wrapped inputs: the payloads carry none, and neither the root nor the
/// header reads it.
const CHAIN_ID: u64 = 1;

#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub inputs: PathBuf,
    pub min_tests: usize,
    pub expect_match: Option<usize>,
    pub expect_mismatch: Option<usize>,
}

pub fn parse(
    mut args: impl Iterator<Item = String>,
    sets: Option<&Path>,
) -> Result<Options, String> {
    let mut inputs = None;
    let mut min_tests = 0;
    let mut expect_match = None;
    let mut expect_mismatch = None;
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--inputs" | "--set" => {
                if inputs.is_some() {
                    return Err("give one of --inputs and --set, once".to_string());
                }
                inputs = Some(crate::input_dir(&flag, &value()?, sets)?);
            }
            "--min-tests" => min_tests = crate::number(&flag, &value()?)?,
            "--expect-match" => expect_match = Some(crate::number(&flag, &value()?)?),
            "--expect-mismatch" => expect_mismatch = Some(crate::number(&flag, &value()?)?),
            _ => return Err(format!("unknown payloadtest argument {flag}")),
        }
    }
    if expect_match.is_some() != expect_mismatch.is_some() {
        return Err("give --expect-match and --expect-mismatch together".to_string());
    }
    Ok(Options {
        inputs: inputs.ok_or("payloadtest needs --set or --inputs")?,
        min_tests,
        expect_match,
        expect_mismatch,
    })
}

/// The `.bin` names of `dir`, sorted, without the extension.
pub fn payload_names(dir: &Path) -> Result<Vec<String>, String> {
    let entries = std::fs::read_dir(dir)
        .map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let file_name = entry.file_name().into_string().ok()?;
            Some(file_name.strip_suffix(".bin")?.to_string())
        })
        .collect();
    names.sort();
    Ok(names)
}

/// Whether the run passed.
pub fn run(options: &Options) -> Result<bool, String> {
    let names = payload_names(&options.inputs)?;
    let crypto = HostCrypto;
    let mut out = BufWriter::new(std::io::stdout().lock());
    let (mut passed, mut failed) = (0usize, 0usize);
    let (mut matches, mut mismatches) = (0usize, 0usize);
    for name in &names {
        let expected = std::fs::read(options.inputs.join(format!("{name}.out"))).ok();
        match expected.as_deref() {
            Some([1]) => matches += 1,
            Some([0]) => mismatches += 1,
            _ => {}
        }
        let verdict = std::fs::read(options.inputs.join(format!("{name}.bin")))
            .map_err(|error| format!("cannot read the payload: {error}"))
            .and_then(|bytes| read_payload(&bytes))
            .and_then(|values| {
                let input = bpo2_input(&values);
                std::panic::catch_unwind(|| stateless::check_payload(&input, &crypto))
                    .map_err(|_| "the guest panicked".to_string())
            })
            .and_then(|check| verdict(&check, expected.as_deref()));
        let written = match verdict {
            Ok(()) => {
                passed += 1;
                writeln!(out, "PASS {name}")
            }
            Err(reason) => {
                failed += 1;
                writeln!(out, "FAIL {name} {reason}")
            }
        };
        written.map_err(|error| format!("cannot write to stdout: {error}"))?;
    }
    let total = passed + failed;
    writeln!(out, "summary passed={passed} failed={failed} total={total}")
        .and_then(|()| writeln!(out, "verdicts match={matches} mismatch={mismatches}"))
        .and_then(|()| out.flush())
        .map_err(|error| format!("cannot write to stdout: {error}"))?;

    let mut ok = failed == 0;
    if total < options.min_tests {
        eprintln!(
            "conformance: {total} payloads ran, --min-tests {}",
            options.min_tests
        );
        ok = false;
    }
    if let (Some(want_match), Some(want_mismatch)) = (options.expect_match, options.expect_mismatch)
        && (matches, mismatches) != (want_match, want_mismatch)
    {
        eprintln!(
            "conformance: {matches} payloads expect a match and {mismatches} a mismatch, \
             --expect-match {want_match} --expect-mismatch {want_mismatch}"
        );
        ok = false;
    }
    Ok(ok)
}

/// A payload passes when the guest decoded it and its block-hash verdict equals the `.out`
/// byte.
pub fn verdict(check: &[u8; CHECK_SIZE], expected: Option<&[u8]>) -> Result<(), String> {
    let expected = match expected {
        Some([byte @ (0 | 1)]) => *byte,
        Some(other) => return Err(format!("the .out is not one 0 or 1 byte: {other:?}")),
        None => return Err("no .out file".to_string()),
    };
    match check[CHECK_SIZE - 1] {
        NOT_DECODED => Err("the 0x1401 input did not decode".to_string()),
        got if got == expected => Ok(()),
        got => Err(format!(
            "the rebuilt header {} the block hash, the spec's {}",
            if got == 1 { "matches" } else { "misses" },
            if expected == 1 { "matches" } else { "misses" },
        )),
    }
}

/// The schema-prefixed 0x1401 input that carries `values`.
pub fn bpo2_input(values: &Input) -> Vec<u8> {
    [&stateless::BPO2_SCHEMA_ID.to_be_bytes()[..], &values.body()].concat()
}

/// Reads one payload into an Electra/Fulu input with an empty witness, putting each engine
/// request's items in the list of its type. The layout, integers little-endian:
///
/// ```text
/// header (8): "bpay", version 1, three zero bytes
/// parent_hash (32), fee_recipient (20), state_root (32), receipts_root (32), logs_bloom (256),
/// prev_randao (32), block_number (u64), gas_limit (u64), gas_used (u64), timestamp (u64),
/// base_fee_per_gas (32, little-endian), block_hash (32), blob_gas_used (u64),
/// excess_blob_gas (u64), parent_beacon_block_root (32)
/// then each a u32 count and its items:
///   extra_data: its bytes
///   transactions: each a u32 length and the raw transaction
///   withdrawals: each 44 bytes in SSZ order (index, validator index, address, amount in Gwei)
///   versioned hashes: 32 bytes each
///   requests: each a u32 length, its type byte and its items, types ascending
/// ```
///
/// Its `.out` is one byte: 1 when the spec's BPO2 header built from the payload hashes to its
/// `block_hash`, else 0.
pub fn read_payload(bytes: &[u8]) -> Result<Input, String> {
    let mut reader = Reader { bytes };
    if reader.take(8)? != b"bpay\x01\x00\x00\x00" {
        return Err("not a version 1 payload".to_string());
    }
    let mut input = Input::empty(PayloadFork::ElectraFulu);
    input.chain_id = CHAIN_ID;
    let payload = &mut input.payload;
    payload.parent_hash = reader.array()?;
    payload.fee_recipient = reader.array()?;
    payload.state_root = reader.array()?;
    payload.receipts_root = reader.array()?;
    payload.logs_bloom = reader.array()?;
    payload.prev_randao = reader.array()?;
    payload.block_number = reader.u64()?;
    payload.gas_limit = reader.u64()?;
    payload.gas_used = reader.u64()?;
    payload.timestamp = reader.u64()?;
    payload.base_fee_per_gas = reader.array()?;
    payload.block_hash = reader.array()?;
    payload.blob_gas_used = reader.u64()?;
    payload.excess_blob_gas = reader.u64()?;
    input.parent_beacon_block_root = reader.array()?;
    let extra_data_len = reader.count()?;
    input.payload.extra_data = reader.take(extra_data_len)?.to_vec();
    for _ in 0..reader.count()? {
        let len = reader.count()?;
        input.payload.transactions.push(reader.take(len)?.to_vec());
    }
    for _ in 0..reader.count()? {
        input.payload.withdrawals.push(reader.array()?);
    }
    for _ in 0..reader.count()? {
        input.versioned_hashes.push(reader.array()?);
    }
    let mut previous_type = None;
    for _ in 0..reader.count()? {
        let len = reader.count()?;
        let request = reader.take(len)?;
        let Some((&request_type, items)) = request.split_first() else {
            return Err("an empty request".to_string());
        };
        if previous_type.is_some_and(|previous| request_type <= previous) || items.is_empty() {
            return Err(format!(
                "request type {request_type:#04x} out of order or with no items"
            ));
        }
        previous_type = Some(request_type);
        let requests = &mut input.requests;
        match request_type {
            0x00 => split_items(items, &mut requests.deposits)?,
            0x01 => split_items(items, &mut requests.withdrawals)?,
            0x02 => split_items(items, &mut requests.consolidations)?,
            other => return Err(format!("request type {other:#04x} has no 0x1401 list")),
        }
    }
    if !reader.bytes.is_empty() {
        return Err(format!("{} bytes after the payload", reader.bytes.len()));
    }
    Ok(input)
}

/// `items` as whole requests of `N` bytes each.
fn split_items<const N: usize>(items: &[u8], list: &mut Vec<[u8; N]>) -> Result<(), String> {
    let (whole, rest) = items.as_chunks::<N>();
    if !rest.is_empty() {
        return Err(format!(
            "{} request bytes are not whole {N}-byte requests",
            items.len()
        ));
    }
    list.extend_from_slice(whole);
    Ok(())
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let (taken, rest) = self
            .bytes
            .split_at_checked(len)
            .ok_or("the payload ends early")?;
        self.bytes = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let bytes = self.take(N)?;
        bytes
            .try_into()
            .map_err(|_| "the payload ends early".to_string())
    }

    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn count(&mut self) -> Result<usize, String> {
        Ok(u32::from_le_bytes(self.array()?) as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssz::decode::{CONSOLIDATION_REQUEST_SIZE, DEPOSIT_REQUEST_SIZE, WITHDRAWAL_REQUEST_SIZE};

    const REQUEST_SIZES: [usize; 3] = [
        DEPOSIT_REQUEST_SIZE,
        WITHDRAWAL_REQUEST_SIZE,
        CONSOLIDATION_REQUEST_SIZE,
    ];

    /// A payload in `read_payload`'s layout: the fixed fields set to `fill`, then the given
    /// lists.
    fn payload_bytes(fill: u8, transactions: &[&[u8]], requests: &[&[u8]]) -> Vec<u8> {
        let mut out = b"bpay\x01\x00\x00\x00".to_vec();
        for size in [32, 20, 32, 32, 256, 32] {
            out.extend(vec![fill; size]);
        }
        for value in [1u64, 30_000_000, 21_000, 12] {
            out.extend(value.to_le_bytes());
        }
        out.extend([7u8; 32]); // base fee
        out.extend([fill; 32]); // block hash
        out.extend(0u64.to_le_bytes());
        out.extend(0u64.to_le_bytes());
        out.extend([fill; 32]); // parent beacon block root
        out.extend(3u32.to_le_bytes());
        out.extend(b"abc");
        out.extend((transactions.len() as u32).to_le_bytes());
        for transaction in transactions {
            out.extend((transaction.len() as u32).to_le_bytes());
            out.extend(*transaction);
        }
        out.extend(1u32.to_le_bytes());
        out.extend([9u8; 44]);
        out.extend(0u32.to_le_bytes());
        out.extend((requests.len() as u32).to_le_bytes());
        for request in requests {
            out.extend((request.len() as u32).to_le_bytes());
            out.extend(*request);
        }
        out
    }

    fn request(request_type: u8, items: usize) -> Vec<u8> {
        let size = REQUEST_SIZES[request_type as usize];
        [vec![request_type], vec![request_type + 1; items * size]].concat()
    }

    #[test]
    fn a_payload_reads_into_its_fields_and_request_lists() {
        let deposits = request(0, 2);
        let consolidations = request(2, 1);
        let bytes = payload_bytes(
            0x11,
            &[&[2, 0xc0], &[0xc1, 0x80]],
            &[&deposits, &consolidations],
        );
        let input = read_payload(&bytes).unwrap();
        assert_eq!(input.fork, PayloadFork::ElectraFulu);
        assert_eq!(input.chain_id, CHAIN_ID);
        assert_eq!(input.payload.parent_hash, [0x11; 32]);
        assert_eq!(input.payload.logs_bloom, [0x11; 256]);
        assert_eq!(input.payload.gas_limit, 30_000_000);
        assert_eq!(input.payload.timestamp, 12);
        assert_eq!(input.payload.base_fee_per_gas, [7; 32]);
        assert_eq!(input.payload.extra_data, b"abc");
        assert_eq!(
            input.payload.transactions,
            [vec![2, 0xc0], vec![0xc1, 0x80]]
        );
        assert_eq!(input.payload.withdrawals, [[9; 44]]);
        assert_eq!(input.requests.deposits, [[1; 192]; 2]);
        assert!(input.requests.withdrawals.is_empty());
        assert_eq!(input.requests.consolidations, [[3; 116]]);
        assert!(input.state.is_empty() && input.codes.is_empty() && input.headers.is_empty());
        let wrapped = bpo2_input(&input);
        assert_eq!(wrapped[..2], [0x14, 0x01]);
        let decoded =
            ssz::decode_stateless_input_as(&wrapped[2..], PayloadFork::ElectraFulu).unwrap();
        assert_eq!(Input::from_view(&decoded), input);
    }

    #[test]
    fn requests_a_0x1401_container_cannot_carry_are_refused() {
        let refused = [
            vec![request(1, 1), request(0, 1)],
            vec![request(0, 1), request(0, 1)],
            vec![vec![0x03; 185]],
            vec![vec![0x00]],
            vec![Vec::new()],
            vec![[request(1, 1), vec![0]].concat()],
        ];
        for requests in refused {
            let requests: Vec<&[u8]> = requests.iter().map(Vec::as_slice).collect();
            assert!(read_payload(&payload_bytes(1, &[], &requests)).is_err());
        }
        let good = payload_bytes(1, &[], &[]);
        assert!(read_payload(&good).is_ok());
        assert!(read_payload(&good[..good.len() - 1]).is_err());
        assert!(read_payload(&[good.as_slice(), &[0]].concat()).is_err());
        let mut version_2 = good.clone();
        version_2[4] = 2;
        assert!(read_payload(&version_2).is_err());
    }

    #[test]
    fn the_verdict_compares_the_hash_check_with_the_out_byte() {
        let mut check = [0u8; CHECK_SIZE];
        assert_eq!(verdict(&check, Some(&[0])), Ok(()));
        assert!(verdict(&check, Some(&[1])).is_err());
        check[CHECK_SIZE - 1] = 1;
        assert_eq!(verdict(&check, Some(&[1])), Ok(()));
        assert!(verdict(&check, Some(&[0])).is_err());
        assert!(verdict(&check, Some(&[1, 0])).is_err());
        assert!(verdict(&check, Some(&[2])).is_err());
        assert!(verdict(&check, None).is_err());
        check[CHECK_SIZE - 1] = NOT_DECODED;
        assert!(verdict(&check, Some(&[0])).is_err());
    }

    #[test]
    fn runs_a_directory_and_applies_the_count_rules() {
        let dir = std::env::temp_dir().join(format!("payloadtest-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("mutants")).unwrap();
        let crypto = HostCrypto;
        // One payload whose block hash its header has, one whose block hash it lacks.
        let mut sealed = read_payload(&payload_bytes(2, &[&[2, 0xc0]], &[])).unwrap();
        let wrapped = bpo2_input(&sealed);
        let decoded =
            ssz::decode_stateless_input_as(&wrapped[2..], PayloadFork::ElectraFulu).unwrap();
        let header = stateless::block::rebuild_header(&decoded.new_payload_request, &crypto);
        let hash = crypto::Crypto::keccak256(&crypto, &header.unwrap()).0;
        sealed.payload.block_hash = hash;
        let mut sealed_bytes = payload_bytes(2, &[&[2, 0xc0]], &[]);
        let block_hash_at = 8 + 32 + 20 + 32 + 32 + 256 + 32 + 4 * 8 + 32;
        sealed_bytes[block_hash_at..block_hash_at + 32].copy_from_slice(&hash);
        assert_eq!(read_payload(&sealed_bytes).unwrap(), sealed);
        std::fs::write(dir.join("a.bin"), &sealed_bytes).unwrap();
        std::fs::write(dir.join("a.out"), [1]).unwrap();
        std::fs::write(dir.join("b.bin"), payload_bytes(3, &[&[2, 0xc0]], &[])).unwrap();
        std::fs::write(dir.join("b.out"), [0]).unwrap();
        // Not a payload of the set: payloadtest reads only the directory's own files.
        std::fs::write(dir.join("mutants/c.bin"), [0]).unwrap();
        let options = |min_tests, expect: Option<(usize, usize)>| Options {
            inputs: dir.clone(),
            min_tests,
            expect_match: expect.map(|(m, _)| m),
            expect_mismatch: expect.map(|(_, k)| k),
        };
        assert_eq!(run(&options(2, Some((1, 1)))), Ok(true));
        assert_eq!(run(&options(3, None)), Ok(false));
        assert_eq!(run(&options(0, Some((2, 0)))), Ok(false));
        std::fs::write(dir.join("b.out"), [1]).unwrap();
        assert_eq!(run(&options(0, None)), Ok(false));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(run(&options(0, None)).is_err());
    }

    #[test]
    fn arguments_parse_and_bad_ones_are_refused() {
        let sets = Some(Path::new("/c"));
        let args = |text: &str| {
            text.split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
                .into_iter()
        };
        let options = parse(
            args("--set p --min-tests 5 --expect-match 4 --expect-mismatch 1"),
            sets,
        )
        .unwrap();
        assert_eq!(
            options,
            Options {
                inputs: PathBuf::from("/c/p"),
                min_tests: 5,
                expect_match: Some(4),
                expect_mismatch: Some(1),
            }
        );
        for bad in [
            "",
            "--set p --expect-match 1",
            "--set p --inputs q",
            "--set p --min-tests x",
            "--set p --other",
        ] {
            assert!(parse(args(bad), sets).is_err(), "{bad}");
        }
    }
}
