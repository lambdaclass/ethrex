//! `conformance blocktest`: runs blockchain tests in the `evm::test_vector` layout's kind 3
//! (`parse_test`) on a full in-memory pre-state ([`crate::chain`]) and decides each one's
//! verdict.
//!
//!   conformance blocktest --set <name> | --inputs <dir> [--require-unblocked] [--min-tests N]
//!                         [--min-blocks B]
//!
//! The fork comes from the input: Osaka (0x12) runs every block under the test-only Osaka
//! instantiation, BPO2 (0x14) the blocks before its network's transition under BPO2's rules. A
//! block passes when the chain accepts it exactly when the fixture expects it valid; a rejected
//! block leaves the chain at its parent, and the next block builds on that. When the `.out`
//! asks for it, the chain's end must then be the fixture's: the head's hash its
//! `lastblockhash`, and the state its `postState`. Prints `PASS <name>`, `FAIL <name> <reason>`
//! or `BLOCKED <name> <feature>` per `<name>.bin`, in name order, then `summary passed= failed=
//! blocked= total= blocks=`. Exits 1 when a test fails, when one is blocked under
//! `--require-unblocked`, when fewer than N tests or B blocks ran; 2 on bad arguments or an
//! unreadable input directory.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crypto::HostCrypto;
use evm::fork::{Bpo2, Fork, Osaka};
use evm::test_vector::{self, AccountRecord, MAGIC, VERSION};
use primitives::B256;

use crate::chain::Chain;

/// The `evm::test_vector` layout's kind of a blockchain test.
const KIND_BLOCKCHAIN_TEST: u8 = 3;

#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub inputs: PathBuf,
    pub require_unblocked: bool,
    pub min_tests: usize,
    pub min_blocks: usize,
}

pub fn parse(
    mut args: impl Iterator<Item = String>,
    sets: Option<&Path>,
) -> Result<Options, String> {
    let mut inputs = None;
    let mut require_unblocked = false;
    let mut min_tests = 0;
    let mut min_blocks = 0;
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--inputs" | "--set" => {
                if inputs.is_some() {
                    return Err("give one of --inputs and --set, once".to_string());
                }
                inputs = Some(crate::input_dir(&flag, &value()?, sets)?);
            }
            "--require-unblocked" => require_unblocked = true,
            "--min-tests" => min_tests = crate::number(&flag, &value()?)?,
            "--min-blocks" => min_blocks = crate::number(&flag, &value()?)?,
            _ => return Err(format!("unknown blocktest argument {flag}")),
        }
    }
    Ok(Options {
        inputs: inputs.ok_or("blocktest needs --set or --inputs")?,
        require_unblocked,
        min_tests,
        min_blocks,
    })
}

/// The fork a test's blocks run under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestFork {
    Osaka,
    Bpo2,
}

/// One materialized blockchain test.
#[derive(Debug)]
struct BlockchainTest<'a> {
    fork: TestFork,
    chain_id: u64,
    genesis: &'a [u8],
    accounts: Vec<AccountRecord<'a>>,
    /// Each block's RLP and whether the fixture expects it invalid.
    blocks: Vec<(&'a [u8], bool)>,
}

/// What the chain's end must be.
#[derive(Debug)]
struct End<'a> {
    last_block_hash: B256,
    post_state: Vec<AccountRecord<'a>>,
}

/// A test's verdict and the blocks it ran.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail(String),
}

/// Whether the run passed.
pub fn run(options: &Options) -> Result<bool, String> {
    let names = crate::payloadtest::payload_names(&options.inputs)?;
    let mut out = BufWriter::new(std::io::stdout().lock());
    let (mut passed, mut failed, mut blocks) = (0usize, 0usize, 0usize);
    for name in &names {
        let verdict = match (
            std::fs::read(options.inputs.join(format!("{name}.bin"))),
            std::fs::read(options.inputs.join(format!("{name}.out"))),
        ) {
            (Err(error), _) => Verdict::Fail(format!("cannot read the input: {error}")),
            (_, Err(error)) => Verdict::Fail(format!("cannot read the .out: {error}")),
            (Ok(input), Ok(expected)) => {
                match std::panic::catch_unwind(|| run_test(&input, &expected)) {
                    Err(_) => Verdict::Fail("the runner panicked".to_string()),
                    Ok((verdict, ran)) => {
                        blocks += ran;
                        verdict
                    }
                }
            }
        };
        let written = match verdict {
            Verdict::Pass => {
                passed += 1;
                writeln!(out, "PASS {name}")
            }
            Verdict::Fail(reason) => {
                failed += 1;
                writeln!(out, "FAIL {name} {reason}")
            }
        };
        written.map_err(|error| format!("cannot write to stdout: {error}"))?;
    }
    // Every opcode and precompile runs, so no test is blocked; the blocked count is kept so
    // every runner reports the same summary.
    let blocked = 0usize;
    let total = passed + failed + blocked;
    writeln!(
        out,
        "summary passed={passed} failed={failed} blocked={blocked} total={total} blocks={blocks}"
    )
    .and_then(|()| out.flush())
    .map_err(|error| format!("cannot write to stdout: {error}"))?;

    let mut ok = failed == 0;
    if options.require_unblocked && blocked > 0 {
        eprintln!("conformance: {blocked} tests blocked, --require-unblocked");
        ok = false;
    }
    if total < options.min_tests {
        eprintln!(
            "conformance: {total} tests ran, --min-tests {}",
            options.min_tests
        );
        ok = false;
    }
    if blocks < options.min_blocks {
        eprintln!(
            "conformance: {blocks} blocks ran, --min-blocks {}",
            options.min_blocks
        );
        ok = false;
    }
    Ok(ok)
}

/// One test's verdict and how many of its blocks ran.
fn run_test(input: &[u8], expected: &[u8]) -> (Verdict, usize) {
    let test = match parse_test(input) {
        Ok(test) => test,
        Err(reason) => return (Verdict::Fail(format!("malformed input: {reason}")), 0),
    };
    let end = match parse_end(expected) {
        Ok(end) => end,
        Err(reason) => return (Verdict::Fail(format!("malformed .out: {reason}")), 0),
    };
    match test.fork {
        TestFork::Osaka => run_chain::<Osaka>(&test, end.as_ref()),
        TestFork::Bpo2 => run_chain::<Bpo2>(&test, end.as_ref()),
    }
}

/// The test's blocks on its genesis under `F`, each accepted or rejected as the fixture
/// expects, then its end.
fn run_chain<F: Fork>(test: &BlockchainTest<'_>, end: Option<&End<'_>>) -> (Verdict, usize) {
    let crypto = HostCrypto;
    let mut chain = Chain::new(test.chain_id, test.genesis, &test.accounts, &crypto);
    for (index, (rlp, invalid)) in test.blocks.iter().enumerate() {
        let result = chain.apply::<F, _>(rlp, &crypto);
        let ran = index + 1;
        match (result, invalid) {
            (Ok(()), false) | (Err(_), true) => {}
            (Ok(()), true) => {
                return (
                    Verdict::Fail(format!(
                        "block {index} accepted, the fixture expects it invalid"
                    )),
                    ran,
                );
            }
            (Err(reason), false) => {
                return (
                    Verdict::Fail(format!("block {index} rejected: {reason}")),
                    ran,
                );
            }
        }
    }
    let ran = test.blocks.len();
    let Some(end) = end else {
        return (Verdict::Pass, ran);
    };
    if chain.head_hash() != end.last_block_hash {
        return (
            Verdict::Fail(format!(
                "last block hash {} not {}",
                primitives::hex::encode(&chain.head_hash().0),
                primitives::hex::encode(&end.last_block_hash.0)
            )),
            ran,
        );
    }
    match chain.compare_state(&end.post_state, &crypto) {
        Ok(()) => (Verdict::Pass, ran),
        Err(reason) => (Verdict::Fail(reason), ran),
    }
}

/// A kind 3 `.bin`. Integers are little-endian, every record starts 8-aligned and every padding
/// byte is zero:
///
/// ```text
///  0  header (8): "evmt", version 1, kind 3, fork (0x12 Osaka, 0x14 BPO2), zero
///  8  chain id (u64)
/// 16  genesis header length (u32), zero (4), the genesis header's RLP, padded to 8
///     the pre-state, an account list in `evm::test_vector::parse_accounts`'s layout
///     block count (u32), zero (4)
///     per block: its RLP length (u32), flags (4: 1 0 0 0 when the fixture expects the block
///     invalid, else zeros), its RLP, padded to 8
/// ```
///
/// Nothing follows the last block. The `.out` is `parse_end`'s.
fn parse_test(input: &[u8]) -> Result<BlockchainTest<'_>, String> {
    let mut reader = Reader(input);
    let header = reader.array::<8>()?;
    if header[..4] != MAGIC || header[4] != VERSION || header[5] != KIND_BLOCKCHAIN_TEST {
        return Err("not a blockchain test".to_string());
    }
    let fork = match (header[6], header[7]) {
        (0x12, 0) => TestFork::Osaka,
        (0x14, 0) => TestFork::Bpo2,
        (fork, reserved) => return Err(format!("fork {fork:#04x}, reserved byte {reserved}")),
    };
    let chain_id = u64::from_le_bytes(reader.array::<8>()?);
    let genesis_len = reader.u32()?;
    reader.zeros(4)?;
    let genesis = reader.padded(genesis_len)?;
    let (accounts, rest) =
        test_vector::parse_accounts(reader.0).map_err(|error| format!("pre-state: {error:?}"))?;
    reader.0 = rest;
    let count = reader.u32()?;
    reader.zeros(4)?;
    let mut blocks = Vec::new();
    for _ in 0..count {
        let len = reader.u32()?;
        let flags = reader.array::<4>()?;
        let invalid = match flags {
            [0, 0, 0, 0] => false,
            [1, 0, 0, 0] => true,
            _ => return Err(format!("block flags {flags:?}")),
        };
        blocks.push((reader.padded(len)?, invalid));
    }
    if !reader.0.is_empty() {
        return Err("bytes after the last block".to_string());
    }
    Ok(BlockchainTest {
        fork,
        chain_id,
        genesis,
        accounts,
        blocks,
    })
}

/// A kind 3 `.out`: `00` when the chain's end is not compared (`None`), or `01`, the fixture's
/// `lastblockhash` (32 bytes) and its `postState` as an account list in
/// `evm::test_vector::parse_accounts`'s layout.
fn parse_end(expected: &[u8]) -> Result<Option<End<'_>>, String> {
    match expected.split_first() {
        Some((0, [])) => Ok(None),
        Some((1, rest)) => {
            let (hash, post) = rest.split_first_chunk::<32>().ok_or("no last block hash")?;
            let (post_state, after) =
                test_vector::parse_accounts(post).map_err(|error| format!("{error:?}"))?;
            if !after.is_empty() {
                return Err("bytes after the post-state".to_string());
            }
            Ok(Some(End {
                last_block_hash: B256(*hash),
                post_state,
            }))
        }
        _ => Err("neither 0 nor 1 and its end".to_string()),
    }
}

/// The unread rest of an input.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, len: usize) -> Result<&'a [u8], String> {
        let (head, rest) = self.0.split_at_checked(len).ok_or("truncated")?;
        self.0 = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let bytes = self.bytes(N)?;
        bytes.try_into().map_err(|_| "truncated".to_string())
    }

    fn u32(&mut self) -> Result<usize, String> {
        Ok(u32::from_le_bytes(self.array::<4>()?) as usize)
    }

    fn zeros(&mut self, len: usize) -> Result<(), String> {
        if self.bytes(len)?.iter().all(|byte| *byte == 0) {
            Ok(())
        } else {
            Err("nonzero padding".to_string())
        }
    }

    fn padded(&mut self, len: usize) -> Result<&'a [u8], String> {
        let bytes = self.bytes(len)?;
        self.zeros(len.wrapping_neg() % 8)?;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(text: &str) -> impl Iterator<Item = String> {
        text.split_whitespace()
            .map(str::to_string)
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn options_parse() {
        let sets = Some(Path::new("/c"));
        let options = parse(
            args("--set s --require-unblocked --min-tests 3 --min-blocks 5"),
            sets,
        )
        .unwrap();
        assert_eq!(
            options,
            Options {
                inputs: PathBuf::from("/c/s"),
                require_unblocked: true,
                min_tests: 3,
                min_blocks: 5,
            }
        );
        for bad in [
            "",
            "--set a --set b",
            "--set a --min-blocks x",
            "--set a --other",
        ] {
            assert!(parse(args(bad), sets).is_err(), "{bad}");
        }
    }

    /// A kind 3 input with an empty pre-state and `blocks`.
    fn input(fork: u8, genesis: &[u8], blocks: &[(&[u8], bool)]) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend([VERSION, KIND_BLOCKCHAIN_TEST, fork, 0]);
        out.extend(1u64.to_le_bytes());
        out.extend((genesis.len() as u32).to_le_bytes());
        out.extend([0; 4]);
        out.extend(genesis);
        out.resize(out.len().next_multiple_of(8), 0);
        out.extend([0; 8]);
        out.extend((blocks.len() as u32).to_le_bytes());
        out.extend([0; 4]);
        for (rlp, invalid) in blocks {
            out.extend((rlp.len() as u32).to_le_bytes());
            out.extend([u8::from(*invalid), 0, 0, 0]);
            out.extend(*rlp);
            out.resize(out.len().next_multiple_of(8), 0);
        }
        out
    }

    #[test]
    fn inputs_parse_and_malformed_ones_are_refused() {
        let good = input(0x14, &[0xc0], &[(&[0xc1, 0x80], true)]);
        let test = parse_test(&good).unwrap();
        assert_eq!(test.fork, TestFork::Bpo2);
        assert_eq!((test.chain_id, test.genesis), (1, &[0xc0][..]));
        assert_eq!(test.blocks, vec![(&[0xc1, 0x80][..], true)]);
        assert_eq!(
            parse_test(&input(0x12, &[0xc0], &[])).unwrap().fork,
            TestFork::Osaka
        );
        assert!(parse_test(&input(0x15, &[0xc0], &[])).is_err());
        let mut flags = good.clone();
        let flag_at = good.len() - 16 + 4;
        flags[flag_at] = 2;
        assert!(parse_test(&flags).is_err());
        let mut trailing = good.clone();
        trailing.extend([0; 8]);
        assert!(parse_test(&trailing).is_err());
        assert!(parse_test(&good[..good.len() - 1]).is_err());
    }

    #[test]
    fn the_end_is_compared_only_when_asked() {
        assert!(parse_end(&[0]).unwrap().is_none());
        let mut end = vec![1];
        end.extend([7; 32]);
        end.extend([0; 8]);
        let parsed = parse_end(&end).unwrap().unwrap();
        assert_eq!(parsed.last_block_hash, B256([7; 32]));
        assert!(parsed.post_state.is_empty());
        assert!(parse_end(&[]).is_err());
        assert!(parse_end(&[0, 0]).is_err());
        assert!(parse_end(&end[..20]).is_err());
    }

    #[test]
    fn a_block_the_fixture_expects_invalid_must_be_rejected() {
        // A block that does not decode is rejected: it passes only when expected invalid, and
        // the chain stays at the genesis, whose hash is then the head's.
        let genesis = [0xc0];
        let rejected = run_test(&input(0x14, &genesis, &[(&[0xc1, 0x80], true)]), &[0]);
        assert_eq!(rejected, (Verdict::Pass, 1));
        let (verdict, ran) = run_test(&input(0x14, &genesis, &[(&[0xc1, 0x80], false)]), &[0]);
        assert!(matches!(verdict, Verdict::Fail(reason) if reason.starts_with("block 0 rejected")));
        assert_eq!(ran, 1);
        let mut end = vec![1];
        end.extend(crypto::Crypto::keccak256(&HostCrypto, &genesis).0);
        end.extend([0; 8]);
        assert_eq!(
            run_test(&input(0x12, &genesis, &[(&[0xc1, 0x80], true)]), &end),
            (Verdict::Pass, 1)
        );
        end[1] ^= 1;
        assert!(matches!(
            run_test(&input(0x12, &genesis, &[]), &end).0,
            Verdict::Fail(reason) if reason.starts_with("last block hash")
        ));
    }
}
