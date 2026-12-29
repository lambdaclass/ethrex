//! Ask consensus whether an execution block is finalized. The snapshot host suggests the block,
//! so nothing here may treat the header's contents as more than a question.
use super::source::{FetchError, client, is_loopback, read_body_until, time_left};
use anyhow::{Context, Result, bail, ensure};
use ethrex_common::{H256, types::BlockHeader};
use reqwest::{StatusCode, Url, blocking::Client};
use serde_json::Value;
use std::time::Instant;

const MAX_RESPONSE: u64 = 64 * 1024 * 1024;
/// Consecutive missed slots to look past for the block that proves a payload was delivered.
const MAX_MISSED_SLOTS: u64 = 64;

/// What consensus says about a block hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answer {
    Finalized,
    NotFinalized,
    /// Consensus knows another block, or none with a delivered payload, at that slot.
    Wrong(String),
    /// Consensus has no block at that slot.
    Unknown,
}

pub(crate) struct BeaconNode {
    client: Client,
    base: Url,
    /// Nothing may take longer.
    until: Option<Instant>,
}

/// Every node must confirm. Nodes that contradict each other are an error, and a node that knows
/// the block to be wrong is heard whatever the others say.
pub(crate) fn ask_all(nodes: &[BeaconNode], header: &BlockHeader, hash: H256) -> Result<Answer> {
    let mut answers = Vec::new();
    for node in nodes {
        let answer = node.ask(header, hash);
        answers.push(answer.with_context(|| format!("beacon node {}", node.name()))?);
    }
    if let Some(Answer::Wrong(why)) = answers.iter().find(|a| matches!(a, Answer::Wrong(_))) {
        ensure!(
            !answers.contains(&Answer::Finalized),
            "beacon nodes disagree about block {hash:#x}: {why}"
        );
        return Ok(Answer::Wrong(why.clone()));
    }
    let doubt = answers.iter().position(|a| *a != Answer::Finalized);
    let index = doubt.unwrap_or(0);
    ensure!(index < answers.len(), "no beacon node");
    Ok(answers.swap_remove(index))
}

impl BeaconNode {
    pub(crate) fn new(url: &str, allow_insecure: bool) -> Result<Self> {
        let base = Url::parse(url).context("invalid beacon node URL")?;
        ensure!(
            matches!(base.scheme(), "https" | "http") && base.has_host(),
            "the beacon node URL must be an http or https address"
        );
        ensure!(
            base.scheme() == "https" || is_loopback(&base) || allow_insecure,
            "the beacon node is the trust anchor, so plain http to another machine needs --allow-insecure-beacon"
        );
        Ok(Self {
            client: client(&base)?,
            base,
            until: None,
        })
    }

    pub(crate) fn set_deadline(&mut self, until: Instant) {
        self.until = Some(until);
    }

    /// The host only. Provider addresses often hold a secret.
    fn name(&self) -> &str {
        self.base.host_str().unwrap_or("?")
    }

    fn get(&self, path: &str) -> Result<(StatusCode, Option<Value>)> {
        let mut url = self.base.clone();
        url.set_path(&format!(
            "{}/{path}",
            self.base.path().trim_end_matches('/')
        ));
        for attempt in 0.. {
            let time = time_left(self.until).with_context(|| format!("GET /{path}"))?;
            let mut request = self
                .client
                .get(url.clone())
                .header("accept", "application/json");
            if self.until.is_some() {
                // For the whole answer. Otherwise a slow one may go on for as long as it moves.
                request = request.timeout(time);
            }
            let result = request
                .send()
                .map_err(|err| FetchError::retry(err.without_url()))
                .and_then(|response| {
                    let status = response.status();
                    if status == StatusCode::OK {
                        let body = read_body_until(response, MAX_RESPONSE, self.until)?;
                        let value = serde_json::from_slice(&body)
                            .map_err(|err| FetchError::fatal(format!("malformed answer: {err}")))?;
                        Ok((status, Some(value)))
                    } else if status == StatusCode::TOO_MANY_REQUESTS {
                        Err(FetchError::retry("too many requests"))
                    } else {
                        Ok((status, None))
                    }
                });
            match result {
                Ok(answer) => return Ok(answer),
                Err(err) if err.retry && attempt < 3 && self.until.is_none() => {
                    std::thread::sleep(std::time::Duration::from_secs(1 << attempt));
                }
                Err(err) => return Err(err).with_context(|| format!("GET /{path}")),
            }
        }
        unreachable!("the loop returns")
    }

    fn data(&self, path: &str) -> Result<Value> {
        let (status, body) = self.get(path)?;
        let body = body.with_context(|| format!("GET /{path} answered {status}"))?;
        body.get("data")
            .cloned()
            .with_context(|| format!("GET /{path}: no data"))
    }

    /// Genesis time in seconds and slot duration in milliseconds.
    fn clock(&self) -> Result<(u64, u64)> {
        let genesis = self.data("eth/v1/beacon/genesis")?;
        let genesis = number(&genesis["genesis_time"]).context("no genesis time")?;
        let spec = self.data("eth/v1/config/spec")?;
        let millis = number(&spec["SLOT_DURATION_MS"]);
        let seconds = number(&spec["SECONDS_PER_SLOT"]).map(|secs| secs.saturating_mul(1_000));
        ensure!(
            millis.is_none() || seconds.is_none() || millis == seconds,
            "contradictory slot durations"
        );
        let slot = millis.or(seconds).context("no slot duration")?;
        ensure!(slot > 0, "no slot duration");
        Ok((genesis, slot))
    }

    /// When the newest finalized slot began.
    pub(crate) fn finalized_time(&self) -> Result<u64> {
        let header = self.data("eth/v1/beacon/headers/finalized")?;
        let slot = number(&header["header"]["message"]["slot"]).context("no finalized slot")?;
        let (genesis, millis) = self.clock()?;
        slot.checked_mul(millis)
            .and_then(|elapsed| genesis.checked_add(elapsed / 1_000))
            .context("impossible finalized slot")
    }

    fn slot_of(&self, timestamp: u64) -> Result<Option<u64>> {
        let (genesis, slot) = self.clock()?;
        Ok(timestamp
            .checked_sub(genesis)
            .and_then(|secs| secs.checked_mul(1_000))
            .filter(|elapsed| elapsed.is_multiple_of(slot))
            .map(|elapsed| elapsed / slot))
    }

    /// The beacon block at `slot` and whether it is finalized, or `None` if there is none.
    fn block(&self, slot: u64) -> Result<Option<(Value, bool)>> {
        // Clients can answer the blinded form without the payload, which some of them only keep
        // in the execution client. It ends with Fulu.
        let (status, blinded) = self.get(&format!("eth/v1/beacon/blinded_blocks/{slot}"))?;
        let response = match blinded {
            Some(response) => response,
            None => {
                let (full_status, full) = self.get(&format!("eth/v2/beacon/blocks/{slot}"))?;
                match full {
                    Some(response) => response,
                    None if full_status == StatusCode::NOT_FOUND => return Ok(None),
                    None => bail!("block at slot {slot}: answered {status} and {full_status}"),
                }
            }
        };
        let finalized = response["finalized"].as_bool().unwrap_or(false);
        let block = response["data"]["message"].clone();
        ensure!(
            number(&block["slot"]) == Some(slot),
            "answered another slot than {slot}"
        );
        Ok(Some((block["body"].clone(), finalized)))
    }

    pub(crate) fn ask(&self, header: &BlockHeader, hash: H256) -> Result<Answer> {
        let Some(slot) = self.slot_of(header.timestamp)? else {
            return Ok(Answer::Wrong("its timestamp is not at a slot".into()));
        };
        let Some((body, finalized)) = self.block(slot)? else {
            return Ok(Answer::Unknown);
        };
        let payload = ["execution_payload_header", "execution_payload"]
            .iter()
            .find_map(|name| body.get(*name));
        if let Some(payload) = payload {
            if hash_field(&payload["block_hash"])? != hash {
                return Ok(Answer::Wrong(format!("slot {slot} holds another block")));
            }
            // Implied by the hash. A mismatch means one side is broken.
            ensure!(
                number(&payload["block_number"]) == Some(header.number)
                    && hash_field(&payload["state_root"])? == header.state_root,
                "the beacon node's payload for {hash:#x} contradicts the block's header"
            );
            return Ok(if finalized {
                Answer::Finalized
            } else {
                Answer::NotFinalized
            });
        }
        let bid = |body: &Value, field: &str| -> Result<H256> {
            hash_field(&body["signed_execution_payload_bid"]["message"][field])
                .context("unsupported beacon block format")
        };
        if bid(&body, "block_hash")? != hash {
            return Ok(Answer::Wrong(format!("slot {slot} holds another block")));
        }
        if !finalized {
            return Ok(Answer::NotFinalized);
        }
        // From Gloas on this is only a promise. The next block says whether it was kept.
        for next in slot + 1..=slot + MAX_MISSED_SLOTS {
            let Some((body, finalized)) = self.block(next)? else {
                continue;
            };
            return Ok(if !finalized {
                Answer::NotFinalized
            } else if bid(&body, "parent_block_hash")? == hash {
                Answer::Finalized
            } else {
                Answer::Wrong(format!(
                    "the payload promised at slot {slot} is not in the chain"
                ))
            });
        }
        Ok(Answer::NotFinalized)
    }
}

/// The API writes integers as decimal strings.
fn number(value: &Value) -> Option<u64> {
    value.as_str()?.parse().ok()
}

fn hash_field(value: &Value) -> Result<H256> {
    let text = value.as_str().context("missing hash")?;
    let bytes = hex::decode(text.strip_prefix("0x").context("hash without 0x")?)?;
    ensure!(bytes.len() == 32, "hash of {} bytes", bytes.len());
    Ok(H256::from_slice(&bytes))
}
