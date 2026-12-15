//! What geth's `evm t8n` and the spec's t8n share: a scratch directory with the inputs, a
//! bounded subprocess, and the reading of `result.json` (the block access list included) and
//! the post-state `alloc`.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use primitives::{Address, B256};

use super::Error;
use crate::bal::{self, Bal};
use crate::case::{
    Case, World, parse_address, parse_b256, parse_bytes, parse_u64, world_from_alloc,
};
use crate::json::Json;
use crate::outcome::{Log, Outcome, Status};

/// A t8n run that takes longer than this is a failure, not a verdict.
const TIMEOUT: Duration = Duration::from_secs(120);

/// A directory of its own for one run, removed when dropped.
pub struct Scratch {
    pub path: PathBuf,
}

impl Scratch {
    pub fn new(tool: &str) -> Result<Self, Error> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "fuzz-diff-{tool}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(path.join("out"))
            .map_err(|error| Error::Failed(format!("scratch dir: {error}")))?;
        Ok(Self { path })
    }

    pub fn write(&self, name: &str, text: &str) -> Result<(), Error> {
        std::fs::write(self.path.join(name), text)
            .map_err(|error| Error::Failed(format!("write {name}: {error}")))
    }

    pub fn read_json(&self, name: &str) -> Result<Json, Error> {
        let text = std::fs::read_to_string(self.path.join(name))
            .map_err(|error| Error::Failed(format!("read {name}: {error}")))?;
        Json::parse(&text).map_err(|error| Error::Failed(format!("parse {name}: {error}")))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Runs `command` in `scratch` to completion; its output goes to files there.
pub fn run(command: Command, scratch: &Scratch) -> Result<(), Error> {
    run_for(command, scratch, TIMEOUT)
}

/// [`run`], failing the run after `timeout` instead.
pub fn run_for(mut command: Command, scratch: &Scratch, timeout: Duration) -> Result<(), Error> {
    let stdout = std::fs::File::create(scratch.path.join("stdout.txt"))
        .map_err(|error| Error::Failed(format!("stdout: {error}")))?;
    let stderr = std::fs::File::create(scratch.path.join("stderr.txt"))
        .map_err(|error| Error::Failed(format!("stderr: {error}")))?;
    let mut child = command
        .current_dir(&scratch.path)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .map_err(|error| Error::Failed(format!("spawn: {error}")))?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::Failed(format!("timed out after {timeout:?}")));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(1)),
            Err(error) => return Err(Error::Failed(format!("wait: {error}"))),
        }
    };
    if !status.success() {
        let stderr = std::fs::read_to_string(scratch.path.join("stderr.txt")).unwrap_or_default();
        let tail: String = stderr
            .lines()
            .filter(|line| !line.contains("INFO"))
            .rev()
            .take(5)
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(Error::Failed(format!("exit {status}: {tail}")));
    }
    Ok(())
}

fn hex_u64(value: Option<&Json>) -> Option<u64> {
    value.and_then(Json::as_str).and_then(parse_u64)
}

/// The outcome of the case's one transaction from t8n's `result.json` and post `alloc`, the
/// accounts in `ignore` left out. t8n reports no return data, no halt kind (a failed receipt
/// says reverted or halted) and only the block's `max(regular, state)` gas.
pub fn outcome(
    case: &Case,
    result: &Json,
    alloc: &Json,
    ignore: &[Address],
) -> Result<Outcome, Error> {
    let mut post: World = world_from_alloc(alloc).map_err(Error::Failed)?;
    for address in ignore {
        post.remove(address);
    }
    let rejected = result
        .get("rejected")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .any(|entry| {
            hex_u64(entry.get("index")) == Some(0)
                || entry.get("index").and_then(Json::as_u64) == Some(0)
        });
    if rejected {
        let mut outcome = Outcome::rejected(&case.pre);
        outcome.post = post;
        outcome.block_regular_gas = None;
        outcome.block_state_gas = None;
        outcome.output = None;
        return Ok(outcome);
    }
    let receipt = result
        .get("receipts")
        .and_then(Json::as_array)
        .and_then(|receipts| receipts.first())
        .ok_or_else(|| Error::Failed("no receipt and no rejection".into()))?;
    let status = match receipt.get("status").and_then(Json::as_str) {
        Some("0x1") | Some("0x01") => Status::Success,
        Some("0x0") | Some("0x00") | Some("0x") => Status::Failed,
        other => return Err(Error::Failed(format!("receipt status {other:?}"))),
    };
    let gas_used = hex_u64(receipt.get("gasUsed"))
        .or_else(|| hex_u64(receipt.get("cumulativeGasUsed")))
        .ok_or_else(|| Error::Failed("receipt gas".into()))?;
    let block_gas =
        hex_u64(result.get("gasUsed")).ok_or_else(|| Error::Failed("block gas".into()))?;
    let mut logs = Vec::new();
    for log in receipt
        .get("logs")
        .and_then(Json::as_array)
        .unwrap_or_default()
    {
        let address = log
            .get("address")
            .and_then(Json::as_str)
            .and_then(parse_address)
            .ok_or_else(|| Error::Failed("log address".into()))?;
        let topics = log
            .get("topics")
            .and_then(Json::as_array)
            .unwrap_or_default()
            .iter()
            .map(|topic| topic.as_str().and_then(parse_b256))
            .collect::<Option<Vec<B256>>>()
            .ok_or_else(|| Error::Failed("log topics".into()))?;
        let data = log
            .get("data")
            .and_then(Json::as_str)
            .and_then(parse_bytes)
            .ok_or_else(|| Error::Failed("log data".into()))?;
        logs.push(Log {
            address,
            topics,
            data,
        });
    }
    Ok(Outcome {
        status,
        gas_used,
        block_regular_gas: None,
        block_state_gas: None,
        block_gas,
        output: None,
        logs,
        post,
        bal: None,
    })
}

/// The block access list of a whole block's `result.json` without `ignore`, the accounts only
/// the block's system calls touch.
pub fn block_access_list(result: &Json, ignore: &[Address]) -> Result<Bal, Error> {
    let encoded = result
        .get("blockAccessList")
        .and_then(Json::as_str)
        .and_then(parse_bytes)
        .ok_or_else(|| Error::Failed("no blockAccessList in the result".into()))?;
    let list = bal::decode(&encoded).map_err(|error| Error::Failed(format!("bal: {error}")))?;
    Ok(list.without(ignore))
}
