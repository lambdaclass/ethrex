//! `conformance statetest`: runs state tests through `evm::test_vector::run`, the code the ZisK
//! guest's `evm-test` build runs, and decides each one's verdict from its output and its `.out`,
//! in the `evm::test_vector` layouts (`encode_state_test` writes a `.bin`).
//!
//!   conformance statetest --set <name> | --inputs <dir> [--expect-all-blocked | --require-unblocked]
//!                         [--min-tests N] [--outputs <dir>]
//!
//! Prints `PASS <name>`, `FAIL <name> <reason>` or `BLOCKED <name> <feature>` per `<name>.bin`,
//! in name order, then `summary passed= failed= blocked= total=`. Exits 1 when a test fails,
//! when a test is not blocked under `--expect-all-blocked`, when one is blocked under
//! `--require-unblocked`, or when fewer than N tests ran; 2 on bad arguments or an unreadable
//! input directory. `--outputs` writes each test's output bytes to `<dir>/<name>.out`, to compare
//! with what the `evm-test` ZisK guest writes for the same input.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crypto::HostCrypto;
use primitives::hex;

/// An executed state test's output, and every `.out`: status, post-state root, logs hash and
/// the exception flag.
const EXECUTED_LEN: usize = 66;
const BLOCKED_LEN: usize = 36;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expect {
    Any,
    AllBlocked,
    Unblocked,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub inputs: PathBuf,
    pub expect: Expect,
    pub min_tests: usize,
    pub outputs: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail(String),
    Blocked(String),
}

pub fn parse(
    mut args: impl Iterator<Item = String>,
    sets: Option<&Path>,
) -> Result<Options, String> {
    let mut inputs = None;
    let mut expect = Expect::Any;
    let mut min_tests = 0;
    let mut outputs = None;
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--inputs" | "--set" => {
                if inputs.is_some() {
                    return Err("give one of --inputs and --set, once".to_string());
                }
                inputs = Some(crate::input_dir(&flag, &value()?, sets)?);
            }
            "--expect-all-blocked" | "--require-unblocked" => {
                if expect != Expect::Any {
                    return Err(
                        "give at most one of --expect-all-blocked and --require-unblocked"
                            .to_string(),
                    );
                }
                expect = if flag == "--expect-all-blocked" {
                    Expect::AllBlocked
                } else {
                    Expect::Unblocked
                };
            }
            "--min-tests" => {
                let text = value()?;
                min_tests = text
                    .parse()
                    .map_err(|_| format!("--min-tests takes a number, not {text}"))?;
            }
            "--outputs" => outputs = Some(PathBuf::from(value()?)),
            _ => return Err(format!("unknown statetest argument {flag}")),
        }
    }
    Ok(Options {
        inputs: inputs.ok_or("statetest needs --set or --inputs")?,
        expect,
        min_tests,
        outputs,
    })
}

/// Whether the run passed.
pub fn run(options: &Options) -> Result<bool, String> {
    let entries = std::fs::read_dir(&options.inputs)
        .map_err(|error| format!("cannot read {}: {error}", options.inputs.display()))?;
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let file_name = entry.file_name().into_string().ok()?;
            Some(file_name.strip_suffix(".bin")?.to_string())
        })
        .collect();
    names.sort();
    if let Some(outputs) = &options.outputs {
        std::fs::create_dir_all(outputs)
            .map_err(|error| format!("cannot create {}: {error}", outputs.display()))?;
    }

    let crypto = HostCrypto;
    let mut out = BufWriter::new(std::io::stdout().lock());
    let (mut passed, mut failed, mut blocked) = (0usize, 0usize, 0usize);
    for name in &names {
        let expected = std::fs::read(options.inputs.join(format!("{name}.out"))).ok();
        let verdict = match std::fs::read(options.inputs.join(format!("{name}.bin"))) {
            Err(error) => Verdict::Fail(format!("cannot read the input: {error}")),
            Ok(input) => {
                match std::panic::catch_unwind(|| evm::test_vector::run(&input, &crypto).encode()) {
                    Err(_) => Verdict::Fail("the runner panicked".to_string()),
                    Ok(output) => {
                        if let Some(outputs) = &options.outputs {
                            let path = outputs.join(format!("{name}.out"));
                            std::fs::write(&path, &output).map_err(|error| {
                                format!("cannot write {}: {error}", path.display())
                            })?;
                        }
                        verdict(&output, expected.as_deref())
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
            Verdict::Blocked(feature) => {
                blocked += 1;
                writeln!(out, "BLOCKED {name} {feature}")
            }
        };
        written.map_err(|error| format!("cannot write to stdout: {error}"))?;
    }
    let total = passed + failed + blocked;
    writeln!(
        out,
        "summary passed={passed} failed={failed} blocked={blocked} total={total}"
    )
    .and_then(|()| out.flush())
    .map_err(|error| format!("cannot write to stdout: {error}"))?;

    let mut ok = failed == 0;
    if options.expect == Expect::AllBlocked && blocked != total {
        eprintln!(
            "conformance: {} tests not blocked, --expect-all-blocked",
            total - blocked
        );
        ok = false;
    }
    if options.expect == Expect::Unblocked && blocked > 0 {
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
    Ok(ok)
}

/// The verdict on one test from the runner's `output` and the test's `.out` (`None` when the
/// file is missing). An executed test passes when its output equals the `.out` byte for byte.
/// A blocked one is blocked only when its output is well formed and, if the `.out` expects the
/// transaction to be rejected, its pre-state root equals the expected post-state root: a
/// rejected transaction leaves the state as it was (true of every rejected entry of the
/// Amsterdam state tests, checked against the spec's `state_root`), so even a blocked test
/// checks the pre-state it was given. Anything else fails, a malformed input included.
pub fn verdict(output: &[u8], expected: Option<&[u8]>) -> Verdict {
    let Some(expected) = expected else {
        return Verdict::Fail("no .out file".to_string());
    };
    if expected.len() != EXECUTED_LEN || expected[0] != 0 || expected[EXECUTED_LEN - 1] > 1 {
        return Verdict::Fail(format!(
            "the .out is not an executed result: {}",
            hex::encode(expected)
        ));
    }
    let rejected = expected[EXECUTED_LEN - 1] == 1;
    match output.first() {
        Some(0) => executed(output, expected),
        Some(1) => match blocked_feature(output) {
            None => Verdict::Fail(format!("malformed blocked output {}", hex::encode(output))),
            Some(feature) if rejected && output[4..] != expected[1..33] => Verdict::Fail(format!(
                "blocked on {feature} with pre-state root {}, but a rejected transaction leaves \
                 the expected root {}",
                hex::encode(&output[4..]),
                hex::encode(&expected[1..33])
            )),
            Some(feature) => Verdict::Blocked(feature),
        },
        Some(2) if output.len() == 2 => {
            Verdict::Fail(format!("malformed input (input error {})", output[1]))
        }
        _ => Verdict::Fail(format!("unknown output {}", hex::encode(output))),
    }
}

fn executed(output: &[u8], expected: &[u8]) -> Verdict {
    if output.len() != EXECUTED_LEN {
        return Verdict::Fail(format!(
            "executed output is {} bytes, not {EXECUTED_LEN}: {}",
            output.len(),
            hex::encode(output)
        ));
    }
    let differences: Vec<String> = [
        ("post-state root", 1..33),
        ("logs hash", 33..65),
        ("exception", 65..66),
    ]
    .into_iter()
    .filter(|(_, range)| output[range.clone()] != expected[range.clone()])
    .map(|(field, range)| {
        format!(
            "{field} got={} want={}",
            hex::encode(&output[range.clone()]),
            hex::encode(&expected[range])
        )
    })
    .collect();
    if differences.is_empty() {
        Verdict::Pass
    } else {
        Verdict::Fail(differences.join(" "))
    }
}

/// The name of the feature a well-formed blocked output names: the `evm::test_vector` kinds.
fn blocked_feature(output: &[u8]) -> Option<String> {
    if output.len() != BLOCKED_LEN {
        return None;
    }
    let detail = u16::from_be_bytes([output[2], output[3]]);
    match (output[1], detail) {
        (1, 0) => Some("execution".to_string()),
        (2, opcode @ 0..=0xff) => Some(format!("opcode-0x{opcode:02x}")),
        (3, address) => Some(format!("precompile-0x{address:04x}")),
        (4, tx_type @ 0..=0xff) => Some(format!("tx-type-0x{tx_type:02x}")),
        (5, 0) => Some("create-tx".to_string()),
        _ => None,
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

    fn expected(root: u8, logs: u8, rejected: bool) -> Vec<u8> {
        let mut out = vec![0u8];
        out.extend([root; 32]);
        out.extend([logs; 32]);
        out.push(u8::from(rejected));
        out
    }

    fn blocked(kind: u8, detail: u16, root: u8) -> Vec<u8> {
        let mut out = vec![1, kind];
        out.extend(detail.to_be_bytes());
        out.extend([root; 32]);
        out
    }

    #[test]
    fn options_parse() {
        let sets = Some(Path::new("/sets"));
        let options = parse(
            args("--set s --expect-all-blocked --min-tests 3 --outputs /o"),
            sets,
        )
        .unwrap();
        assert_eq!(
            options,
            Options {
                inputs: PathBuf::from("/sets/s"),
                expect: Expect::AllBlocked,
                min_tests: 3,
                outputs: Some(PathBuf::from("/o")),
            }
        );
        let options = parse(args("--inputs out/x --require-unblocked"), sets).unwrap();
        assert_eq!(options.inputs, PathBuf::from("out/x"));
        assert_eq!(options.expect, Expect::Unblocked);
        for bad in [
            "",
            "--expect-all-blocked",
            "--set a --expect-all-blocked --require-unblocked",
            "--set a --set b",
            "--set a --min-tests x",
            "--set a --compare full",
            "--set a --outputs",
        ] {
            assert!(parse(args(bad), sets).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_executed_test_passes_only_on_equal_bytes() {
        let want = expected(1, 2, false);
        assert_eq!(verdict(&want, Some(&want)), Verdict::Pass);
        let Verdict::Fail(reason) = verdict(&expected(9, 2, false), Some(&want)) else {
            panic!("a different root passed");
        };
        assert!(reason.starts_with("post-state root got=0909"), "{reason}");
        assert!(!reason.contains("logs hash"), "{reason}");
        let Verdict::Fail(reason) = verdict(&expected(1, 3, true), Some(&want)) else {
            panic!("different logs passed");
        };
        assert!(reason.contains("logs hash got=0303"), "{reason}");
        assert!(reason.contains("exception got=01 want=00"), "{reason}");
        assert!(matches!(
            verdict(&want[..65], Some(&want)),
            Verdict::Fail(reason) if reason.starts_with("executed output is 65 bytes")
        ));
    }

    #[test]
    fn a_blocked_test_names_its_feature() {
        let want = expected(1, 2, false);
        for (kind, detail, name) in [
            (1, 0, "execution"),
            (2, 0xf0, "opcode-0xf0"),
            (3, 0x100, "precompile-0x0100"),
            (3, 0x0a, "precompile-0x000a"),
            (4, 3, "tx-type-0x03"),
            (5, 0, "create-tx"),
        ] {
            assert_eq!(
                verdict(&blocked(kind, detail, 7), Some(&want)),
                Verdict::Blocked(name.to_string())
            );
        }
        for (kind, detail) in [(0, 0), (1, 1), (2, 0x100), (4, 0x100), (5, 2), (6, 0)] {
            assert!(
                matches!(
                    verdict(&blocked(kind, detail, 7), Some(&want)),
                    Verdict::Fail(_)
                ),
                "kind {kind} detail {detail}"
            );
        }
        let mut long = blocked(1, 0, 7);
        long.push(0);
        assert!(matches!(verdict(&long, Some(&want)), Verdict::Fail(_)));
    }

    #[test]
    fn a_blocked_rejected_test_must_carry_the_expected_root() {
        let want = expected(7, 2, true);
        assert_eq!(
            verdict(&blocked(1, 0, 7), Some(&want)),
            Verdict::Blocked("execution".to_string())
        );
        let Verdict::Fail(reason) = verdict(&blocked(1, 0, 8), Some(&want)) else {
            panic!("a wrong pre-state root was blocked");
        };
        assert!(reason.contains("a rejected transaction"), "{reason}");
    }

    #[test]
    fn malformed_inputs_and_outputs_fail() {
        let want = expected(1, 2, false);
        assert_eq!(
            verdict(&[2, 4], Some(&want)),
            Verdict::Fail("malformed input (input error 4)".to_string())
        );
        for output in [&[][..], &[2], &[3, 0], &[2, 1, 0]] {
            assert!(
                matches!(verdict(output, Some(&want)), Verdict::Fail(_)),
                "{output:?}"
            );
        }
        let blocked = blocked(1, 0, 1);
        assert_eq!(
            verdict(&blocked, None),
            Verdict::Fail("no .out file".to_string())
        );
        let mut status = want.clone();
        status[0] = 1;
        let mut flag = want.clone();
        flag[65] = 2;
        for bad in [&want[..65], &status[..], &flag[..]] {
            assert!(
                matches!(verdict(&blocked, Some(bad)), Verdict::Fail(reason) if reason.starts_with("the .out")),
                "{bad:?}"
            );
        }
    }

    /// A state test with an empty pre-state and no transaction, in the `evm::test_vector`
    /// layout.
    fn empty_state_test() -> Vec<u8> {
        let mut input = b"evmt".to_vec();
        input.extend([1, 1, 0x15, 0]);
        input.extend([0u8; 408 + 8 + 8]);
        input
    }

    /// keccak256(rlp(b"")), the root of the empty pre-state.
    const EMPTY_TRIE_ROOT: &str =
        "56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421";

    #[test]
    fn runs_a_directory_and_applies_the_exit_rules() {
        // tests@v21.0.0 `test_transfer_to_special_address[fork_Amsterdam-state_test-
        // precompile_ecrecover]` in the `evm::test_vector` layout: a value transfer to
        // ECRECOVER, which runs and passes.
        const ECRECOVER_BIN: &str = "65766d74010115002adc25665018aa1fe0e6bc666dac8fc2697ff9ba00000000000000000000000000000000\
            0000000000000000000000000000000000000001000000000000000000000000000000000000000000000000\
            0000000007270e00000000000000000000000000000000000000000000000000000000000000000100000000\
            000000000000000000000000000000000000000000000000000003e800000000000000000000000000000000\
            0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000\
            0000000000000000000000000000000000000000000000000000000000000000000000070000000000000000\
            0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000\
            000000000000000000000000000000000000000000000000000000000000000000000000000000000000000e\
            0000000000000000000000000000000000000000000000000000000000000015000000000000000000000000\
            0000000000000000000000000000000000b24b3f02000000000000004e59b44847b379578588920ca78fbf26\
            c0b4956c45000000000000000000000000000000000000000000000000000000000000000000000000000000\
            0000000100000000000000000000000000000000000000000000000000000000000000007fffffffffffffff\
            ffffffffffffffffffffffffffffffffffffffffffffffffe03601600081602082378035828234f580151560\
            39578182fd5b8082525050506014600cf3000000f6c3a9edc1afa0ad5b720e4d42e1437c43d3b3ff00000000\
            0000000000000000000000000000000000000000000000000000000000000000000000000000000000000000\
            00000000000000000000000000000000033b2e3c9fd0803ce80000006500000000000000f863800a8407270e\
            009400000000000000000000000000000000000000018203e88025a0a9382fefd00a8ce8ef134c03fe634a9e\
            9ee6c9cdcae9cf2a3a57fcb14854080ba03aeae1bc5cb7cae04f7fb74c1865e7e5735bc0641456343527ea33\
            083028c0b0000000";
        const ECRECOVER_OUT: &str = "00d671e918980eeae9cde51a8951a205905ddf6f5ae9042d9ca339ed2d87cac6474b7ea24f9b2a4b9b090555\
            7081da4d83dc652f13ecf1ca497d8371a5f6ae676a00";
        // keccak256(rlp([])), the logs hash of a transaction that logs nothing.
        const NO_LOGS: &str = "1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347";

        let dir =
            std::env::temp_dir().join(format!("conformance-statetest-{}", std::process::id()));
        let outputs = dir.join("outputs");
        std::fs::create_dir_all(&dir).unwrap();
        let options = |expect, min_tests| Options {
            inputs: dir.clone(),
            expect,
            min_tests,
            outputs: Some(outputs.clone()),
        };

        // A bare frame of 100 gas that runs ADDRESS: a frame without state does not run a state
        // opcode, so it blocks on 0x30 with the empty pre-state's root.
        let blocked_bin =
            evm::test_vector::encode_frame(evm::test_vector::Fork::Amsterdam, 100, &[0x30], &[]);

        // Only a blocked test: --expect-all-blocked passes, --require-unblocked fails.
        std::fs::write(dir.join("p.bin"), &blocked_bin).unwrap();
        std::fs::write(dir.join("p.out"), hex::decode(ECRECOVER_OUT).unwrap()).unwrap();
        assert_eq!(run(&options(Expect::AllBlocked, 1)), Ok(true));
        assert_eq!(run(&options(Expect::Any, 1)), Ok(true));
        assert_eq!(run(&options(Expect::Any, 2)), Ok(false));
        assert_eq!(run(&options(Expect::Unblocked, 0)), Ok(false));
        let blocked = std::fs::read(outputs.join("p.out")).unwrap();
        assert_eq!(blocked.len(), BLOCKED_LEN);
        assert_eq!(blocked[..4], [1, 2, 0x00, 0x30]);
        let blocked_root = blocked[4..].to_vec();
        assert_eq!(blocked_root, hex::decode(EMPTY_TRIE_ROOT).unwrap());

        // An empty transaction does not decode: the test runs, rejected on its empty pre-state,
        // and passes. Next to the blocked one, not every test is blocked any more.
        let root = hex::decode(EMPTY_TRIE_ROOT).unwrap();
        let mut rejected = vec![0u8];
        rejected.extend(&root);
        rejected.extend(hex::decode(NO_LOGS).unwrap());
        rejected.push(1);
        std::fs::write(dir.join("a.bin"), empty_state_test()).unwrap();
        std::fs::write(dir.join("a.out"), &rejected).unwrap();
        assert_eq!(run(&options(Expect::Any, 2)), Ok(true));
        assert_eq!(run(&options(Expect::AllBlocked, 0)), Ok(false));
        assert_eq!(run(&options(Expect::Unblocked, 0)), Ok(false));
        assert_eq!(std::fs::read(outputs.join("a.out")).unwrap(), rejected);
        std::fs::remove_file(dir.join("p.bin")).unwrap();
        assert_eq!(run(&options(Expect::Unblocked, 1)), Ok(true));

        // The ECRECOVER transfer executes with its expected output, under --require-unblocked.
        let ecrecover_out = hex::decode(ECRECOVER_OUT).unwrap();
        std::fs::write(dir.join("e.bin"), hex::decode(ECRECOVER_BIN).unwrap()).unwrap();
        std::fs::write(dir.join("e.out"), &ecrecover_out).unwrap();
        assert_eq!(run(&options(Expect::Unblocked, 2)), Ok(true));
        assert_eq!(std::fs::read(outputs.join("e.out")).unwrap(), ecrecover_out);
        std::fs::remove_file(dir.join("e.bin")).unwrap();

        // A corrupted input fails, never blocks: a truncated one, and one with a nonzero
        // padding byte.
        let mut truncated = empty_state_test();
        truncated.pop();
        std::fs::write(dir.join("b.bin"), &truncated).unwrap();
        std::fs::write(dir.join("b.out"), &rejected).unwrap();
        let mut padding = empty_state_test();
        padding[8 + 20] = 1;
        std::fs::write(dir.join("c.bin"), &padding).unwrap();
        std::fs::write(dir.join("c.out"), &rejected).unwrap();
        assert_eq!(run(&options(Expect::Any, 0)), Ok(false));
        assert_eq!(run(&options(Expect::AllBlocked, 0)), Ok(false));
        assert_eq!(std::fs::read(outputs.join("b.out")).unwrap(), [2, 1]);
        assert_eq!(std::fs::read(outputs.join("c.out")).unwrap(), [2, 3]);
        std::fs::remove_file(dir.join("b.bin")).unwrap();
        std::fs::remove_file(dir.join("c.bin")).unwrap();

        // A rejected test whose post-state root is not the expected root fails.
        let mut wrong_root = rejected.clone();
        wrong_root[1] ^= 1;
        std::fs::write(dir.join("a.out"), &wrong_root).unwrap();
        assert_eq!(run(&options(Expect::Any, 1)), Ok(false));
        std::fs::remove_file(dir.join("a.bin")).unwrap();

        // A blocked test whose .out expects a rejection must carry the expected root as its
        // pre-state root.
        std::fs::write(dir.join("p.bin"), &blocked_bin).unwrap();
        let mut blocked_rejected = vec![0u8];
        blocked_rejected.extend(&blocked_root);
        blocked_rejected.extend(hex::decode(NO_LOGS).unwrap());
        blocked_rejected.push(1);
        std::fs::write(dir.join("p.out"), &blocked_rejected).unwrap();
        assert_eq!(run(&options(Expect::AllBlocked, 1)), Ok(true));
        blocked_rejected[1] ^= 1;
        std::fs::write(dir.join("p.out"), &blocked_rejected).unwrap();
        assert_eq!(run(&options(Expect::AllBlocked, 1)), Ok(false));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(run(&options(Expect::Any, 0)).is_err());
    }
}
