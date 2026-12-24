//! Run `blockchain_test_engine` and `blockchain_test_engine_x` fixtures through ethrex's
//! Engine API handlers, in process: each payload goes to `engine_newPayloadV<n>` and each
//! forkchoice update to `engine_forkchoiceUpdatedV<n>`, at the versions the fixture names.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use clap::Parser;
use ef_tests_engine::{
    EngineApiHarness, EngineFixtureFile, EngineXFixtureFile, FixtureFailure, PreAllocGroup,
    Rejection, RunOptions, pre_alloc_dir, run_engine_x_fixture, run_fixture, start_group_client,
};
use ef_tests_runners::{
    FixtureResult, RunnerArgs, collect_json_files, install_bal_report, report, run_files,
    runner_error,
};
use serde::de::DeserializeOwned;

#[derive(Parser, Debug)]
#[command(
    name = "ethrex-enginetest",
    version,
    about = "Run blockchain_test_engine and blockchain_test_engine_x fixtures through ethrex's Engine API"
)]
struct Cli {
    #[command(flatten)]
    runner: RunnerArgs,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    install_bal_report(&cli.runner);
    let started = Instant::now();
    let rt = tokio::runtime::Runtime::new().expect("failed to build the tokio runtime");
    let files = match collect_json_files(cli.runner.fixture_paths()) {
        Ok(files) => files,
        Err(errors) => {
            for e in errors {
                eprintln!("error: {e}");
            }
            return runner_error();
        }
    };
    let outcome = run_files(&files, cli.runner.workers, |file| {
        run_file(file, &cli.runner, &rt)
    });
    report(&outcome, cli.runner.json, started)
}

fn run_file(
    file: &Path,
    args: &RunnerArgs,
    rt: &tokio::runtime::Runtime,
) -> Result<Vec<FixtureResult>, String> {
    let opts = RunOptions {
        bal_parallel_exec: !args.bal_sequential,
        precompile_cache: !args.no_precompile_cache,
        check_exception_names: false,
        ..RunOptions::from_env()
    };
    if let Some(groups_dir) = pre_alloc_dir(file) {
        return run_engine_x_file(file, &groups_dir, args, &opts, rt);
    }
    let fixtures: EngineFixtureFile = read_json(file)?;
    let mut results = Vec::new();
    for (name, fixture) in fixtures.iter().filter(|(name, _)| args.selects(name)) {
        let mut rejections = Vec::new();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            rt.block_on(run_fixture(name, fixture, &opts, &mut rejections))
        }));
        results.extend(result(name, &fixture.network, outcome, rejections));
    }
    Ok(results)
}

/// A client with the genesis of a pre-allocation group, which runs that group's fixtures.
struct GroupClient {
    group_file: PathBuf,
    config: String,
    group: PreAllocGroup,
    /// `None` until a fixture needs it, and after one that failed: it may have left the
    /// client in any state.
    harness: Option<EngineApiHarness>,
}

/// How many clients a worker keeps.
const CLIENTS_PER_WORKER: usize = 4;

thread_local! {
    /// The clients the worker used last, the most recent one at the end. Most fixtures of a
    /// fork, in thousands of files, share one group whose genesis takes far longer to build
    /// than they take to run.
    static CLIENTS: RefCell<Vec<GroupClient>> = const { RefCell::new(Vec::new()) };
}

/// Run the fixtures of an `engine_x` file, each on the worker's client for its group.
fn run_engine_x_file(
    file: &Path,
    groups_dir: &Path,
    args: &RunnerArgs,
    opts: &RunOptions,
    rt: &tokio::runtime::Runtime,
) -> Result<Vec<FixtureResult>, String> {
    let fixtures: EngineXFixtureFile = read_json(file)?;
    let mut results = Vec::new();
    for (name, fixture) in fixtures.iter().filter(|(name, _)| args.selects(name)) {
        let group_file = groups_dir.join(format!("{}.json", fixture.pre_hash));
        let config = fixture.config.to_string();
        let kept = CLIENTS.with_borrow_mut(|clients| {
            let found = |c: &GroupClient| c.group_file == group_file && c.config == config;
            clients.iter().position(found).map(|i| clients.remove(i))
        });
        let mut client = match kept {
            Some(client) => client,
            None => GroupClient {
                group: read_json(&group_file)
                    .map_err(|e| format!("{}: {e}", group_file.display()))?,
                group_file,
                config,
                harness: None,
            },
        };

        let mut rejections = Vec::new();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            rt.block_on(async {
                let group = &client.group;
                let harness = match &mut client.harness {
                    Some(harness) => harness,
                    None => client
                        .harness
                        .insert(start_group_client(group, &fixture.config, opts).await?),
                };
                run_engine_x_fixture(harness, group, name, fixture, opts, &mut rejections).await
            })
        }));
        if !matches!(outcome, Ok(Ok(()))) {
            client.harness = None;
        }
        results.extend(result(name, &fixture.network, outcome, rejections));

        CLIENTS.with_borrow_mut(|clients| {
            clients.push(client);
            if clients.len() > CLIENTS_PER_WORKER {
                clients.remove(0);
            }
        });
    }
    Ok(results)
}

fn read_json<T: DeserializeOwned>(file: &Path) -> Result<T, String> {
    std::fs::read_to_string(file)
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
}

/// The result of a fixture, or `None` when it was skipped.
fn result(
    name: &str,
    network: &str,
    outcome: std::thread::Result<Result<(), FixtureFailure>>,
    rejections: Vec<Rejection>,
) -> Option<FixtureResult> {
    let outcome = match outcome {
        Ok(Err(failure)) if failure.is_skip() => return None,
        Ok(result) => Ok(result.map_err(|failure| failure.to_string())),
        Err(panic) => Err(panic),
    };
    Some(FixtureResult::from_outcome(
        name.to_string(),
        network.to_string(),
        outcome,
        rejections.into_iter().map(Into::into).collect(),
    ))
}
