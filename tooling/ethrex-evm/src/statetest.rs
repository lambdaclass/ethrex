//! Geth-compatible `statetest` command backed by LEVM.
//!
//! Runs state-test fixtures the way geth's `evm statetest` does, so that
//! differential fuzzers built around geth's output (goevmlab) can drive ethrex:
//!
//! - With a path (a fixture file, or a directory searched for `.json` files),
//!   it runs every `(fork, post-index)` case and prints one JSON array of
//!   results on stdout.
//! - Without a path it reads fixture paths from stdin, one per line, and runs
//!   each as it arrives, printing that file's results after it (batch mode).
//!   An empty line or end of input stops it.
//!
//! For every case it prints `{"stateRoot": "0x…"}` on stderr. With `--trace`
//! (or the older `--json`), that line is preceded by one EIP-3155 JSON line
//! per opcode and a `{"output":…,"gasUsed":…}` line for the transaction.
//!
//! Fixtures are loaded and executed by `ef_tests-statev2`, the runner behind
//! ethrex's state-test suite. Only forks from the Merge on are supported.

use std::collections::HashMap;
use std::io::{BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};

use clap::{ArgAction, Args};
use ef_tests_statev2::modules::{
    error::RunnerError,
    parser::parse_file,
    statetest::{CaseExecution, execute_case, fork_name},
    types::TestCase,
};
use ethrex_common::{H256, tracing::Eip3155Step, types::Fork, utils::keccak};
use ethrex_levm::{errors::TxResult, opcode_tracer::OpcodeTracerConfig};
use ethrex_rlp::encode::RLPEncode;
use serde::Serialize;

#[derive(Args, Debug)]
pub struct StatetestArgs {
    /// State-test fixture file, or a directory searched for `.json` fixtures.
    /// Without it, fixture paths are read from stdin, one per line.
    pub path: Option<PathBuf>,
    /// Print an opcode trace on stderr.
    #[arg(long)]
    pub trace: bool,
    /// Trace output format. Only `json` (EIP-3155 JSON lines) is supported.
    #[arg(long = "trace.format", default_value = "json")]
    pub trace_format: String,
    /// Leave memory out of the trace.
    #[arg(long = "trace.nomemory", alias = "nomemory", default_value_t = true,
          num_args = 0..=1, require_equals = true, default_missing_value = "true",
          action = ArgAction::Set)]
    pub no_memory: bool,
    /// Leave the stack out of the trace.
    #[arg(long = "trace.nostack", alias = "nostack", default_value_t = false,
          num_args = 0..=1, require_equals = true, default_missing_value = "true",
          action = ArgAction::Set)]
    pub no_stack: bool,
    /// Accepted for compatibility with geth; the JSON trace never carries storage.
    #[arg(long = "trace.nostorage", alias = "nostorage", default_value_t = false,
          num_args = 0..=1, require_equals = true, default_missing_value = "true",
          action = ArgAction::Set)]
    pub no_storage: bool,
    /// Leave return data out of the trace (it is then printed as `0x`).
    #[arg(long = "trace.noreturndata", alias = "noreturndata", default_value_t = true,
          num_args = 0..=1, require_equals = true, default_missing_value = "true",
          action = ArgAction::Set)]
    pub no_return_data: bool,
    /// Same as `--trace --trace.format=json` (geth's older spelling).
    #[arg(long)]
    pub json: bool,
    /// Only run the cases for this fork (as the fixture names it, e.g. `Prague`).
    #[arg(long = "statetest.fork")]
    pub fork: Option<String>,
    /// Only run the case at this position in the test's whole post list, counted across forks
    /// as geth's `Subtests()` flattens it. Both tools walk the forks in hash-map order (and
    /// ethrex drops pre-Merge ones), so the index names the same case only in a fixture with
    /// one fork, which is how goevmlab-check splits them.
    #[arg(long = "statetest.index")]
    pub index: Option<usize>,
}

/// One entry of the stdout report, shaped like geth's `testResult`.
#[derive(Serialize)]
struct TestResult {
    name: String,
    pass: bool,
    #[serde(rename = "stateRoot")]
    state_root: String,
    fork: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// The per-transaction line geth's JSON tracer prints when the call ends.
#[derive(Serialize)]
struct EndLine {
    output: String,
    #[serde(rename = "gasUsed")]
    gas_used: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub fn run(args: StatetestArgs) -> Result<(), String> {
    let tracer = tracer_config(&args)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(|e| format!("failed to start runtime: {e}"))?;

    if let Some(path) = &args.path {
        let mut results = Vec::new();
        for file in collect_files(path)? {
            results.extend(runtime.block_on(run_file(&file, &args, tracer.as_ref()))?);
        }
        return report(&results);
    }

    // Batch mode: fixture paths on stdin, results after each one.
    for line in std::io::stdin().lock().lines() {
        let line = line.map_err(|e| format!("failed to read stdin: {e}"))?;
        if line.is_empty() {
            break;
        }
        let results = runtime.block_on(run_file(Path::new(&line), &args, tracer.as_ref()))?;
        report(&results)?;
    }
    Ok(())
}

/// The opcode tracer configuration the flags ask for, `None` without tracing.
fn tracer_config(args: &StatetestArgs) -> Result<Option<OpcodeTracerConfig>, String> {
    if !args.trace && !args.json {
        return Ok(None);
    }
    if args.trace && args.trace_format != "json" {
        return Err(format!(
            "unknown trace format: {:?} (only json is supported)",
            args.trace_format
        ));
    }
    Ok(Some(OpcodeTracerConfig {
        disable_stack: args.no_stack,
        enable_memory: !args.no_memory,
        // geth's JSON tracer never prints storage; neither do we.
        disable_storage: true,
        enable_return_data: !args.no_return_data,
        limit: 0,
    }))
}

/// `path` itself when it is a file, else every `.json` file under it, sorted.
fn collect_files(path: &Path) -> Result<Vec<PathBuf>, String> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut files = Vec::new();
    let mut dirs = vec![path.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|e| format!("failed to read {}: {e}", dir.display()))?;
        for entry in entries {
            let entry_path = entry
                .map_err(|e| format!("failed to read {}: {e}", dir.display()))?
                .path();
            // Like geth's `filepath.Walk`, do not descend into symlinked directories: a
            // link to an ancestor would run its fixtures again, or forever.
            let is_link = std::fs::symlink_metadata(&entry_path)
                .map_err(|e| format!("failed to read {}: {e}", entry_path.display()))?
                .file_type()
                .is_symlink();
            if entry_path.is_dir() {
                if !is_link {
                    dirs.push(entry_path);
                }
            } else if entry_path.extension().is_some_and(|ext| ext == "json") {
                files.push(entry_path);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// Runs every selected case of one fixture file, streaming its trace and
/// state root to stderr, and returns the results for the stdout report.
async fn run_file(
    path: &Path,
    args: &StatetestArgs,
    tracer: Option<&OpcodeTracerConfig>,
) -> Result<Vec<TestResult>, String> {
    let tests = parse_file(&path.to_path_buf(), false).map_err(|e| runner_error(&e))?;
    // The fixture parser keeps only the forks ethrex runs (the Merge on). geth
    // would still report the others; failing loudly is better than printing no
    // state root, which would leave a batch-mode caller waiting forever.
    if tests.iter().all(|test| test.test_cases.is_empty()) {
        return Err(format!(
            "{}: no test cases for a supported fork (ethrex runs Merge and later)",
            path.display()
        ));
    }

    let keys = post_fork_keys(path)?;
    let mut results = Vec::new();
    let mut stderr = BufWriter::new(std::io::stderr().lock());
    for test in &tests {
        let test_keys = keys.get(&test.name).map(Vec::as_slice).unwrap_or_default();
        // Position of the case in the test's flattened post list, as geth counts it.
        for (index, test_case) in test.test_cases.iter().enumerate() {
            let fork = fork_label(test_case.fork, test_keys);
            if args.index.is_some_and(|want| want != index)
                || args
                    .fork
                    .as_ref()
                    .is_some_and(|want| !fork_selected(want, test_case.fork, &fork))
            {
                continue;
            }
            let execution = execute_case(test, test_case, tracer.cloned())
                .await
                .map_err(|e| format!("{}: {}: {}", path.display(), test.name, runner_error(&e)))?;
            write_case_output(&mut stderr, &execution, test_case.fork, tracer.is_some())
                .map_err(|e| format!("failed to write to stderr: {e}"))?;
            let error = check(test_case, &execution);
            results.push(TestResult {
                name: test.name.clone(),
                pass: error.is_none(),
                state_root: format!("{:#x}", execution.state_root),
                fork,
                error,
            });
        }
    }
    Ok(results)
}

/// Writes one case's trace (if traced), its opcodes named at `fork`, end line and state
/// root, then flushes so a batch-mode reader sees the whole case before the next path is
/// read.
fn write_case_output(
    out: &mut impl Write,
    execution: &CaseExecution,
    fork: Fork,
    traced: bool,
) -> std::io::Result<()> {
    if traced {
        for step in &execution.steps {
            serde_json::to_writer(&mut *out, &Eip3155Step(step, fork))?;
            out.write_all(b"\n")?;
        }
        // geth prints this line only for transactions that ran.
        if let Ok(report) = &execution.outcome {
            let end = EndLine {
                output: hex::encode(&report.output),
                gas_used: format!("{:#x}", report.gas_used),
                error: match &report.result {
                    TxResult::Success => None,
                    TxResult::Revert(err) => Some(err.to_string()),
                },
            };
            serde_json::to_writer(&mut *out, &end)?;
            out.write_all(b"\n")?;
        }
    }
    writeln!(out, "{}", stateroot_line(&execution.state_root))?;
    out.flush()
}

/// The `stateRoot` line exactly as geth prints it, with a space after the colon:
/// goevmlab's geth-style parsers search for the bytes `"stateRoot": "`.
fn stateroot_line(root: &H256) -> String {
    format!("{{\"stateRoot\": \"{root:#x}\"}}")
}

/// Why a case fails, in geth's words, or `None` when it passes.
fn check(test_case: &TestCase, execution: &CaseExecution) -> Option<String> {
    let post = &test_case.post;
    match (&execution.outcome, &post.expected_exceptions) {
        (Err(reason), None) => Some(format!("unexpected error: {reason}")),
        (Err(_), Some(_)) => (!post.hash.is_zero() && post.hash != execution.state_root).then(|| {
            format!(
                "post-state root does not match the pre-state root, indicates an error in the test: got {:x}, want {:x}",
                execution.state_root, post.hash
            )
        }),
        (Ok(_), Some(expected)) => Some(format!("expected error {expected:?}, got no error")),
        (Ok(report), None) => {
            if execution.state_root != post.hash {
                return Some(format!(
                    "post state root mismatch: got {:x}, want {:x}",
                    execution.state_root, post.hash
                ));
            }
            let mut encoded = Vec::new();
            report.logs.encode(&mut encoded);
            let logs = keccak(encoded);
            (logs != post.logs).then(|| {
                format!(
                    "post state logs hash mismatch: got {logs:x}, want {:x}",
                    post.logs
                )
            })
        }
    }
}

/// Prints the results as geth does: an indented JSON array on stdout.
fn report(results: &[TestResult]) -> Result<(), String> {
    let json = serde_json::to_string_pretty(results)
        .map_err(|e| format!("failed to serialize results: {e}"))?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{json}")
        .and_then(|()| stdout.flush())
        .map_err(|e| format!("failed to write to stdout: {e}"))
}

fn runner_error(err: &RunnerError) -> String {
    match err {
        RunnerError::ParseFixture { path, source } => {
            format!("unable to read test file {}: {source}", path.display())
        }
        other => format!("{other:?}"),
    }
}

/// The `post` fork names of each test in a fixture file, as the file spells
/// them: geth reports and filters cases by these, and the Merge has two
/// (`Paris` and `Merge`) that parse to the same fork.
fn post_fork_keys(path: &Path) -> Result<HashMap<String, Vec<String>>, String> {
    #[derive(serde::Deserialize)]
    struct RawTest {
        #[serde(default)]
        post: HashMap<String, serde::de::IgnoredAny>,
    }
    let data =
        std::fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let tests: HashMap<String, RawTest> = serde_json::from_slice(&data)
        .map_err(|e| format!("failed to parse {}: {e}", path.display()))?;
    Ok(tests
        .into_iter()
        .map(|(name, test)| (name, test.post.into_keys().collect()))
        .collect())
}

/// The fork name of a case as its fixture spells it, falling back to ethrex's
/// name when the fixture's key can't be told apart.
fn fork_label(fork: Fork, keys: &[String]) -> String {
    let name = fork_name(fork);
    if fork == Fork::Paris {
        for alias in MERGE_NAMES {
            if keys.iter().any(|key| key == alias) {
                return alias.to_string();
            }
        }
    }
    name
}

/// The two names state tests use for the Merge.
const MERGE_NAMES: [&str; 2] = ["Paris", "Merge"];

/// Whether `--statetest.fork <want>` selects a case of `fork`, spelled `label`
/// in its fixture. Either name of the Merge selects it.
fn fork_selected(want: &str, fork: Fork, label: &str) -> bool {
    want == label || (fork == Fork::Paris && MERGE_NAMES.contains(&want))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_cases_keep_the_fixture_fork_name() {
        let keys = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(fork_label(Fork::Paris, &keys(&["Paris"])), "Paris");
        assert_eq!(fork_label(Fork::Paris, &keys(&["Merge"])), "Merge");
        assert_eq!(fork_label(Fork::Osaka, &keys(&["Osaka"])), "Osaka");
        for want in ["Paris", "Merge"] {
            assert!(fork_selected(want, Fork::Paris, "Paris"));
            assert!(fork_selected(want, Fork::Paris, "Merge"));
        }
        assert!(!fork_selected("Shanghai", Fork::Paris, "Paris"));
        assert!(fork_selected("Osaka", Fork::Osaka, "Osaka"));
        assert!(!fork_selected("Merge", Fork::Osaka, "Osaka"));
    }

    #[cfg(unix)]
    #[test]
    fn directory_scan_skips_symlinked_directories() {
        let root = std::env::temp_dir().join(format!("ethrex-evm-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.json"), "{}").unwrap();
        std::fs::write(root.join("sub/b.json"), "{}").unwrap();
        // A link back to the root: following it would list every file again, forever.
        std::os::unix::fs::symlink(&root, root.join("sub/loop")).unwrap();
        let files = collect_files(&root);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            files.unwrap(),
            vec![root.join("a.json"), root.join("sub/b.json")]
        );
    }

    #[test]
    fn stateroot_line_matches_geth_bytes() {
        // goevmlab's geth parser looks for `"stateRoot": "` and takes 66 bytes after it.
        let line = stateroot_line(&H256::from_low_u64_be(1));
        assert_eq!(
            line,
            format!("{{\"stateRoot\": \"0x{}1\"}}", "0".repeat(63)),
            "line must match geth's `{{\"stateRoot\": \"%#x\"}}`"
        );
    }

    #[test]
    fn geth_style_bool_flags_parse() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            args: StatetestArgs,
        }
        let cli = Cli::try_parse_from([
            "statetest",
            "--trace",
            "--trace.format=json",
            "--trace.nomemory=true",
            "--trace.noreturndata=false",
            "--trace.nostack",
            "file.json",
        ])
        .expect("geth's goevmlab flags must parse");
        assert!(cli.args.trace && cli.args.no_memory && cli.args.no_stack);
        assert!(!cli.args.no_return_data);
        assert_eq!(cli.args.path.as_deref(), Some(Path::new("file.json")));

        let defaults = Cli::try_parse_from(["statetest"]).expect("no args is batch mode");
        assert!(defaults.args.path.is_none());
        assert!(defaults.args.no_memory && defaults.args.no_return_data);
        assert!(!defaults.args.no_stack);
    }
}
