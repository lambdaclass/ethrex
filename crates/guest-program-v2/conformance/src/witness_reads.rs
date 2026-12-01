//! `conformance witness-reads --expected <dir>`: reads every account and slot listed for each
//! input from the input's own witness, through the guest's index, decoder and reads, and
//! compares the values with the expected ones, taken from the fixture's `pre` allocation for a
//! single-block fixture.
//!
//! `<dir>/<name>.reads` holds one read per line (`account <address> absent`, `account <address>
//! <nonce> <balance> <code hash>`, `slot <address> <slot> <value>`, lowercase hex) for the input
//! `<dir>/<name>.bin`. Prints `PASS <name>` or `FAIL <name> <reason>` per input and
//! `summary passed=<n> failed=<m> total=<t> reads=<r>`; the run passes when no input fails and
//! at least one ran. A read that reaches a placeholder, or any other read the witness cannot
//! answer, fails its input.

use std::io::{BufWriter, Write};
use std::path::Path;

use crypto::{Crypto, HostCrypto};
use primitives::{Address, B256, U256, hex};
use trie::{Account, WitnessIndex, WitnessState};

#[derive(Debug, PartialEq, Eq)]
pub enum Read {
    Account {
        address: Address,
        expected: Option<Account>,
    },
    Slot {
        address: Address,
        slot: B256,
        expected: U256,
    },
}

pub fn parse_reads(text: &str) -> Result<Vec<Read>, String> {
    text.lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            let address = |text: &str| {
                hex::decode(text)
                    .and_then(|bytes| Address::from_slice(&bytes))
                    .ok_or_else(|| format!("bad address in {line:?}"))
            };
            let word = |text: &str| {
                hex::decode(text)
                    .and_then(|bytes| B256::from_slice(&bytes))
                    .ok_or_else(|| format!("bad 32-byte value in {line:?}"))
            };
            match fields[..] {
                ["account", who, "absent"] => Ok(Read::Account {
                    address: address(who)?,
                    expected: None,
                }),
                ["account", who, nonce, balance, code_hash] => Ok(Read::Account {
                    address: address(who)?,
                    expected: Some(Account {
                        nonce: U256::from_be_bytes(&word(nonce)?.0),
                        balance: U256::from_be_bytes(&word(balance)?.0),
                        code_hash: word(code_hash)?,
                    }),
                }),
                ["slot", who, slot, value] => Ok(Read::Slot {
                    address: address(who)?,
                    slot: word(slot)?,
                    expected: U256::from_be_bytes(&word(value)?.0),
                }),
                _ => Err(format!("bad read line {line:?}")),
            }
        })
        .collect()
}

/// Every read that does not give its expected value, described.
pub fn check_reads<C: Crypto>(
    state: &mut WitnessState<'_>,
    reads: &[Read],
    crypto: &C,
) -> Vec<String> {
    let mut mismatches = Vec::new();
    for read in reads {
        match read {
            Read::Account { address, expected } => match state.account(address, crypto) {
                Ok(got) if got == *expected => {}
                got => mismatches.push(format!("account {address:?}: {got:?}, want {expected:?}")),
            },
            Read::Slot {
                address,
                slot,
                expected,
            } => match state.storage(address, slot, crypto) {
                Ok(got) if got == *expected => {}
                got => mismatches.push(format!(
                    "slot {address:?} {slot:?}: {got:?}, want {expected:?}"
                )),
            },
        }
    }
    mismatches
}

/// The reads of one input: `Ok(count)` when all of them match.
fn check_input(input: &[u8], reads: &[Read]) -> Result<usize, String> {
    let body = input
        .get(2..)
        .ok_or("the input is shorter than its schema id")?;
    let stateless_input =
        ssz::decode_stateless_input(body).map_err(|error| format!("does not decode: {error:?}"))?;
    let crypto = HostCrypto;
    let chain = stateless::header::validate_headers(&stateless_input.witness.headers, &crypto)
        .ok_or("the witness headers do not validate")?;
    let witness = &stateless_input.witness;
    let index = WitnessIndex::build(witness.state.iter(), witness.codes.iter(), &crypto);
    let mut state = WitnessState::new(index, chain.parent.state_root);
    let mismatches = check_reads(&mut state, reads, &crypto);
    match mismatches.first() {
        None => Ok(reads.len()),
        Some(first) => Err(format!(
            "{} of {} reads differ, first: {first}",
            mismatches.len(),
            reads.len()
        )),
    }
}

/// Whether every input of `dir` passed; an error when the directory cannot be read.
pub fn run(dir: &Path) -> Result<bool, String> {
    let entries = std::fs::read_dir(dir)
        .map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let file_name = entry.file_name().into_string().ok()?;
            Some(file_name.strip_suffix(".reads")?.to_string())
        })
        .collect();
    names.sort();
    let mut out = BufWriter::new(std::io::stdout().lock());
    let (mut passed, mut failed, mut total_reads) = (0usize, 0usize, 0usize);
    for name in &names {
        let verdict = std::fs::read_to_string(dir.join(format!("{name}.reads")))
            .map_err(|error| format!("cannot read the reads: {error}"))
            .and_then(|text| parse_reads(&text))
            .and_then(|reads| {
                let input = std::fs::read(dir.join(format!("{name}.bin")))
                    .map_err(|error| format!("cannot read the input: {error}"))?;
                check_input(&input, &reads)
            });
        let written = match verdict {
            Ok(count) => {
                passed += 1;
                total_reads += count;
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
    writeln!(
        out,
        "summary passed={passed} failed={failed} total={total} reads={total_reads}"
    )
    .and_then(|()| out.flush())
    .map_err(|error| format!("cannot write to stdout: {error}"))?;
    if total == 0 {
        eprintln!("conformance: no .reads files in {}", dir.display());
    }
    Ok(failed == 0 && total > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use primitives::rlp::{write_bytes, write_list_header};

    fn list(items: &[Vec<u8>]) -> Vec<u8> {
        let payload: usize = items.iter().map(Vec::len).sum();
        let mut out = Vec::new();
        write_list_header(&mut out, payload);
        items.iter().for_each(|item| out.extend(item));
        out
    }

    fn string(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_bytes(&mut out, bytes);
        out
    }

    /// A state trie of one account leaf at `address`: nonce 2, balance 7, no storage, no code.
    fn one_account(address: &Address) -> Vec<u8> {
        let key = HostCrypto.keccak256(&address.0);
        let mut path = vec![0x20];
        path.extend(key.0);
        let account = list(&[string(&[2]), string(&[7]), string(&[]), string(&[])]);
        list(&[string(&path), string(&account)])
    }

    #[test]
    fn reads_parse_and_bad_lines_are_rejected() {
        let address = "11".repeat(20);
        let word = |byte: &str| byte.repeat(32);
        let text = format!(
            "account\t{address}\tabsent\naccount\t{address}\t{}\t{}\t{}\nslot\t{address}\t{}\t{}\n",
            word("00"),
            word("01"),
            word("02"),
            word("03"),
            word("04")
        );
        let reads = parse_reads(&text).unwrap();
        assert_eq!(reads.len(), 3);
        assert_eq!(
            reads[0],
            Read::Account {
                address: Address([0x11; 20]),
                expected: None
            }
        );
        let Read::Slot { slot, expected, .. } = &reads[2] else {
            panic!("a slot read");
        };
        assert_eq!(*slot, B256([0x03; 32]));
        assert_eq!(expected.to_be_bytes(), [0x04; 32]);
        for bad in [
            "account\t11\tabsent",
            "slot\tzz",
            "balance\t11",
            &format!("account\t{address}\t{}", word("00")),
        ] {
            assert!(parse_reads(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn check_reads_reports_every_mismatch() {
        let address = Address([0x42; 20]);
        let leaf = one_account(&address);
        let state_entries = [leaf.as_slice()];
        let index = WitnessIndex::build(
            state_entries.iter().copied(),
            [].iter().copied(),
            &HostCrypto,
        );
        let mut state = WitnessState::new(index, HostCrypto.keccak256(&leaf));
        let account = Account {
            nonce: U256::from_u64(2),
            balance: U256::from_u64(7),
            code_hash: crypto::KECCAK_EMPTY,
        };
        let good = [
            Read::Account {
                address,
                expected: Some(account),
            },
            Read::Account {
                address: Address([0x43; 20]),
                expected: None,
            },
            Read::Slot {
                address,
                slot: B256([1; 32]),
                expected: U256::ZERO,
            },
        ];
        assert_eq!(
            check_reads(&mut state, &good, &HostCrypto),
            Vec::<String>::new()
        );
        let bad = [
            Read::Account {
                address,
                expected: None,
            },
            Read::Slot {
                address,
                slot: B256([1; 32]),
                expected: U256::ONE,
            },
        ];
        assert_eq!(check_reads(&mut state, &bad, &HostCrypto).len(), 2);
    }

    #[test]
    fn a_directory_without_reads_or_with_an_undecodable_input_fails() {
        let dir = std::env::temp_dir().join(format!("witness-reads-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(run(&dir), Ok(false));
        std::fs::write(dir.join("a.reads"), "").unwrap();
        std::fs::write(dir.join("a.bin"), [0x15, 0x01, 0x00]).unwrap();
        assert_eq!(run(&dir), Ok(false));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(run(&dir).is_err());
    }
}
