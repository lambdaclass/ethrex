//! Runs the guest library natively over stateless inputs and compares each output with the
//! fixture's.
//!
//!   conformance --inputs <dir> | --set <name> [--compare full|identity|none] [--filter S]
//!               [--stages <file.tsv>] [--min-tests N] [--expect-false K] [--diff [<dir>]]
//!
//! `--inputs <dir>` is a path. `--set <name>` names a directory of `$CONFORMANCE_SETS_DIR`, or is
//! a path when it holds a slash. Every subcommand reads its inputs the same way.
//!
//! Prints `PASS <name>` or `FAIL <name> <reason>` per `<name>.bin`, in name order, then
//! `summary passed=<n> failed=<m> total=<t>`. Exits 1 when an input fails, when fewer than N
//! inputs ran, or when the number of inputs whose `.out` byte 32 is 0 is not K; 2 on bad
//! arguments or an unreadable input directory. `--stages` also writes `<name>\t<stage>` per
//! input: the stage a false input failed at, or the last one a true input passed (the names
//! of `stateless::Stage`); `panic` or `unreadable` when the guest produced no result.
//! `--diff` also compares the guest's block diff with the spec's `<dir>/<name>.diff` (default:
//! the input directory; `compare::diff_text`), fails an input where they differ or only one
//! side reached the post-state root, prints `diffs compared=<c>`, and then counts toward N only
//! the inputs with a `.diff`.
//!
//!   conformance witness-reads --expected <dir>
//!
//! reads the accounts and slots each input's `.reads` file lists from the input's witness and
//! compares their values (`witness_reads.rs`).
//!
//!   conformance statetest --set <name> | --inputs <dir> [--expect-all-blocked | --require-unblocked]
//!                         [--min-tests N] [--outputs <dir>]
//!
//! runs state tests in the `evm::test_vector` layout and gives each a verdict (`statetest.rs`).
//!
//!   conformance blocktest --set <name> | --inputs <dir> [--require-unblocked] [--min-tests N]
//!                         [--min-blocks B]
//!
//! runs blockchain tests on a full in-memory state and gives each a verdict (`blocktest.rs`,
//! `chain.rs`).
//!
//!   conformance payloadtest --set <name> | --inputs <dir> [--min-tests N]
//!                           [--expect-match M --expect-mismatch K]
//!
//! rebuilds the BPO2 header of each engine payload and gives each a verdict (`payloadtest.rs`).
//!
//!   conformance emit-vectors opcodes | deep-call --out <dir>
//!   conformance emit-vectors bpo2-payloads [--set <name>] [--random N --seed S] --out <dir>
//!   conformance emit-vectors bpo2-stateless --set <name> --out <dir>
//!   conformance emit-vectors heap-test --out <dir>
//!
//! writes the vectors of the `evm-test` and `payload-test` guests with the host's outputs
//! (`emit_vectors.rs`), the 0x1401 stateless inputs the schema crate encodes from the BPO2
//! payloads (`bpo2_stateless.rs`), and the `heap-test` guest's cases (`heap_test.rs`).

mod blocktest;
mod bpo2_stateless;
mod chain;
mod compare;
mod emit_vectors;
mod heap_test;
mod payloadtest;
mod statetest;
mod witness_reads;

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use compare::Mode;

/// The directory that holds the input sets `--set <name>` names.
const SETS_DIR: &str = "CONFORMANCE_SETS_DIR";

const USAGE: &str = "usage: conformance --inputs <dir> | --set <name> \
[--compare full|identity|none] [--filter S] [--stages <file.tsv>] [--min-tests N] [--expect-false K] \
[--diff [<dir>]]\n\
       conformance witness-reads --expected <dir>\n\
       conformance statetest --set <name> | --inputs <dir> [--expect-all-blocked | --require-unblocked] \
[--min-tests N] [--outputs <dir>]\n\
       conformance blocktest --set <name> | --inputs <dir> [--require-unblocked] \
[--min-tests N] [--min-blocks B]\n\
       conformance payloadtest --set <name> | --inputs <dir> [--min-tests N] \
[--expect-match M --expect-mismatch K]\n\
       conformance emit-vectors opcodes | deep-call --out <dir>\n\
       conformance emit-vectors bpo2-payloads [--set <name>] [--random N --seed S] --out <dir>\n\
       conformance emit-vectors bpo2-stateless --set <name> --out <dir>\n\
       conformance emit-vectors heap-test --out <dir>";

#[derive(Debug, PartialEq, Eq)]
struct Options {
    inputs: PathBuf,
    mode: Mode,
    filter: Option<String>,
    stages: Option<PathBuf>,
    min_tests: usize,
    expect_false: Option<usize>,
    /// Where the spec's `.diff` files are, with `--diff`.
    diff: Option<PathBuf>,
}

fn main() -> ExitCode {
    let sets = std::env::var_os(SETS_DIR).map(PathBuf::from);
    let sets = sets.as_deref();
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().map(String::as_str) == Some("witness-reads") {
        args.next();
        let verdict = match (args.next().as_deref(), args.next(), args.next()) {
            (Some("--expected"), Some(dir), None) => witness_reads::run(Path::new(&dir)),
            _ => Err("witness-reads takes --expected <dir>".to_string()),
        };
        return match verdict {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::from(1),
            Err(message) => {
                eprintln!("conformance: {message}\n{USAGE}");
                ExitCode::from(2)
            }
        };
    }
    if args.peek().map(String::as_str) == Some("emit-vectors") {
        args.next();
        let written = parse_emit(args, sets).and_then(|emit| match emit.kind.as_str() {
            "bpo2-payloads" => emit_vectors::emit_bpo2_payloads(
                emit.set.as_deref(),
                emit.random,
                emit.seed,
                &emit.out,
            ),
            "bpo2-stateless" => match (&emit.set, emit.random) {
                (Some(set), 0) => bpo2_stateless::emit(set, &emit.out),
                _ => Err("emit-vectors bpo2-stateless takes --set and --out".to_string()),
            },
            "heap-test" if emit.set.is_none() && emit.random == 0 => heap_test::emit(&emit.out),
            kind if emit.set.is_none() && emit.random == 0 => emit_vectors::emit(kind, &emit.out),
            kind => Err(format!("emit-vectors {kind} takes only --out")),
        });
        return match written {
            Ok(count) => {
                println!("wrote {count} vectors");
                ExitCode::SUCCESS
            }
            Err(message) => {
                eprintln!("conformance: {message}\n{USAGE}");
                ExitCode::from(2)
            }
        };
    }
    if args.peek().map(String::as_str) == Some("payloadtest") {
        args.next();
        let verdict = payloadtest::parse(args, sets).and_then(|options| payloadtest::run(&options));
        return match verdict {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::from(1),
            Err(message) => {
                eprintln!("conformance: {message}\n{USAGE}");
                ExitCode::from(2)
            }
        };
    }
    if args.peek().map(String::as_str) == Some("blocktest") {
        args.next();
        let verdict = blocktest::parse(args, sets).and_then(|options| blocktest::run(&options));
        return match verdict {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::from(1),
            Err(message) => {
                eprintln!("conformance: {message}\n{USAGE}");
                ExitCode::from(2)
            }
        };
    }
    if args.peek().map(String::as_str) == Some("statetest") {
        args.next();
        let verdict = statetest::parse(args, sets).and_then(|options| statetest::run(&options));
        return match verdict {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) => ExitCode::from(1),
            Err(message) => {
                eprintln!("conformance: {message}\n{USAGE}");
                ExitCode::from(2)
            }
        };
    }
    let options = match parse(args, sets) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("conformance: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&options) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(message) => {
            eprintln!("conformance: {message}");
            ExitCode::from(2)
        }
    }
}

/// The input directory `flag` names with `value`: `--inputs` gives a path; `--set` gives a set
/// name, a directory of `sets` (`$CONFORMANCE_SETS_DIR`), or a path when it holds a slash.
fn input_dir(flag: &str, value: &str, sets: Option<&Path>) -> Result<PathBuf, String> {
    if flag == "--inputs" || value.contains('/') {
        return Ok(PathBuf::from(value));
    }
    sets.map(|sets| sets.join(value)).ok_or_else(|| {
        format!(
            "--set {value} needs {SETS_DIR}, the directory of the named sets; or give \
             --inputs <dir>"
        )
    })
}

fn parse(args: impl Iterator<Item = String>, sets: Option<&Path>) -> Result<Options, String> {
    let mut args = args.peekable();
    let mut inputs = None;
    let mut mode = Mode::Full;
    let mut filter = None;
    let mut stages = None;
    let mut min_tests = 0;
    let mut expect_false = None;
    let mut diff = None;
    while let Some(flag) = args.next() {
        if flag == "--diff" {
            let dir = args.next_if(|next| !next.starts_with("--"));
            diff = Some(dir.map(PathBuf::from));
            continue;
        }
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--inputs" | "--set" => {
                if inputs.is_some() {
                    return Err("give one of --inputs and --set, once".to_string());
                }
                inputs = Some(input_dir(&flag, &value()?, sets)?);
            }
            "--compare" => {
                let text = value()?;
                mode = Mode::parse(&text).ok_or_else(|| {
                    format!("--compare must be full, identity or none, not {text}")
                })?;
            }
            "--filter" => filter = Some(value()?),
            "--stages" => stages = Some(PathBuf::from(value()?)),
            "--min-tests" => min_tests = number(&flag, &value()?)?,
            "--expect-false" => expect_false = Some(number(&flag, &value()?)?),
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    let inputs: PathBuf = inputs.ok_or("--inputs or --set is required")?;
    let diff = diff.map(|dir: Option<PathBuf>| dir.unwrap_or_else(|| inputs.clone()));
    Ok(Options {
        inputs,
        mode,
        filter,
        stages,
        min_tests,
        expect_false,
        diff,
    })
}

fn number(flag: &str, text: &str) -> Result<usize, String> {
    text.parse()
        .map_err(|_| format!("{flag} takes a number, not {text}"))
}

/// `emit-vectors <kind> [--set <name>] [--random N --seed S] --out <dir>`.
#[derive(Debug, PartialEq, Eq)]
struct Emit {
    kind: String,
    out: PathBuf,
    set: Option<PathBuf>,
    random: usize,
    seed: u64,
}

fn parse_emit(mut args: impl Iterator<Item = String>, sets: Option<&Path>) -> Result<Emit, String> {
    let kind = args.next().ok_or("emit-vectors takes a kind")?;
    let (mut out, mut set, mut random, mut seed) = (None, None, 0, None);
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--out" => out = Some(PathBuf::from(value()?)),
            "--set" => set = Some(input_dir(&flag, &value()?, sets)?),
            "--random" => random = number(&flag, &value()?)?,
            "--seed" => {
                let text = value()?;
                seed = Some(
                    text.parse()
                        .map_err(|_| format!("--seed takes a number, not {text}"))?,
                );
            }
            _ => return Err(format!("unknown emit-vectors argument {flag}")),
        }
    }
    if random > 0 && seed.is_none() {
        return Err("--random needs --seed".to_string());
    }
    Ok(Emit {
        kind,
        out: out.ok_or("emit-vectors takes --out <dir>")?,
        set,
        random,
        seed: seed.unwrap_or_default(),
    })
}

/// Whether the run passed.
fn run(options: &Options) -> Result<bool, String> {
    let entries = std::fs::read_dir(&options.inputs)
        .map_err(|error| format!("cannot read {}: {error}", options.inputs.display()))?;
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let file_name = entry.file_name().into_string().ok()?;
            Some(file_name.strip_suffix(".bin")?.to_string())
        })
        .filter(|name| {
            options
                .filter
                .as_ref()
                .is_none_or(|filter| name.contains(filter.as_str()))
        })
        .collect();
    names.sort();

    let crypto = crypto::HostCrypto;
    let mut stages = match &options.stages {
        Some(path) => Some(BufWriter::new(
            std::fs::File::create(path)
                .map_err(|error| format!("cannot create {}: {error}", path.display()))?,
        )),
        None => None,
    };
    let mut out = BufWriter::new(std::io::stdout().lock());
    let (mut passed, mut failed, mut expected_false) = (0usize, 0usize, 0usize);
    let mut diffs_compared = 0usize;
    for name in &names {
        let expected = std::fs::read(options.inputs.join(format!("{name}.out"))).ok();
        if expected.as_ref().and_then(|out| out.get(32)) == Some(&0) {
            expected_false += 1;
        }
        let spec_diff = options
            .diff
            .as_ref()
            .and_then(|dir| std::fs::read_to_string(dir.join(format!("{name}.diff"))).ok());
        if spec_diff.is_some() {
            diffs_compared += 1;
        }
        let (verdict, stage) = match std::fs::read(options.inputs.join(format!("{name}.bin"))) {
            Err(error) => (Err(format!("cannot read the input: {error}")), "unreadable"),
            Ok(input) => {
                let mut guest_diff = None;
                let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    stateless::run_with_diff(&input, &crypto, |diff| {
                        if options.diff.is_some() {
                            guest_diff = Some(compare::diff_text(diff));
                        }
                    })
                }));
                match run {
                    Err(_) => (Err("the guest panicked".to_string()), "panic"),
                    Ok((output, stage)) => {
                        let verdict = compare::compare(options.mode, &output, expected.as_deref())
                            .and_then(|()| match options.diff {
                                Some(_) => compare::compare_diff(
                                    guest_diff.as_deref(),
                                    spec_diff.as_deref(),
                                ),
                                None => Ok(()),
                            });
                        (verdict, stage.name())
                    }
                }
            }
        };
        if let Some(stages) = stages.as_mut() {
            writeln!(stages, "{name}\t{stage}")
                .map_err(|error| format!("cannot write the stages file: {error}"))?;
        }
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
        .and_then(|()| match options.diff {
            Some(_) => writeln!(out, "diffs compared={diffs_compared}"),
            None => Ok(()),
        })
        .and_then(|()| out.flush())
        .map_err(|error| format!("cannot write to stdout: {error}"))?;
    if let Some(stages) = stages.as_mut() {
        stages
            .flush()
            .map_err(|error| format!("cannot write the stages file: {error}"))?;
    }

    let mut ok = failed == 0;
    let counted = match options.diff {
        Some(_) => diffs_compared,
        None => total,
    };
    if counted < options.min_tests {
        eprintln!(
            "conformance: {counted} inputs counted, --min-tests {}",
            options.min_tests
        );
        ok = false;
    }
    if let Some(want) = options.expect_false
        && expected_false != want
    {
        eprintln!("conformance: {expected_false} inputs expect false, --expect-false {want}");
        ok = false;
    }
    Ok(ok)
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
    fn set_names_resolve_in_the_sets_dir_and_paths_stay_as_given() {
        let sets = Some(Path::new("/sets"));
        let options = parse(args("--set engine --compare identity"), sets).unwrap();
        assert_eq!(options.inputs, Path::new("/sets/engine"));
        assert_eq!(options.mode, Mode::Identity);
        let bare = parse(args("--inputs inputs"), sets).unwrap();
        assert_eq!(bare.inputs, Path::new("inputs"));
        assert_eq!(bare.mode, Mode::Full);
        let path = parse(args("--set out/vectors/x"), sets).unwrap();
        assert_eq!(path.inputs, Path::new("out/vectors/x"));
        // A set name needs the sets directory; a path does not.
        assert!(parse(args("--set engine"), None).is_err());
        assert_eq!(
            parse(args("--inputs out/x"), None).unwrap().inputs,
            Path::new("out/x")
        );
    }

    #[test]
    fn every_flag_parses() {
        let options = parse(
            args(
                "--inputs /d --compare none --filter abc --stages s.tsv --min-tests 5 \
                 --expect-false 2",
            ),
            Some(Path::new("/c")),
        )
        .unwrap();
        assert_eq!(
            options,
            Options {
                inputs: PathBuf::from("/d"),
                mode: Mode::None,
                filter: Some("abc".to_string()),
                stages: Some(PathBuf::from("s.tsv")),
                min_tests: 5,
                expect_false: Some(2),
                diff: None,
            }
        );
    }

    #[test]
    fn diff_takes_an_optional_directory() {
        let sets = Some(Path::new("/c"));
        let bare = parse(args("--set s --diff --min-tests 3"), sets).unwrap();
        assert_eq!(bare.diff, Some(PathBuf::from("/c/s")));
        assert_eq!(bare.min_tests, 3);
        let at_end = parse(args("--inputs /d --diff"), sets).unwrap();
        assert_eq!(at_end.diff, Some(PathBuf::from("/d")));
        let given = parse(args("--diff /spec --inputs /d"), sets).unwrap();
        assert_eq!(given.diff, Some(PathBuf::from("/spec")));
        assert_eq!(given.inputs, PathBuf::from("/d"));
        assert_eq!(parse(args("--inputs /d"), sets).unwrap().diff, None);
    }

    #[test]
    fn emit_vectors_arguments_parse() {
        let sets = Some(Path::new("/c"));
        let emit = parse_emit(
            args("bpo2-payloads --set p --random 200 --seed 1 --out o/v"),
            sets,
        )
        .unwrap();
        assert_eq!(
            emit,
            Emit {
                kind: "bpo2-payloads".to_string(),
                out: PathBuf::from("o/v"),
                set: Some(PathBuf::from("/c/p")),
                random: 200,
                seed: 1,
            }
        );
        let opcodes = parse_emit(args("opcodes --out d"), sets).unwrap();
        assert_eq!((opcodes.set, opcodes.random), (None, 0));
        for bad in [
            "",
            "opcodes",
            "opcodes --out",
            "bpo2-payloads --random 2 --out d",
            "bpo2-payloads --random x --seed 1 --out d",
            "bpo2-payloads --other --out d",
        ] {
            assert!(parse_emit(args(bad), sets).is_err(), "{bad}");
        }
    }

    #[test]
    fn bad_arguments_are_rejected() {
        let sets = Some(Path::new("/c"));
        for bad in [
            "",
            "--compare full",
            "--set a --inputs b",
            "--set a --compare partial",
            "--set a --min-tests many",
            "--set a --stages",
            "--set",
        ] {
            assert!(parse(args(bad), sets).is_err(), "{bad}");
        }
    }

    #[test]
    fn runs_a_directory_and_applies_the_count_rules() {
        let dir = std::env::temp_dir().join(format!("conformance-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Two inputs that do not decode: the sentinel is their expected output.
        std::fs::write(dir.join("a.bin"), [0x15]).unwrap();
        std::fs::write(dir.join("a.out"), [0u8; 43]).unwrap();
        std::fs::write(dir.join("b.bin"), [0x16, 0x01]).unwrap();
        std::fs::write(dir.join("b.out"), [0u8; 43]).unwrap();
        let options = |mode, min_tests, expect_false| Options {
            inputs: dir.clone(),
            mode,
            filter: None,
            stages: None,
            min_tests,
            expect_false,
            diff: None,
        };
        assert_eq!(run(&options(Mode::Full, 2, Some(2))), Ok(true));
        assert_eq!(run(&options(Mode::Full, 3, None)), Ok(false));
        assert_eq!(run(&options(Mode::Full, 0, Some(1))), Ok(false));
        std::fs::write(dir.join("b.out"), [1u8; 43]).unwrap();
        assert_eq!(run(&options(Mode::Full, 0, None)), Ok(false));
        assert_eq!(run(&options(Mode::None, 0, None)), Ok(true));
        let filtered = Options {
            filter: Some("a".to_string()),
            ..options(Mode::Full, 1, Some(1))
        };
        assert_eq!(run(&filtered), Ok(true));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(run(&options(Mode::Full, 0, None)).is_err());
    }

    #[test]
    fn diff_mode_counts_and_checks_the_inputs_with_a_spec_diff() {
        let dir = std::env::temp_dir().join(format!("conformance-diff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Does not decode, so the guest never reaches the post-state root.
        std::fs::write(dir.join("a.bin"), [0x15]).unwrap();
        std::fs::write(dir.join("a.out"), [0u8; 43]).unwrap();
        let options = |min_tests| Options {
            inputs: dir.clone(),
            mode: Mode::Full,
            filter: None,
            stages: None,
            min_tests,
            expect_false: None,
            diff: Some(dir.clone()),
        };
        assert_eq!(run(&options(0)), Ok(true));
        // The input ran, but no diff was compared.
        assert_eq!(run(&options(1)), Ok(false));
        // A spec diff where the guest stopped earlier fails the input.
        std::fs::write(dir.join("a.diff"), "account 00 deleted\n").unwrap();
        assert_eq!(run(&options(1)), Ok(false));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stages_file_names_each_input_and_its_stage() {
        let dir = std::env::temp_dir().join(format!("conformance-stages-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.bin"), [0x15]).unwrap();
        std::fs::write(dir.join("a.out"), [0u8; 43]).unwrap();
        // Decodes (an empty witness header list), so it stops at the header chain.
        let mut body = vec![0x15, 0x01];
        body.extend(empty_stateless_input());
        std::fs::write(dir.join("b.bin"), &body).unwrap();
        let stages = dir.join("stages.tsv");
        let options = Options {
            inputs: dir.clone(),
            mode: Mode::None,
            filter: None,
            stages: Some(stages.clone()),
            min_tests: 2,
            expect_false: None,
            diff: None,
        };
        assert_eq!(run(&options), Ok(true));
        assert_eq!(
            std::fs::read_to_string(&stages).unwrap(),
            "a\tdecode\nb\theaders\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The canonical SSZ of a `StatelessInput` whose lists, byte lists and fixed fields are
    /// all empty or zero.
    fn empty_stateless_input() -> Vec<u8> {
        let mut payload = vec![0u8; 540];
        for (at, offset) in [(436usize, 540u32), (504, 540), (508, 540), (528, 540)] {
            payload[at..at + 4].copy_from_slice(&offset.to_le_bytes());
        }
        let mut requests = vec![0u8; 20];
        for at in [0usize, 4, 8, 12, 16] {
            requests[at..at + 4].copy_from_slice(&20u32.to_le_bytes());
        }
        let mut request = vec![0u8; 44];
        request[0..4].copy_from_slice(&44u32.to_le_bytes());
        let after_payload = (44 + payload.len()) as u32;
        request[4..8].copy_from_slice(&after_payload.to_le_bytes());
        request[40..44].copy_from_slice(&after_payload.to_le_bytes());
        request.extend(&payload);
        request.extend(&requests);
        let mut witness = vec![0u8; 12];
        for at in [0usize, 4, 8] {
            witness[at..at + 4].copy_from_slice(&12u32.to_le_bytes());
        }
        let mut input = vec![0u8; 16];
        input[0..4].copy_from_slice(&16u32.to_le_bytes());
        input[4..8].copy_from_slice(&((16 + request.len()) as u32).to_le_bytes());
        input.extend(&request);
        input.extend(&witness);
        input
    }
}
