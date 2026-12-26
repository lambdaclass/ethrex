// The behaviour of the filtering endpoints is based on:
// - Manually testing the behaviour deploying contracts on the Sepolia test network.
// - Go-Ethereum, specifically: https://github.com/ethereum/go-ethereum/blob/368e16f39d6c7e5cce72a92ec289adbfbaed4854/eth/filters/filter.go
// - Ethereum's reference: https://ethereum.org/en/developers/docs/apis/json-rpc/#eth_newfilter
use crate::{
    cache::{BlockLogSummary, LogFingerprint, RpcResultCache, join_json_array, map_each_in_order},
    eth::block::{ensure_history_retained, ensure_receipts_retained, run_scan},
    response::RpcOutput,
    rpc::{RawRpcHandler, RpcApiContext, RpcHandler},
    types::{
        block_identifier::{BlockIdentifier, BlockTag},
        receipt::RpcLog,
    },
    utils::RpcErr,
};
use ethereum_types::{Bloom, BloomInput};
use ethrex_common::{
    H160, H256,
    types::{BlockBody, BlockHash, BlockHeader, BlockNumber, Log, Receipt},
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{Store, error::StoreError};
use serde::{
    Deserialize, Deserializer,
    de::{DeserializeSeed, IgnoredAny, SeqAccess, Visitor, value::StrDeserializer},
};
use serde_json::{Value, value::RawValue};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Deserialize, Debug, Clone)]
#[serde(untagged)]
pub enum AddressFilter {
    Single(H160),
    Many(Vec<H160>),
}

impl AsRef<[H160]> for AddressFilter {
    fn as_ref(&self) -> &[H160] {
        match self {
            AddressFilter::Single(address) => std::slice::from_ref(address),
            AddressFilter::Many(addresses) => addresses.as_ref(),
        }
    }
}

#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum TopicFilter {
    Topic(Option<H256>),
    Topics(Vec<Option<H256>>),
}

#[derive(Debug, Clone)]
pub struct LogsFilter {
    /// The oldest block from which to start
    /// retrieving logs.
    /// Will default to `latest` if not provided.
    pub from_block: BlockIdentifier,
    /// Up to which block to stop retrieving logs.
    /// Will default to `latest` if not provided.
    pub to_block: BlockIdentifier,
    /// Restricts the filter to a single block, by hash. The spec defines this as
    /// an alternative to the `fromBlock`/`toBlock` range, so the two forms are
    /// mutually exclusive and this one takes precedence when present.
    pub block_hash: Option<H256>,
    /// The addresses from where the logs origin from.
    pub address_filters: Option<AddressFilter>,
    /// Which topics to filter. Empty means "match any topic", which is also what
    /// an absent `topics` field means.
    pub topics: Vec<TopicFilter>,
}
/// Maximum number of topic positions in a log filter (EVM `LOG0`..`LOG4` limit).
pub const MAX_LOG_FILTER_TOPICS: usize = 4;

/// Maximum number of addresses in a single log filter's `address` array.
pub const MAX_LOG_FILTER_ADDRESSES: usize = 1024;

/// Maximum number of alternatives in a single topic position of a log filter.
pub const MAX_LOG_FILTER_TOPICS_PER_POSITION: usize = 1024;

const EXCEED_MAX_ADDRESSES_ERR: &str = "ethrex:exceed_max_addresses";
const EXCEED_MAX_TOPICS_ERR: &str = "ethrex:exceed_max_topic_positions";
const EXCEED_MAX_TOPICS_PER_POSITION_ERR: &str = "ethrex:exceed_max_topic_alternatives";

fn parse_address_filter(raw: &str) -> Result<Option<AddressFilter>, RpcErr> {
    struct BoundedAddressVisitor;

    impl<'de> Visitor<'de> for BoundedAddressVisitor {
        type Value = Option<AddressFilter>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("null, an address string, or an array of address strings")
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            let addr = H160::deserialize(StrDeserializer::<E>::new(v))?;
            Ok(Some(AddressFilter::Single(addr)))
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut addresses = Vec::new();
            loop {
                if addresses.len() == MAX_LOG_FILTER_ADDRESSES {
                    if seq.next_element::<IgnoredAny>()?.is_some() {
                        return Err(serde::de::Error::custom(EXCEED_MAX_ADDRESSES_ERR));
                    }
                    break;
                }
                match seq.next_element::<H160>()? {
                    Some(addr) => addresses.push(addr),
                    None => break,
                }
            }
            Ok(Some(AddressFilter::Many(addresses)))
        }
    }

    let mut deserializer = serde_json::Deserializer::from_str(raw);
    let parsed = deserializer
        .deserialize_any(BoundedAddressVisitor)
        .and_then(|value| deserializer.end().map(|()| value));
    match parsed {
        Ok(filter) => Ok(filter),
        Err(err) if err.to_string().starts_with(EXCEED_MAX_ADDRESSES_ERR) => Err(
            RpcErr::BadParams(format!("exceed max addresses ({MAX_LOG_FILTER_ADDRESSES})")),
        ),
        Err(_) => Err(RpcErr::WrongParam("address".to_string())),
    }
}

fn parse_topics_filter(raw: &str) -> Result<Option<Vec<TopicFilter>>, RpcErr> {
    struct BoundedTopicPosition;

    impl<'de> DeserializeSeed<'de> for BoundedTopicPosition {
        type Value = TopicFilter;

        fn deserialize<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_any(BoundedTopicPositionVisitor)
        }
    }

    struct BoundedTopicPositionVisitor;

    impl<'de> Visitor<'de> for BoundedTopicPositionVisitor {
        type Value = TopicFilter;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("null, a topic hash, or an array of topic hashes/nulls")
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(TopicFilter::Topic(None))
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            let topic = H256::deserialize(StrDeserializer::<E>::new(v))?;
            Ok(TopicFilter::Topic(Some(topic)))
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut alternatives = Vec::new();
            let mut count = 0usize;
            let mut has_wildcard = false;
            loop {
                if count == MAX_LOG_FILTER_TOPICS_PER_POSITION {
                    if seq.next_element::<IgnoredAny>()?.is_some() {
                        return Err(serde::de::Error::custom(EXCEED_MAX_TOPICS_PER_POSITION_ERR));
                    }
                    break;
                }
                match seq.next_element::<Option<H256>>()? {
                    Some(Some(hash)) => {
                        count += 1;
                        if !has_wildcard {
                            alternatives.push(Some(hash));
                        }
                    }
                    Some(None) => {
                        count += 1;
                        if !has_wildcard {
                            // Canonicalize any OR-set containing `null` to a single wildcard
                            // immediately on parse to prevent RAM amplification.
                            has_wildcard = true;
                            alternatives.clear();
                            alternatives.shrink_to_fit();
                        }
                    }
                    None => break,
                }
            }
            if has_wildcard {
                Ok(TopicFilter::Topic(None))
            } else {
                Ok(TopicFilter::Topics(alternatives))
            }
        }
    }

    struct BoundedTopicsVisitor;

    impl<'de> Visitor<'de> for BoundedTopicsVisitor {
        type Value = Option<Vec<TopicFilter>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("null or an array of topic filters")
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut topics = Vec::with_capacity(MAX_LOG_FILTER_TOPICS);
            loop {
                if topics.len() == MAX_LOG_FILTER_TOPICS {
                    if seq.next_element::<IgnoredAny>()?.is_some() {
                        return Err(serde::de::Error::custom(EXCEED_MAX_TOPICS_ERR));
                    }
                    break;
                }
                match seq.next_element_seed(BoundedTopicPosition)? {
                    Some(topic) => topics.push(topic),
                    None => break,
                }
            }
            Ok(Some(topics))
        }
    }

    let mut deserializer = serde_json::Deserializer::from_str(raw);
    let parsed = deserializer
        .deserialize_any(BoundedTopicsVisitor)
        .and_then(|value| deserializer.end().map(|()| value));
    match parsed {
        Ok(topics) => Ok(topics),
        Err(err) if err.to_string().starts_with(EXCEED_MAX_TOPICS_ERR) => {
            Err(RpcErr::BadParams("exceed max topics".to_string()))
        }
        Err(err)
            if err
                .to_string()
                .starts_with(EXCEED_MAX_TOPICS_PER_POSITION_ERR) =>
        {
            Err(RpcErr::BadParams(format!(
                "exceed max topics per search position ({MAX_LOG_FILTER_TOPICS_PER_POSITION})"
            )))
        }
        Err(_) => Err(RpcErr::WrongParam("topics".to_string())),
    }
}

/// The longest raw JSON a range bound can take: the longest valid value,
/// `"0xffffffffffffffff"`, with every character written as a `\uXXXX` escape.
const MAX_RANGE_BOUND_JSON_LEN: usize = 2 + 6 * "0xffffffffffffffff".len();

/// A bound of a log range, as `BlockNumberOrTagForRange` of execution-apis `filter.yaml`
/// defines it: a tag other than `pending`, or a `uint` of `base-types.yaml`, `0x` and
/// lowercase hex digits with no leading zero, of at most 64 bits. Anything else, `null`
/// included (the bounds are optional, not nullable), is `-32602`. The string is matched
/// once decoded, so an escape stands for its character (RFC 8259, section 7):
/// `"s\u0061fe"` is `safe`. A param longer than any valid bound is refused undecoded.
fn parse_range_bound(name: &str, raw: &RawValue) -> Result<BlockIdentifier, RpcErr> {
    let invalid = || {
        RpcErr::BadParams(format!(
            "`{name}` must be a block number in hex without leading zeros, or a tag other than `pending`"
        ))
    };
    if raw.get().len() > MAX_RANGE_BOUND_JSON_LEN {
        return Err(invalid());
    }
    let text: String = serde_json::from_str(raw.get()).map_err(|_| invalid())?;
    let tag = match text.as_str() {
        "earliest" => BlockTag::Earliest,
        "finalized" => BlockTag::Finalized,
        "safe" => BlockTag::Safe,
        "latest" => BlockTag::Latest,
        "pending" => return Err(RpcErr::BadParams(format!("`{name}` cannot be `pending`"))),
        _ => {
            let digits = text.strip_prefix("0x").ok_or_else(invalid)?;
            let canonical = digits == "0"
                || (!digits.is_empty()
                    && !digits.starts_with('0')
                    && digits
                        .bytes()
                        .all(|digit| matches!(digit, b'0'..=b'9' | b'a'..=b'f')));
            if !canonical {
                return Err(invalid());
            }
            let number = u64::from_str_radix(digits, 16).map_err(|_| invalid())?;
            return Ok(BlockIdentifier::Number(number));
        }
    };
    Ok(BlockIdentifier::Tag(tag))
}

impl RpcHandler for LogsFilter {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<LogsFilter, RpcErr> {
        match params.as_deref() {
            Some([param]) => {
                // Split the object into its members, each kept as raw JSON and parsed
                // straight into its own type below.
                let param = serde_json::from_str::<HashMap<String, Box<RawValue>>>(param.get())
                    .map_err(|_| RpcErr::BadParams("Param is not a object".to_owned()))?;
                let range_bound = |name: &str| {
                    param
                        .get(name)
                        .map(|raw| parse_range_bound(name, raw))
                        .transpose()
                };
                let from_bound = range_bound("fromBlock")?;
                let to_bound = range_bound("toBlock")?;
                let address_filters = param
                    .get("address")
                    .map(|address| parse_address_filter(address.get()))
                    .transpose()?
                    .flatten();
                let block_hash = param
                    .get("blockHash")
                    .map(
                        |block_hash| match serde_json::from_str::<H256>(block_hash.get()) {
                            Ok(hash) => Ok(hash),
                            _ => Err(RpcErr::WrongParam("blockHash".to_string())),
                        },
                    )
                    .transpose()?;
                // Every field of the filter object is optional in the spec, so an
                // absent `topics` means "match any topic" rather than an error.
                let topics_filters = param
                    .get("topics")
                    .map(|topics| parse_topics_filter(topics.get()))
                    .transpose()?
                    .flatten();
                // The spec models the filter as one of two shapes: a block range,
                // or a single block by hash. Combining them is a malformed request
                // rather than a silent precedence rule.
                if block_hash.is_some()
                    && (param.contains_key("fromBlock") || param.contains_key("toBlock"))
                {
                    return Err(RpcErr::BadParams(
                        "`blockHash` cannot be combined with `fromBlock` or `toBlock`".to_string(),
                    ));
                }
                Ok(LogsFilter {
                    from_block: from_bound.unwrap_or(BlockIdentifier::Tag(BlockTag::Latest)),
                    to_block: to_bound.unwrap_or(BlockIdentifier::Tag(BlockTag::Latest)),
                    block_hash,
                    address_filters,
                    topics: topics_filters.unwrap_or_else(Vec::new),
                })
            }
            _ => Err(RpcErr::BadParams(
                "Params are not an array of one element".to_owned(),
            )),
        }
    }
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let filtered_logs =
            fetch_logs_with_filter(self, context.storage, &context.log_query_limits).await?;
        serde_json::to_value(filtered_logs).map_err(|error| {
            tracing::error!("Log filtering request failed with: {error}");
            RpcErr::Internal("Failed to filter logs".to_string())
        })
    }
}

/// Results with at least this many logs are serialized on a blocking thread rather than
/// on the async worker that collected them.
const MIN_OFFLOADED_LOGS: usize = 64;

/// Results with at least this many logs are serialized in parallel on the RPC build pool.
const PARALLEL_SERIALIZED_LOGS: usize = 128;

/// Logs of a result serialized in parallel that one task serializes, into one buffer.
const LOG_JSON_CHUNK_SIZE: usize = 64;

/// `logs` serialized, byte for byte as `serde_json::to_vec` serializes them: for a result
/// of many, in chunks of [`LOG_JSON_CHUNK_SIZE`] logs on the RPC build pool, in parallel,
/// each into a buffer of its own, and the array then joined at its exact length. Call from
/// a blocking context.
fn serialize_logs(logs: &[RpcLog]) -> Result<Vec<u8>, serde_json::Error> {
    if logs.len() < PARALLEL_SERIALIZED_LOGS {
        return serde_json::to_vec(logs);
    }
    let chunks: Vec<&[RpcLog]> = logs.chunks(LOG_JSON_CHUNK_SIZE).collect();
    // Every result this large has two chunks or more.
    let serialized = map_each_in_order(&chunks, 2, |chunk| serialize_log_elements(chunk))
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?;
    Ok(join_json_array(&serialized))
}

/// `logs` serialized as the elements of a JSON array are, separated by commas, without the
/// brackets, into one buffer sized for them up front.
fn serialize_log_elements(logs: &[RpcLog]) -> Result<Vec<u8>, serde_json::Error> {
    let mut json = Vec::with_capacity(logs.iter().map(log_json_len_estimate).sum());
    for (index, log) in logs.iter().enumerate() {
        if index > 0 {
            json.push(b',');
        }
        serde_json::to_writer(&mut json, log)?;
    }
    Ok(json)
}

/// A little over the length of `log` serialized, and of the comma after it: its fixed keys
/// and hashes, its topics, and its data in hex.
fn log_json_len_estimate(log: &RpcLog) -> usize {
    384_usize
        .saturating_add(log.log.topics.len().saturating_mul(69))
        .saturating_add(log.log.data.len().saturating_mul(2))
}

impl RawRpcHandler for LogsFilter {
    /// [`RpcHandler::handle`]'s logs serialized straight into the response, with no
    /// `Value` tree in between.
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        let logs = fetch_logs(
            self,
            context.storage.clone(),
            &context.log_query_limits,
            Some(&context.result_cache),
        )
        .await?;
        let inline = logs.len() < MIN_OFFLOADED_LOGS;
        run_scan(context, inline, move || {
            serialize_logs(&logs)
                .map(|json| RpcOutput::Raw(json.into()))
                .map_err(|error| {
                    tracing::error!("Log filtering request failed with: {error}");
                    RpcErr::Internal("Failed to filter logs".to_string())
                })
        })
        .await
    }
}

// TODO: This is longer than it has the right to be, maybe we should refactor it.
// The main problem here is the layers of indirection needed
// to fetch tx and block data for a log rpc response, some ideas here are:
// - The ideal one is to have a key-value store BlockNumber -> Log, where the log also stores
//   the block hash, transaction hash, transaction number and its own index.
// - Another on is the receipt stores the block hash, transaction hash and block number,
//   then we simply could retrieve each log from the receipt and add the info
//   needed for the RPCLog struct.

/// Blocks whose headers one blocking task reads and checks against the filter's bloom,
/// the same chunk size reth uses for its header pass.
const HEADER_CHUNK_SIZE: u64 = 1_000;

/// Default for `--rpc.max-blocks-per-filter`, the same as reth.
pub const DEFAULT_MAX_BLOCKS_PER_FILTER: u64 = 100_000;

/// Default for `--rpc.max-logs-per-response`, the same as reth.
pub const DEFAULT_MAX_LOGS_PER_RESPONSE: u64 = 20_000;

/// Default for `--rpc.max-log-query-work`: a query over the full default range may check
/// 100 address and topic combinations, and a 10,000-block one may check 1,000 addresses,
/// geth's per-filter address limit.
pub const DEFAULT_MAX_LOG_QUERY_WORK: u64 = 100 * DEFAULT_MAX_BLOCKS_PER_FILTER;

/// Default for `--rpc.log-query-work-budget`: room for four queries at the work limit.
pub const DEFAULT_LOG_QUERY_WORK_BUDGET: u64 = 4 * DEFAULT_MAX_LOG_QUERY_WORK;

/// Queries with at most this much work, such as 10,000 blocks for one address and topic,
/// skip the work budget. They are cheap, and keeping them out means ordinary queries
/// never get a budget error while heavy ones hold it.
const LIGHT_LOG_QUERY_WORK: u64 = 10_000;

/// Work per block of a query with no address and no topic filter. Every block matches it,
/// so it reads every block's body and receipts, where a filtered query mostly stops at the
/// header bloom. At the default limits this caps such a query at 100,000 blocks, the range
/// limit, and makes one over 100 blocks count against the work budget.
const UNFILTERED_BLOCK_WORK: u64 = 100;

/// What one log query may cost. `eth_getLogs` and `eth_getFilterChanges` share it, and
/// clones share the work budget.
#[derive(Clone, Debug)]
pub struct LogQueryLimits {
    /// Largest `to - from` of a range query; `None` for no limit.
    max_blocks_per_filter: Option<u64>,
    /// Most logs a query spanning several blocks may return; `None` for no limit.
    max_logs_per_response: Option<usize>,
    /// Largest scan-work estimate (see [`LogQueryWork`]) a query may have; `None` for no
    /// limit.
    max_log_query_work: Option<u64>,
    /// Work of the heavy queries in flight. Each takes its estimate, capped at the whole
    /// budget, and gives it back when it finishes, fails, or is dropped.
    work_budget: Arc<Semaphore>,
    /// Permits in `work_budget` while no query holds any.
    work_budget_size: usize,
}

impl LogQueryLimits {
    /// Zero for any of the first three limits means no limit. A zero `work_budget`
    /// refuses every query above the light threshold.
    pub fn new(
        max_blocks_per_filter: u64,
        max_logs_per_response: u64,
        max_log_query_work: u64,
        work_budget: u64,
    ) -> Self {
        let work_budget_size = usize::try_from(work_budget)
            .unwrap_or(usize::MAX)
            .min(Semaphore::MAX_PERMITS);
        Self {
            max_blocks_per_filter: (max_blocks_per_filter != 0).then_some(max_blocks_per_filter),
            max_logs_per_response: (max_logs_per_response != 0)
                .then(|| usize::try_from(max_logs_per_response).unwrap_or(usize::MAX)),
            max_log_query_work: (max_log_query_work != 0).then_some(max_log_query_work),
            work_budget: Arc::new(Semaphore::new(work_budget_size)),
            work_budget_size,
        }
    }

    /// Rejects a range query spanning more blocks than allowed, with reth's message.
    fn check_block_range(&self, from: BlockNumber, to: BlockNumber) -> Result<(), RpcErr> {
        match self.max_blocks_per_filter {
            Some(max) if to - from > max => Err(RpcErr::InvalidParams(format!(
                "query exceeds max block range {max}"
            ))),
            _ => Ok(()),
        }
    }

    /// Rejects a query whose work estimate is over the limit.
    fn check_work(&self, work: &LogQueryWork) -> Result<(), RpcErr> {
        match self.max_log_query_work {
            Some(max) if work.total() > max && work.unfiltered => {
                Err(RpcErr::LimitExceeded(format!(
                    "log query too expensive (blocks {} x {UNFILTERED_BLOCK_WORK} for a query with no address or topic filter = {} units of work, limit {max}); narrow the block range or add a filter",
                    work.blocks,
                    work.total()
                )))
            }
            Some(max) if work.total() > max => Err(RpcErr::LimitExceeded(format!(
                "log query too expensive (blocks {} x addresses {} x topic alternatives {} = {} units of work, limit {max}); narrow the block range or the filter",
                work.blocks,
                work.addresses,
                work.topics,
                work.total()
            ))),
            _ => Ok(()),
        }
    }

    /// Work budget free now.
    #[cfg(test)]
    fn available_work_budget(&self) -> usize {
        self.work_budget.available_permits()
    }

    /// Takes the query's work from the budget for as long as the returned permit lives.
    /// Light queries take nothing. Fails at once when the budget has no room, instead of
    /// queueing.
    fn reserve(&self, work: &LogQueryWork) -> Result<Option<OwnedSemaphorePermit>, RpcErr> {
        let work = work.total();
        if work <= LIGHT_LOG_QUERY_WORK {
            return Ok(None);
        }
        // A query never needs more than the whole budget, and at least one permit, so an
        // empty budget refuses it.
        let permits = usize::try_from(work)
            .unwrap_or(usize::MAX)
            .min(self.work_budget_size)
            .max(1);
        let permits = u32::try_from(permits).unwrap_or(u32::MAX);
        self.work_budget
            .clone()
            .try_acquire_many_owned(permits)
            .map(Some)
            .map_err(|_| {
                RpcErr::LimitExceeded("too many log queries in flight, retry later".to_string())
            })
    }

    /// Rejects a filter that could not scan even one block within the work limit, so
    /// `eth_newFilter` refuses it up front instead of failing every poll.
    pub(crate) fn check_filter(&self, filter: &LogsFilter) -> Result<(), RpcErr> {
        self.check_work(&LogQueryWork::new(1, &filter.address_set(), &filter.topics))
    }

    /// The most blocks one scan for these addresses and topics may cover within the block
    /// range and work limits, and at least one.
    fn max_blocks_within_limits(&self, addresses: &HashSet<&H160>, topics: &[TopicFilter]) -> u64 {
        let by_range = self
            .max_blocks_per_filter
            .map_or(u64::MAX, |max| max.saturating_add(1));
        // At least 1: every factor of the estimate is.
        let block_work = LogQueryWork::new(1, addresses, topics).total();
        let by_work = self
            .max_log_query_work
            .map_or(u64::MAX, |max| max / block_work);
        by_range.min(by_work).max(1)
    }
}

impl Default for LogQueryLimits {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAX_BLOCKS_PER_FILTER,
            DEFAULT_MAX_LOGS_PER_RESPONSE,
            DEFAULT_MAX_LOG_QUERY_WORK,
            DEFAULT_LOG_QUERY_WORK_BUDGET,
        )
    }
}

/// Upper bound on the scan work of a log query: the blocks it scans, times the addresses
/// and the topic alternatives each block is checked against. Each extra address or
/// alternative can make more blocks match, and every matching block costs a body and a
/// receipts read. Only the largest OR-set counts: topic positions are ANDed, so another
/// constrained position can only narrow the matches. A query with no filter at all
/// matches every block, so its blocks count [`UNFILTERED_BLOCK_WORK`] each.
struct LogQueryWork {
    blocks: u64,
    /// Distinct addresses, at least 1.
    addresses: u64,
    /// Alternatives in the largest constrained OR-set, at least 1.
    topics: u64,
    /// No address and no constrained topic position: every block is read in full.
    unfiltered: bool,
}

impl LogQueryWork {
    fn new(blocks: u64, addresses: &HashSet<&H160>, topics: &[TopicFilter]) -> Self {
        let largest_or_set = topics
            .iter()
            .map(|position| match position {
                // A list containing `null` is a wildcard, like a single `null`.
                TopicFilter::Topics(alternatives) if !alternatives.contains(&None) => {
                    alternatives.len()
                }
                TopicFilter::Topics(_) | TopicFilter::Topic(_) => 1,
            })
            .max()
            .unwrap_or(1);
        // `null`, an empty list, or a list containing `null` accepts any topic, so the
        // header bloom rules out no block for that position.
        let unfiltered = addresses.is_empty()
            && topics.iter().all(|position| match position {
                TopicFilter::Topic(topic) => topic.is_none(),
                TopicFilter::Topics(alternatives) => {
                    alternatives.is_empty() || alternatives.contains(&None)
                }
            });
        Self {
            blocks,
            addresses: u64::try_from(addresses.len().max(1)).unwrap_or(u64::MAX),
            topics: u64::try_from(largest_or_set.max(1)).unwrap_or(u64::MAX),
            unfiltered,
        }
    }

    fn total(&self) -> u64 {
        let per_block = if self.unfiltered {
            UNFILTERED_BLOCK_WORK
        } else {
            1
        };
        self.blocks
            .saturating_mul(self.addresses)
            .saturating_mul(self.topics)
            .saturating_mul(per_block)
    }
}

/// What a log query holds while its scans run: its share of the work budget, when it takes
/// one, and whether the query was dropped. Every blocking scan task the query starts holds
/// it too, so the share goes back to the budget only once the query and its last scan task
/// have ended.
struct LogQueryReservation {
    _work: Option<OwnedSemaphorePermit>,
    cancelled: AtomicBool,
}

impl LogQueryReservation {
    /// Whether the query was dropped, so its scans can stop.
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

/// A log query's hold on its [`LogQueryReservation`]. Dropping it, as dropping the query
/// does, tells the query's scans still running to stop before their next block run or
/// group of blocks read in parallel.
struct LogQueryHold(Arc<LogQueryReservation>);

impl LogQueryHold {
    fn new(work: Option<OwnedSemaphorePermit>) -> Self {
        Self(Arc::new(LogQueryReservation {
            _work: work,
            cancelled: AtomicBool::new(false),
        }))
    }

    /// A share of the reservation, for a scan task to hold until it ends.
    fn reservation(&self) -> Arc<LogQueryReservation> {
        Arc::clone(&self.0)
    }
}

impl Drop for LogQueryHold {
    fn drop(&mut self) {
        self.0.cancelled.store(true, Ordering::Relaxed);
    }
}

impl LogsFilter {
    /// The filter's addresses, without repeats; empty when it has none.
    fn address_set(&self) -> HashSet<&H160> {
        match &self.address_filters {
            Some(AddressFilter::Single(address)) => std::iter::once(address).collect(),
            Some(AddressFilter::Many(addresses)) => addresses.iter().collect(),
            None => HashSet::new(),
        }
    }
}

pub(crate) async fn fetch_logs_with_filter(
    filter: &LogsFilter,
    storage: Store,
    limits: &LogQueryLimits,
) -> Result<Vec<RpcLog>, RpcErr> {
    fetch_logs(filter, storage, limits, None).await
}

/// The block a bound of a range names, against the head and the `safe` and `finalized`
/// blocks of one fork choice. A `safe` or `finalized` tag that names no block yet is
/// `-32000`, the error `eth_getLogs` gives for an unknown block hash, as execution-apis
/// `block.yaml` asks of a method for a tag it cannot resolve.
async fn resolve_range_bound(
    bound: &BlockIdentifier,
    (latest, safe, finalized): (BlockNumber, Option<BlockNumber>, Option<BlockNumber>),
    storage: &Store,
) -> Result<BlockNumber, RpcErr> {
    let number = match bound {
        BlockIdentifier::Number(number) => Some(*number),
        BlockIdentifier::Tag(BlockTag::Latest) => Some(latest),
        BlockIdentifier::Tag(BlockTag::Safe) => safe,
        BlockIdentifier::Tag(BlockTag::Finalized) => finalized,
        // `earliest` moves with history expiry, not with the fork choice; the parser
        // refuses `pending`.
        other => other.resolve_block_number(storage).await?,
    };
    number.ok_or_else(|| RpcErr::ServerError(format!("Unknown {bound} block")))
}

/// The head and the bounds of a range, `(latest, from, to)`, resolved against one fork
/// choice ([`Store::forkchoice_block_numbers`]), so a fork-choice update landing meanwhile
/// cannot pair a new `safe` block with an old head and fail a valid range as out of order.
/// A `latest` bound is the head read, so a block imported while the query runs moves no
/// bound past the head it checks against. A bound given as a number above the head is
/// `-32602` before any tag is resolved, so the answer does not depend on whether `safe` or
/// `finalized` is set.
async fn resolve_range(
    from_block: &BlockIdentifier,
    to_block: &BlockIdentifier,
    storage: &Store,
) -> Result<(BlockNumber, BlockNumber, BlockNumber), RpcErr> {
    let forkchoice = storage.forkchoice_block_numbers().await?;
    let (latest, _, _) = forkchoice;
    if [from_block, to_block]
        .into_iter()
        .any(|bound| matches!(bound, BlockIdentifier::Number(number) if *number > latest))
    {
        return Err(RpcErr::InvalidParams(
            "block range extends beyond current head block".to_string(),
        ));
    }
    let from = resolve_range_bound(from_block, forkchoice, storage).await?;
    let to = resolve_range_bound(to_block, forkchoice, storage).await?;
    Ok((latest, from, to))
}

/// [`fetch_logs_with_filter`] with `result_cache`, when given: each of its blocking scan
/// tasks started once a scan permit of it is free, and the blocks' log headers and logs
/// read from it and kept there.
async fn fetch_logs(
    filter: &LogsFilter,
    storage: Store,
    limits: &LogQueryLimits,
    result_cache: Option<&Arc<RpcResultCache>>,
) -> Result<Vec<RpcLog>, RpcErr> {
    let address_filter = filter.address_set();

    let mut logs: Vec<RpcLog> = Vec::new();
    match filter.block_hash {
        Some(block_hash) => {
            let block_header = storage
                .get_block_header_by_hash(block_hash)?
                .ok_or_else(|| {
                    RpcErr::ServerError(format!("Unknown block hash {block_hash:#x}"))
                })?;
            let work = LogQueryWork::new(1, &address_filter, &filter.topics);
            limits.check_work(&work)?;
            let hold = LogQueryHold::new(limits.reserve(&work)?);
            // Before the bloom check, as geth and reth do.
            ensure_history_retained(&storage, block_header.number).await?;
            // Derived once the query is accepted: the address and topic blooms make the
            // header-bloom check a cheap bit-subset test.
            let scan_filter = Arc::new(LogScanFilter::new(&address_filter, &filter.topics));
            if scan_filter.bloom.matches(&block_header.logs_bloom) {
                let block_num = block_header.number;
                let block = LogBlock::of(&block_header);
                let (reader, scan_filter) = (storage.clone(), scan_filter.clone());
                let cache = result_cache.cloned();
                let reservation = hold.reservation();
                let scanned = run_scan_task(result_cache, move || {
                    let _reservation = reservation;
                    scan_block_logs(&reader, &block, &scan_filter, cache.as_deref())
                })
                .await?;
                match scanned {
                    BlockScan::Logs(block_logs) => logs = block_logs,
                    BlockScan::MissingBody => {
                        return Err(RpcErr::Internal(format!(
                            "Could not get body for block {block_hash:#x}"
                        )));
                    }
                    BlockScan::MissingReceipts { found } => {
                        return report_missing(
                            &storage,
                            MissingBlockData::Receipts { block_num, found },
                        )
                        .await;
                    }
                }
            }
        }
        None => {
            let (latest, from, to) =
                resolve_range(&filter.from_block, &filter.to_block, &storage).await?;
            if from > to {
                return Err(RpcErr::InvalidParams(
                    "invalid block range params".to_string(),
                ));
            }
            if to > latest {
                return Err(RpcErr::InvalidParams(
                    "block range extends beyond current head block".to_string(),
                ));
            }
            limits.check_block_range(from, to)?;
            let work = LogQueryWork::new(to - from + 1, &address_filter, &filter.topics);
            limits.check_work(&work)?;
            let hold = LogQueryHold::new(limits.reserve(&work)?);
            // Before the scan, so the answer does not depend on the blooms, as in reth.
            ensure_history_retained(&storage, from).await?;
            // Derived once the query is accepted: the address and topic blooms make each
            // block's header-bloom check a cheap bit-subset test.
            let scan_filter = Arc::new(LogScanFilter::new(&address_filter, &filter.topics));
            // A single block cannot be split any further, so it is exempt from the cap on
            // results, as in reth.
            let max_logs = limits.max_logs_per_response.filter(|_| from != to);
            let (range_logs, last_complete) = scan_block_range(
                &storage,
                &scan_filter,
                from,
                to,
                max_logs,
                result_cache,
                &hold,
            )
            .await?;
            if let Some(max) = max_logs
                && last_complete < to
            {
                // Suggest the blocks scanned in full, as reth does, so clients can split
                // the range from there.
                return Err(RpcErr::InvalidParams(format!(
                    "query exceeds max results {max}, retry with the range {from}-{last_complete}"
                )));
            }
            logs = range_logs;
        }
    }
    Ok(logs)
}

/// Logs for one `eth_getFilterChanges` poll of `filter` over blocks `from..=to`, and the
/// last block they cover, after which the filter's next poll starts. A poll's range is
/// whatever arrived since the previous one, which its client cannot narrow, so where
/// `eth_getLogs` fails on the block range, work or results limit, a poll reports the
/// first part of the range that fits them and leaves the rest to the next poll. Only a
/// full work budget fails it, and a later poll retries the same blocks.
pub(crate) async fn fetch_logs_for_poll(
    filter: &LogsFilter,
    from: BlockNumber,
    to: BlockNumber,
    storage: Store,
    limits: &LogQueryLimits,
) -> Result<(Vec<RpcLog>, BlockNumber), RpcErr> {
    if from > to {
        return Ok((Vec::new(), to));
    }
    let address_filter = filter.address_set();
    let blocks = limits.max_blocks_within_limits(&address_filter, &filter.topics);
    let to = to.min(from.saturating_add(blocks - 1));
    let work = LogQueryWork::new(to - from + 1, &address_filter, &filter.topics);
    // `eth_newFilter` accepts only filters that can scan one block within the work limit,
    // so this holds for any filter it registered.
    limits.check_work(&work)?;
    let hold = LogQueryHold::new(limits.reserve(&work)?);
    let scan_filter = Arc::new(LogScanFilter::new(&address_filter, &filter.topics));
    scan_block_range(
        &storage,
        &scan_filter,
        from,
        to,
        limits.max_logs_per_response,
        None,
        &hold,
    )
    .await
}

/// Blocks of a header chunk whose headers one task reads, through one read view of the
/// store, and checks against the bloom. A chunk of two such runs or more is read in
/// parallel.
const HEADER_RUN_BLOCKS: u64 = 32;

/// Bloom-matching blocks whose logs are read at once, in parallel, before they are merged
/// in block order. A scan that stops early, at a failing block or at the results limit,
/// has read at most the rest of its wave for nothing.
const LOG_SCAN_WAVE_BLOCKS: usize = 64;

/// Fewest blocks of a wave for their logs to be read in parallel.
const PARALLEL_SCAN_MIN_BLOCKS: usize = 2;

/// Times a log scan reads its range before it gives up on a chain that keeps reorganizing
/// under it (see [`scan_block_range`]).
const LOG_SCAN_ATTEMPTS: usize = 3;

/// Collects the logs of blocks `from..=to` that match the filter, in block order, and
/// returns them with the last block they cover. With `max_logs`, the scan stops at the
/// first block that takes the total past it and leaves that block out, so the logs cover
/// the blocks before it; a first block over the cap is kept whole, since a block cannot
/// be split.
///
/// The range is read in chunks of [`HEADER_CHUNK_SIZE`] blocks, each on a blocking thread
/// that, with `result_cache`, first waits for a scan permit, held until the chunk is done,
/// and reads the log headers and logs kept there before the store, keeping what it reads
/// (see [`ChunkScan::matching_blocks`] and [`scan_block_logs`]). A
/// chunk's headers are read and checked against the filter's bloom, in parallel on the RPC
/// build pool for a chunk of many, and the blocks they let through are read in waves of
/// [`LOG_SCAN_WAVE_BLOCKS`], each wave's in parallel there. Each block's outcome is kept
/// in its place and merged in block order, so the first block in that order that is
/// missing or fails, or that takes the total past `max_logs`, ends the scan just as it
/// would end a scan of one block at a time.
///
/// The logs all come from one chain. Each run of [`HEADER_RUN_BLOCKS`] reads its blocks'
/// canonical hashes in one view of the chain, with the hash of the block before it, and a
/// run whose view holds another hash for that block than the run before it read found the
/// chain reorganized between their reads: the scan then starts over, up to
/// [`LOG_SCAN_ATTEMPTS`] times in all, and fails if the chain still moves under it.
async fn scan_block_range(
    storage: &Store,
    filter: &Arc<LogScanFilter>,
    from: BlockNumber,
    to: BlockNumber,
    max_logs: Option<usize>,
    result_cache: Option<&Arc<RpcResultCache>>,
    hold: &LogQueryHold,
) -> Result<(Vec<RpcLog>, BlockNumber), RpcErr> {
    for _ in 0..LOG_SCAN_ATTEMPTS {
        if let Some(scanned) =
            scan_block_range_on_one_chain(storage, filter, from, to, max_logs, result_cache, hold)
                .await?
        {
            return Ok(scanned);
        }
    }
    Err(RpcErr::ServerError(
        "the chain reorganized while the logs were read, retry the query".to_string(),
    ))
}

/// One read of [`scan_block_range`]'s range, `None` when a run finds the chain
/// reorganized since the run before it.
async fn scan_block_range_on_one_chain(
    storage: &Store,
    filter: &Arc<LogScanFilter>,
    from: BlockNumber,
    to: BlockNumber,
    max_logs: Option<usize>,
    result_cache: Option<&Arc<RpcResultCache>>,
    hold: &LogQueryHold,
) -> Result<Option<(Vec<RpcLog>, BlockNumber)>, RpcErr> {
    let mut logs = Vec::new();
    let mut parent_hash = None;
    let mut chunk_start = from;
    while chunk_start <= to {
        let chunk_end = chunk_start.saturating_add(HEADER_CHUNK_SIZE - 1).min(to);
        let chunk = ChunkScan {
            storage: storage.clone(),
            filter: filter.clone(),
            cache: result_cache.cloned(),
            range_start: from,
            start: chunk_start,
            end: chunk_end,
            parent_hash,
            max_logs,
            reservation: hold.reservation(),
        };
        let (scanned, end) = run_scan_task(result_cache, move || chunk.run(logs)).await?;
        logs = scanned;
        match end {
            ChunkEnd::Complete { last_hash } => parent_hash = last_hash,
            ChunkEnd::Cut(last_complete) => return Ok(Some((logs, last_complete))),
            ChunkEnd::Missing(missing) => return report_missing(storage, missing).await,
            ChunkEnd::Reorganized => return Ok(None),
        }
        let Some(next) = chunk_end.checked_add(1) else {
            break;
        };
        chunk_start = next;
    }
    Ok(Some((logs, to)))
}

/// Runs `scan` on a blocking thread, once a scan permit of `scans` is free when given. The
/// thread holds the permit until `scan` ends, even once the returned future is dropped.
async fn run_scan_task<T: Send + 'static>(
    scans: Option<&Arc<RpcResultCache>>,
    scan: impl FnOnce() -> Result<T, RpcErr> + Send + 'static,
) -> Result<T, RpcErr> {
    let permit = match scans {
        Some(scans) => Some(scans.scan_permit().await?),
        None => None,
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        scan()
    })
    .await
    .map_err(|error| RpcErr::Internal(format!("Log scan task failed: {error}")))?
}

/// What a log scan matches blocks and logs against, shared with the blocking threads that
/// run it.
struct LogScanFilter {
    bloom: BloomFilterMatcher,
    addresses: CompiledAddressFilter,
    /// One entry per filter position, wildcards included: a log needs a topic at each.
    topics: Vec<CompiledTopicPosition>,
    /// The addresses and topics as fingerprints, to check a block's log summary against.
    fingerprints: FilterFingerprints,
}

impl LogScanFilter {
    fn new(address_filter: &HashSet<&H160>, topic_filter: &[TopicFilter]) -> Self {
        let addresses = CompiledAddressFilter::new(address_filter);
        let topics: Vec<CompiledTopicPosition> = topic_filter
            .iter()
            .map(CompiledTopicPosition::new)
            .collect();
        let fingerprints = FilterFingerprints::new(&addresses, &topics);
        Self {
            bloom: BloomFilterMatcher::new(address_filter, topic_filter),
            addresses,
            topics,
            fingerprints,
        }
    }

    /// Whether a block whose logs `summary` sums up may have a log matching the filter, as
    /// [`Self::matches`] decides: `false` only when none of them can. Each part of the
    /// filter is checked on its own, so the address and each topic may come from different
    /// logs and still let the block through.
    fn may_match(&self, summary: &BlockLogSummary) -> bool {
        summary.may_have_log_with_topics(self.topics.len())
            && may_hold_any(summary, &self.fingerprints.addresses)
            && self
                .fingerprints
                .topics
                .iter()
                .all(|position| may_hold_any(summary, position))
    }

    /// Whether a log from `address` with `topics` matches the filter, as [`log_matches`]
    /// decides.
    fn matches(&self, address: &H160, topics: &[H256]) -> bool {
        self.addresses.matches(address)
            && self.topics.len() <= topics.len()
            && self
                .topics
                .iter()
                .zip(topics)
                .all(|(position, topic)| position.matches(topic))
    }
}

/// The addresses a log scan accepts, compared directly when there is one.
enum CompiledAddressFilter {
    /// Any address: the filter names none.
    Any,
    One(H160),
    Many(HashSet<H160>),
}

impl CompiledAddressFilter {
    fn new(addresses: &HashSet<&H160>) -> Self {
        let mut iter = addresses.iter();
        match (iter.next(), iter.next()) {
            (None, _) => Self::Any,
            (Some(address), None) => Self::One(**address),
            (Some(_), Some(_)) => Self::Many(addresses.iter().map(|address| **address).collect()),
        }
    }

    fn matches(&self, address: &H160) -> bool {
        match self {
            Self::Any => true,
            Self::One(expected) => expected == address,
            Self::Many(expected) => expected.contains(address),
        }
    }
}

/// The topics a log scan accepts at one filter position, compared directly when there is
/// one.
enum CompiledTopicPosition {
    /// Any topic: `null`, an empty list, or a list containing `null`.
    Any,
    One(H256),
    Many(Vec<H256>),
}

impl CompiledTopicPosition {
    fn new(position: &TopicFilter) -> Self {
        match position {
            TopicFilter::Topic(None) => Self::Any,
            TopicFilter::Topic(Some(topic)) => Self::One(*topic),
            TopicFilter::Topics(alternatives)
                if alternatives.is_empty() || alternatives.contains(&None) =>
            {
                Self::Any
            }
            TopicFilter::Topics(alternatives) => {
                let alternatives: Vec<H256> = alternatives.iter().flatten().copied().collect();
                match alternatives.as_slice() {
                    [topic] => Self::One(*topic),
                    _ => Self::Many(alternatives),
                }
            }
        }
    }

    fn matches(&self, topic: &H256) -> bool {
        match self {
            Self::Any => true,
            Self::One(expected) => expected == topic,
            Self::Many(alternatives) => alternatives.contains(topic),
        }
    }
}

/// A log scan filter's addresses and topics as [`LogFingerprint`]s, where an empty list
/// stands for any value.
struct FilterFingerprints {
    addresses: Vec<LogFingerprint>,
    /// One entry per filter position, as [`LogScanFilter::topics`].
    topics: Vec<Vec<LogFingerprint>>,
}

impl FilterFingerprints {
    fn new(addresses: &CompiledAddressFilter, topics: &[CompiledTopicPosition]) -> Self {
        let addresses = match addresses {
            CompiledAddressFilter::Any => Vec::new(),
            CompiledAddressFilter::One(address) => vec![LogFingerprint::address(address)],
            CompiledAddressFilter::Many(addresses) => {
                addresses.iter().map(LogFingerprint::address).collect()
            }
        };
        let topics = topics
            .iter()
            .enumerate()
            .map(|(position, accepted)| match accepted {
                CompiledTopicPosition::Any => Vec::new(),
                CompiledTopicPosition::One(topic) => vec![LogFingerprint::topic(position, topic)],
                CompiledTopicPosition::Many(alternatives) => alternatives
                    .iter()
                    .map(|topic| LogFingerprint::topic(position, topic))
                    .collect(),
            })
            .collect();
        Self { addresses, topics }
    }
}

/// Whether `summary`'s block may hold one of the values of `fingerprints`, any value when
/// there are none.
fn may_hold_any(summary: &BlockLogSummary, fingerprints: &[LogFingerprint]) -> bool {
    fingerprints.is_empty()
        || fingerprints
            .iter()
            .any(|fingerprint| summary.may_hold(*fingerprint))
}

/// One chunk of a range a log scan reads on a blocking thread (see [`scan_block_range`]).
struct ChunkScan {
    storage: Store,
    filter: Arc<LogScanFilter>,
    /// Where the blocks' log headers and logs are kept, read before the store and filled
    /// from it, when given.
    cache: Option<Arc<RpcResultCache>>,
    /// The first block of the whole range, which is kept whole however many logs it has.
    range_start: BlockNumber,
    start: BlockNumber,
    end: BlockNumber,
    /// The canonical hash of block `start - 1` as the chunk before this one read it, `None`
    /// for the first chunk of the range.
    parent_hash: Option<BlockHash>,
    max_logs: Option<usize>,
    /// The query's reservation, held until the chunk is done, and whether the query was
    /// dropped, in which case the chunk stops before its next block run or group of blocks
    /// read in parallel.
    reservation: Arc<LogQueryReservation>,
}

/// Where a chunk's scan ended.
enum ChunkEnd {
    /// Every block of the chunk was scanned, up to the one of this canonical hash.
    Complete { last_hash: Option<BlockHash> },
    /// The results limit was reached: the logs cover the blocks up to this one.
    Cut(BlockNumber),
    /// A block's body or receipts are not stored.
    Missing(MissingBlockData),
    /// The chain reorganized between the reads of two of the chunk's runs, or since the
    /// chunk before it: no block of the chunk was scanned.
    Reorganized,
}

/// The error of a scan whose query was dropped, which no one reads.
fn log_query_cancelled() -> RpcErr {
    RpcErr::Internal("Log query cancelled".to_string())
}

/// What a block whose logs a scan needs is missing.
enum MissingBlockData {
    /// Its body.
    Body(BlockNumber),
    /// Its receipts from its transaction at `found` on.
    Receipts {
        block_num: BlockNumber,
        found: usize,
    },
}

/// The error a scan stopped by `missing` answers with: pruned history when the block is
/// below the earliest one whose body or receipts are kept.
async fn report_missing<T>(storage: &Store, missing: MissingBlockData) -> Result<T, RpcErr> {
    match missing {
        MissingBlockData::Body(block_num) => {
            ensure_history_retained(storage, block_num).await?;
            Err(RpcErr::Internal(format!(
                "Could not get body for block {block_num}"
            )))
        }
        MissingBlockData::Receipts { block_num, found } => {
            ensure_receipts_retained(storage, block_num).await?;
            Err(RpcErr::Internal(format!(
                "Missing receipt for block {block_num} tx {found}"
            )))
        }
    }
}

impl ChunkScan {
    /// Appends the chunk's matching logs to `logs`, the ones of the blocks before it, and
    /// hands them back with where the scan ended. Reads the store on the calling thread and
    /// the RPC build pool, so call from a blocking context.
    fn run(self, mut logs: Vec<RpcLog>) -> Result<(Vec<RpcLog>, ChunkEnd), RpcErr> {
        let runs: Vec<(BlockNumber, BlockNumber)> = (self.start..=self.end)
            .step_by(HEADER_RUN_BLOCKS as usize)
            .map(|first| {
                (
                    first,
                    first.saturating_add(HEADER_RUN_BLOCKS - 1).min(self.end),
                )
            })
            .collect();
        let checked = map_each_in_order(&runs, 2, |&(first, last)| {
            if self.reservation.is_cancelled() {
                return Ok(MatchingRun::default());
            }
            #[cfg(test)]
            {
                if let Some(hook) = self
                    .cache
                    .as_ref()
                    .and_then(|cache| cache.header_run_hook())
                {
                    let mut read = None;
                    hook(first, &mut || {
                        read = Some(self.matching_blocks(first, last))
                    });
                    return read.unwrap_or_else(|| Ok(MatchingRun::default()));
                }
            }
            self.matching_blocks(first, last)
        });
        if self.reservation.is_cancelled() {
            return Err(log_query_cancelled());
        }
        // Each run stops at its first missing header, so the first one reported, in block
        // order, is the first missing in the chunk. A run that does not start where the run
        // before it ended, on the chain that run read, read another chain.
        let mut matching = Vec::new();
        let mut parent_hash = self.parent_hash;
        for run in checked {
            let run = run?;
            if parent_hash.is_some() && run.parent_hash != parent_hash {
                return Ok((logs, ChunkEnd::Reorganized));
            }
            matching.extend(run.blocks);
            if let Some(block_num) = run.missing {
                return Err(RpcErr::Internal(format!(
                    "Could not get header for block {block_num}"
                )));
            }
            parent_hash = run.last_hash;
        }
        for wave in matching.chunks(LOG_SCAN_WAVE_BLOCKS) {
            if self.reservation.is_cancelled() {
                return Err(log_query_cancelled());
            }
            let scanned = map_each_in_order(wave, PARALLEL_SCAN_MIN_BLOCKS, |block| {
                scan_block_logs(&self.storage, block, &self.filter, self.cache.as_deref())
            });
            for (block, scanned) in wave.iter().zip(scanned) {
                let block_num = block.number;
                let block_logs = match scanned? {
                    BlockScan::Logs(block_logs) => block_logs,
                    BlockScan::MissingBody => {
                        let missing = MissingBlockData::Body(block_num);
                        return Ok((logs, ChunkEnd::Missing(missing)));
                    }
                    BlockScan::MissingReceipts { found } => {
                        let missing = MissingBlockData::Receipts { block_num, found };
                        return Ok((logs, ChunkEnd::Missing(missing)));
                    }
                };
                let logs_before_block = logs.len();
                logs.extend(block_logs);
                if let Some(max) = self.max_logs
                    && logs.len() > max
                {
                    if block_num == self.range_start {
                        return Ok((logs, ChunkEnd::Cut(block_num)));
                    }
                    logs.truncate(logs_before_block);
                    return Ok((logs, ChunkEnd::Cut(block_num - 1)));
                }
            }
        }
        Ok((
            logs,
            ChunkEnd::Complete {
                last_hash: parent_hash,
            },
        ))
    }

    /// The blocks of `first..=last` whose logs bloom matches the filter, in block order,
    /// and the first of those blocks found without a header, where the read stops, as
    /// [`Store::get_canonical_header_run_sync`] reads them, with the canonical hashes of the
    /// block before the run and of its last block.
    ///
    /// With a cache, a block whose log header is kept, found by its canonical hash, is
    /// checked there without reading its header, and each header read is kept.
    fn matching_blocks(
        &self,
        first: BlockNumber,
        last: BlockNumber,
    ) -> Result<MatchingRun, StoreError> {
        let Some(cache) = &self.cache else {
            let run = self.storage.get_canonical_header_run_sync(
                first,
                last,
                |_, _| false,
                |header| self.filter.bloom.matches(&header.logs_bloom),
            )?;
            return Ok(MatchingRun {
                blocks: run.headers.iter().map(LogBlock::of).collect(),
                missing: run.missing,
                parent_hash: run.parent_hash,
                last_hash: run.last_hash,
            });
        };
        let mut matching = Vec::new();
        let run = self.storage.get_canonical_header_run_sync(
            first,
            last,
            |number, hash| {
                let Some(header) = cache.cached_log_header(&hash) else {
                    return false;
                };
                if self.filter.bloom.matches(&header.logs_bloom) {
                    matching.push(LogBlock {
                        hash,
                        number,
                        timestamp: header.timestamp,
                    });
                }
                true
            },
            |header| {
                cache.insert_log_header(header.hash(), header);
                self.filter.bloom.matches(&header.logs_bloom)
            },
        )?;
        matching.extend(run.headers.iter().map(LogBlock::of));
        // The kept blocks and the ones read, each in block order, merged.
        matching.sort_unstable_by_key(|block| block.number);
        Ok(MatchingRun {
            blocks: matching,
            missing: run.missing,
            parent_hash: run.parent_hash,
            last_hash: run.last_hash,
        })
    }
}

/// What [`ChunkScan::matching_blocks`] found of one run of blocks.
#[derive(Default)]
struct MatchingRun {
    /// The run's blocks whose logs bloom matches the filter, in block order.
    blocks: Vec<LogBlock>,
    /// The first block found without a header, where the run stopped.
    missing: Option<BlockNumber>,
    /// The canonical hashes of the block before the run and of its last block, read in the
    /// run's view of the chain (see [`ethrex_storage::store::CanonicalHeaderRun`]).
    parent_hash: Option<BlockHash>,
    last_hash: Option<BlockHash>,
}

/// A block whose logs a scan reads: what its logs report of it.
#[derive(Debug, Clone, Copy)]
struct LogBlock {
    hash: BlockHash,
    number: BlockNumber,
    timestamp: u64,
}

impl LogBlock {
    fn of(header: &BlockHeader) -> Self {
        Self {
            hash: header.hash(),
            number: header.number,
            timestamp: header.timestamp,
        }
    }
}

/// What [`scan_block_logs`] found of a block.
enum BlockScan {
    /// The block's logs that match the filter, in order.
    Logs(Vec<RpcLog>),
    /// The block's body was needed and is not stored.
    MissingBody,
    /// The block's receipts stop at its transaction at `found`, before its body's last.
    MissingReceipts { found: usize },
}

/// The logs of one block that match the filter's addresses and topics, pairing the block's
/// transactions with their receipts by index, read on the calling thread.
///
/// The receipts are scanned first, in one bulk read by the block's hash, with only the
/// matching logs copied out of them. The scan stops at the first receipt missing, so the
/// body is then read once, by the same hash, for its transaction count: a block whose
/// receipts stop short of its transactions is reported as such, even when none of the logs
/// read match, as a later receipt may hold a matching one. Reading it by hash means a reorg
/// after the header was read cannot pair another block's transactions with these receipts.
/// Only the transactions holding matching logs are decoded, for their hashes; a block none
/// of whose logs match, which the header bloom let through as a false positive, decodes
/// none. A block without receipts is read body first, as only its body tells an empty block
/// from one whose receipts are not kept.
///
/// With a cache, a block whose kept log summary shows that none of its logs matches the
/// filter is answered with none, reading nothing: the summary is kept only for a block
/// whose receipts are all stored, whose scan finds no match either. Otherwise a block whose
/// logs are kept is answered from there (see [`kept_block_logs`]), and one whose logs are
/// not is scanned so that they and their summary are kept once its receipts are known to
/// be all stored (see [`scan_and_keep_block_logs`]); either answers what the scan without
/// a cache answers.
fn scan_block_logs(
    storage: &Store,
    block: &LogBlock,
    filter: &LogScanFilter,
    cache: Option<&RpcResultCache>,
) -> Result<BlockScan, RpcErr> {
    if let Some(cache) = cache {
        if let Some(summary) = cache.cached_log_summary(&block.hash)
            && !filter.may_match(&summary)
        {
            #[cfg(test)]
            cache.note_summary_rejection();
            return Ok(BlockScan::Logs(Vec::new()));
        }
        return match cache.cached_block_logs(&block.hash) {
            Some(kept) => kept_block_logs(storage, block, filter, &kept),
            None => scan_and_keep_block_logs(storage, block, filter, cache),
        };
    }
    let (receipt_count, matching) = storage
        .scan_block_logs_sync(&block.hash, |address, topics| {
            filter.matches(&address, topics)
        })?;
    if receipt_count == 0 {
        return scan_block_without_receipts(storage, block);
    }
    let mut tx_indices: Vec<usize> = matching.iter().map(|(tx_index, _, _)| *tx_index).collect();
    tx_indices.dedup();
    let Some((tx_count, transactions)) =
        storage.get_block_transactions_at_sync(block.hash, &tx_indices)?
    else {
        return Ok(BlockScan::MissingBody);
    };
    if receipt_count < tx_count {
        return Ok(BlockScan::MissingReceipts {
            found: receipt_count,
        });
    }
    // Each matching transaction hashed once, in transaction order.
    let tx_hashes: Vec<(usize, H256)> = tx_indices
        .iter()
        .zip(&transactions)
        .filter_map(|(&tx_index, transaction)| {
            Some((tx_index, transaction.as_ref()?.hash(&NativeCrypto)))
        })
        .collect();
    block_rpc_logs(block, tx_count, matching, |tx_index| {
        tx_hashes
            .binary_search_by_key(&tx_index, |(index, _)| *index)
            .ok()
            .and_then(|position| tx_hashes.get(position))
            .map(|(_, hash)| *hash)
    })
}

/// What [`scan_block_logs`] finds of a block with no receipts stored: its body tells an
/// empty block, which has no logs, from one whose first transaction's receipt is missing.
fn scan_block_without_receipts(storage: &Store, block: &LogBlock) -> Result<BlockScan, RpcErr> {
    let Some(block_body) = storage.get_block_body_by_hash_sync(block.hash)? else {
        return Ok(BlockScan::MissingBody);
    };
    if block_body.transactions.is_empty() {
        return Ok(BlockScan::Logs(Vec::new()));
    }
    Ok(BlockScan::MissingReceipts { found: 0 })
}

/// The block's logs `matching`, in order, each paired with the hash `tx_hash` gives for its
/// transaction. A log of a receipt past the body's `tx_count` transactions belongs to none
/// of them, and ends the logs.
fn block_rpc_logs(
    block: &LogBlock,
    tx_count: usize,
    matching: impl IntoIterator<Item = (usize, u64, Log)>,
    tx_hash: impl Fn(usize) -> Option<H256>,
) -> Result<BlockScan, RpcErr> {
    let matching = matching.into_iter();
    let mut logs = Vec::with_capacity(matching.size_hint().0);
    for (tx_index, log_index, log) in matching {
        if tx_index >= tx_count {
            break;
        }
        let transaction_hash = tx_hash(tx_index).ok_or_else(|| {
            RpcErr::Internal(format!(
                "Missing transaction for block {} tx {tx_index}",
                block.number
            ))
        })?;
        logs.push(RpcLog {
            log: log.into(),
            log_index,
            transaction_hash,
            transaction_index: tx_index as u64,
            block_number: block.number,
            block_hash: block.hash,
            block_timestamp: block.timestamp,
            removed: false,
        });
    }
    Ok(BlockScan::Logs(logs))
}

/// [`scan_block_logs`] of a block whose logs are kept: they are filtered in memory, and the
/// transactions holding matching logs whose hashes were not needed before are decoded
/// from the body, read by the block's hash as the store answers it, and their hashes kept.
/// The logs are kept only for a block whose receipts are all stored, so a block with
/// matching logs is answered as the scan of its receipts answers it.
fn kept_block_logs(
    storage: &Store,
    block: &LogBlock,
    filter: &LogScanFilter,
    kept: &crate::cache::BlockLogs,
) -> Result<BlockScan, RpcErr> {
    let matching: Vec<&(usize, u64, Log)> = kept
        .logs
        .iter()
        .filter(|(_, _, log)| filter.matches(&log.address, &log.topics))
        .collect();
    if matching.is_empty() {
        return Ok(BlockScan::Logs(Vec::new()));
    }
    let mut unhashed: Vec<usize> = matching
        .iter()
        .map(|(tx_index, _, _)| *tx_index)
        .filter(|&tx_index| {
            kept.tx_hashes
                .get(tx_index)
                .is_some_and(|hash| hash.get().is_none())
        })
        .collect();
    unhashed.dedup();
    if !unhashed.is_empty() {
        let Some((_, transactions)) =
            storage.get_block_transactions_at_sync(block.hash, &unhashed)?
        else {
            return Ok(BlockScan::MissingBody);
        };
        remember_tx_hashes(kept, &unhashed, &transactions);
    }
    block_rpc_logs(
        block,
        kept.tx_count,
        matching.into_iter().cloned(),
        |tx_index| kept.tx_hashes.get(tx_index)?.get().copied(),
    )
}

/// Keeps the hashes of `transactions`, those at `indices` of the block `kept` holds the
/// logs of; an index past its last transaction holds none.
fn remember_tx_hashes(
    kept: &crate::cache::BlockLogs,
    indices: &[usize],
    transactions: &[Option<ethrex_common::types::Transaction>],
) {
    for (&tx_index, transaction) in indices.iter().zip(transactions) {
        if let (Some(slot), Some(transaction)) = (kept.tx_hashes.get(tx_index), transaction) {
            let _ = slot.set(transaction.hash(&NativeCrypto));
        }
    }
}

/// [`scan_block_logs`] of a block whose logs are not kept, reading all its logs in the same
/// scan and keeping them and their summary, with the hashes of the transactions it decodes,
/// once the body shows that every transaction's receipt is stored, at its own index, and no
/// other: a block with receipts missing or in excess, or without a body, is answered as
/// without a cache and not kept. As there, the body is read even for a block none of whose
/// logs match, for its transaction count, so a block whose receipts stop short of its
/// transactions is reported as such, never answered with no logs. An empty block, whose
/// body holds no transaction, has its empty summary kept.
fn scan_and_keep_block_logs(
    storage: &Store,
    block: &LogBlock,
    filter: &LogScanFilter,
    cache: &RpcResultCache,
) -> Result<BlockScan, RpcErr> {
    let (receipt_count, all_logs) = storage.scan_block_logs_sync(&block.hash, |_, _| true)?;
    if receipt_count == 0 {
        let scanned = scan_block_without_receipts(storage, block)?;
        // Only a stored body without transactions answers logs here.
        if matches!(scanned, BlockScan::Logs(_)) {
            cache.insert_log_summary(block.hash, BlockLogSummary::default());
        }
        return Ok(scanned);
    }
    let matching: Vec<&(usize, u64, Log)> = all_logs
        .iter()
        .filter(|(_, _, log)| filter.matches(&log.address, &log.topics))
        .collect();
    let mut tx_indices: Vec<usize> = matching.iter().map(|(tx_index, _, _)| *tx_index).collect();
    tx_indices.dedup();
    let Some((tx_count, transactions)) =
        storage.get_block_transactions_at_sync(block.hash, &tx_indices)?
    else {
        return Ok(BlockScan::MissingBody);
    };
    if receipt_count < tx_count {
        return Ok(BlockScan::MissingReceipts {
            found: receipt_count,
        });
    }
    if receipt_count > tx_count {
        // More receipts than transactions: answered as without a cache, and not kept.
        return scan_block_logs(storage, block, filter, None);
    }
    let matching: Vec<(usize, u64, Log)> = matching.into_iter().cloned().collect();
    if let Some(summary) = BlockLogSummary::of(
        all_logs
            .iter()
            .map(|(_, _, log)| (&log.address, log.topics.as_slice())),
    ) {
        cache.insert_log_summary(block.hash, summary);
    }
    let kept = Arc::new(crate::cache::BlockLogs {
        tx_count,
        logs: all_logs,
        tx_hashes: (0..tx_count).map(|_| std::sync::OnceLock::new()).collect(),
    });
    remember_tx_hashes(&kept, &tx_indices, &transactions);
    cache.insert_block_logs(block.hash, kept.clone());
    block_rpc_logs(block, tx_count, matching, |tx_index| {
        kept.tx_hashes.get(tx_index)?.get().copied()
    })
}

/// [`scan_block_range`] one block at a time, every block read on its own and in order: the
/// scan the parallel one must match.
#[cfg(test)]
async fn scan_block_range_serially(
    storage: &Store,
    bloom_matcher: &Arc<BloomFilterMatcher>,
    address_filter: &HashSet<&H160>,
    topics: &[TopicFilter],
    from: BlockNumber,
    to: BlockNumber,
    max_logs: Option<usize>,
) -> Result<(Vec<RpcLog>, BlockNumber), RpcErr> {
    let mut logs = Vec::new();
    // The idea here is to fetch every log and filter by address, if given.
    // For that, we'll need each block in range, and its transactions,
    // and for each transaction, we'll need its receipts, which
    // contain the actual logs we want.
    let mut chunk_start = from;
    while chunk_start <= to {
        let chunk_end = chunk_start.saturating_add(HEADER_CHUNK_SIZE - 1).min(to);
        let headers = bloom_matching_headers(
            storage.clone(),
            bloom_matcher.clone(),
            chunk_start,
            chunk_end,
        )
        .await?;
        for block_header in headers {
            let block_num = block_header.number;
            let logs_before_block = logs.len();
            if let BlockLogs::MissingBody =
                collect_block_logs(storage, &block_header, address_filter, topics, &mut logs)
                    .await?
            {
                ensure_history_retained(storage, block_num).await?;
                return Err(RpcErr::Internal(format!(
                    "Could not get body for block {block_num}"
                )));
            }
            if let Some(max) = max_logs
                && logs.len() > max
            {
                if block_num == from {
                    return Ok((logs, from));
                }
                logs.truncate(logs_before_block);
                return Ok((logs, block_num - 1));
            }
        }
        let Some(next) = chunk_end.checked_add(1) else {
            break;
        };
        chunk_start = next;
    }
    Ok((logs, to))
}

/// Reads the canonical headers of blocks `from..=to` on a blocking thread and returns
/// those whose bloom could hold a log matching the filter, in block order. The header
/// bloom covers every address and topic logged in the block, so a block it rules out is
/// skipped without loading its body or receipts. These reads are synchronous, and for
/// blocks the bloom rules out they are all the work there is, so they stay off the async
/// executor.
#[cfg(test)]
async fn bloom_matching_headers(
    storage: Store,
    bloom_matcher: Arc<BloomFilterMatcher>,
    from: BlockNumber,
    to: BlockNumber,
) -> Result<Vec<BlockHeader>, RpcErr> {
    tokio::task::spawn_blocking(move || {
        let mut matching = Vec::new();
        for block_num in from..=to {
            let block_header = storage
                .get_block_header(block_num)?
                .ok_or(RpcErr::Internal(format!(
                    "Could not get header for block {block_num}"
                )))?;
            if bloom_matcher.matches(&block_header.logs_bloom) {
                matching.push(block_header);
            }
        }
        Ok(matching)
    })
    .await
    .map_err(|error| RpcErr::Internal(format!("Log scan task failed: {error}")))?
}

/// What [`collect_block_logs`] found of a block.
#[cfg(test)]
enum BlockLogs {
    /// The block's matching logs, if any, were collected.
    Collected,
    /// The block's body was needed and is not stored.
    MissingBody,
}

/// Collects every log of one block that matches the filter's addresses and topics into
/// `logs`, pairing the block's transactions with their receipts by index.
///
/// The receipts are read first, in one bulk read by the header's hash. The body is then
/// read once, by the same hash, for its transaction count, so a block whose receipts stop
/// short of its transactions fails even when none of the logs read match, and a reorg after
/// the header was read cannot pair another block's transactions with these receipts. Only
/// the transactions holding matching logs are decoded, for their hashes. A block without
/// receipts is read body first, as only its body tells an empty block from one whose
/// receipts are not kept.
#[cfg(test)]
async fn collect_block_logs(
    storage: &Store,
    block_header: &BlockHeader,
    address_filter: &HashSet<&H160>,
    topic_filter: &[TopicFilter],
    logs: &mut Vec<RpcLog>,
) -> Result<BlockLogs, RpcErr> {
    let block_hash = block_header.hash();
    let block_num = block_header.number;
    let receipts = storage.get_receipts_for_block(&block_hash).await?;
    if receipts.is_empty() {
        let Some(block_body) = storage.get_block_body_by_hash(block_hash).await? else {
            return Ok(BlockLogs::MissingBody);
        };
        if !block_body.transactions.is_empty() {
            ensure_receipts_retained(storage, block_num).await?;
        }
        collect_receipt_logs(
            block_header,
            &block_body,
            &receipts,
            address_filter,
            topic_filter,
            logs,
        )?;
        return Ok(BlockLogs::Collected);
    }
    let matching = matching_logs(&receipts, address_filter, topic_filter);
    let mut tx_indices: Vec<usize> = matching.iter().map(|log| log.tx_index).collect();
    tx_indices.dedup();
    let Some((tx_count, transactions)) = storage
        .get_block_transactions_at(block_hash, tx_indices.clone())
        .await?
    else {
        return Ok(BlockLogs::MissingBody);
    };
    if receipts.len() < tx_count {
        ensure_receipts_retained(storage, block_num).await?;
        return Err(RpcErr::Internal(format!(
            "Missing receipt for block {block_num} tx {}",
            receipts.len()
        )));
    }
    // Each matching transaction hashed once, in transaction order.
    let tx_hashes: Vec<(usize, H256)> = tx_indices
        .iter()
        .zip(&transactions)
        .filter_map(|(&tx_index, transaction)| {
            Some((tx_index, transaction.as_ref()?.hash(&NativeCrypto)))
        })
        .collect();
    for MatchingLog {
        tx_index,
        log_index,
        log,
    } in matching
    {
        // A receipt past the body's last transaction belongs to none of its transactions.
        if tx_index >= tx_count {
            break;
        }
        let transaction_hash = tx_hashes
            .binary_search_by_key(&tx_index, |(index, _)| *index)
            .ok()
            .and_then(|position| tx_hashes.get(position))
            .map(|(_, hash)| *hash)
            .ok_or_else(|| {
                RpcErr::Internal(format!(
                    "Missing transaction for block {block_num} tx {tx_index}"
                ))
            })?;
        logs.push(RpcLog {
            log: log.clone().into(),
            log_index,
            transaction_hash,
            transaction_index: tx_index as u64,
            block_number: block_num,
            block_hash,
            block_timestamp: block_header.timestamp,
            removed: false,
        });
    }
    Ok(BlockLogs::Collected)
}

/// A log of a block's receipts that matches a filter, with where it is in the block.
#[cfg(test)]
struct MatchingLog<'a> {
    tx_index: usize,
    /// Block-absolute index.
    log_index: u64,
    log: &'a Log,
}

/// The logs of a block's `receipts` that match the filter's addresses and topics, in
/// order, with their block-absolute indices. Only the logs of successful transactions
/// count, for matching and for the indices, as in [`collect_receipt_logs`].
#[cfg(test)]
fn matching_logs<'a>(
    receipts: &'a [Receipt],
    address_filter: &HashSet<&H160>,
    topic_filter: &[TopicFilter],
) -> Vec<MatchingLog<'a>> {
    let mut matching = Vec::new();
    let mut block_log_index = 0_u64;
    for (tx_index, receipt) in receipts.iter().enumerate() {
        if !receipt.succeeded {
            continue;
        }
        for log in &receipt.logs {
            if log_matches(log, address_filter, topic_filter) {
                matching.push(MatchingLog {
                    tx_index,
                    log_index: block_log_index,
                    log,
                });
            }
            block_log_index += 1;
        }
    }
    matching
}

/// Whether `log` matches the filter's addresses and topics.
fn log_matches(log: &Log, address_filter: &HashSet<&H160>, topic_filter: &[TopicFilter]) -> bool {
    (address_filter.is_empty() || address_filter.contains(&log.address))
        && matches_topics(&log.topics, topic_filter)
}

/// [`collect_block_logs`] over receipts the caller already read.
pub(crate) fn collect_receipt_logs(
    block_header: &BlockHeader,
    block_body: &BlockBody,
    receipts: &[Receipt],
    address_filter: &HashSet<&H160>,
    topic_filter: &[TopicFilter],
    logs: &mut Vec<RpcLog>,
) -> Result<(), RpcErr> {
    let block_num = block_header.number;
    let block_hash = block_header.hash();
    let mut block_log_index = 0_u64;

    // Transactions share indices with their receipts; pair them by index.
    for (tx_index, tx) in block_body.transactions.iter().enumerate() {
        let Some(receipt) = receipts.get(tx_index) else {
            return Err(RpcErr::Internal(format!(
                "Missing receipt for block {block_num} tx {tx_index}"
            )));
        };

        if receipt.succeeded {
            // Hashed once, and only for a transaction with a matching log.
            let mut tx_hash = None;
            for log in &receipt.logs {
                if log_matches(log, address_filter, topic_filter) {
                    // Some extra data is needed when
                    // forming the RPC response.
                    logs.push(RpcLog {
                        log: log.clone().into(),
                        log_index: block_log_index,
                        transaction_hash: *tx_hash.get_or_insert_with(|| tx.hash(&NativeCrypto)),
                        transaction_index: tx_index as u64,
                        block_number: block_num,
                        block_hash,
                        block_timestamp: block_header.timestamp,
                        removed: false,
                    });
                }
                block_log_index += 1;
            }
        }
    }
    Ok(())
}

/// Whether a log with `topics` matches `topic_filter`: each filter position is a
/// wildcard (`null`, an empty list, or a list containing `null`) or a set of allowed
/// values for the log's topic at that position, and the log must have a topic at every
/// filter position.
pub(crate) fn matches_topics(topics: &[H256], topic_filter: &[TopicFilter]) -> bool {
    if topic_filter.len() > topics.len() {
        return false;
    }
    topic_filter
        .iter()
        .zip(topics)
        .all(|(position, topic)| match position {
            TopicFilter::Topic(expected) => expected.is_none_or(|expected| *topic == expected),
            TopicFilter::Topics(alternatives) => {
                alternatives.is_empty()
                    || alternatives
                        .iter()
                        .any(|alternative| alternative.is_none_or(|t| *topic == t))
            }
        })
}

/// A log filter's addresses and topic positions pre-derived into header-bloom
/// `Bloom`s once, so the per-block check is a cheap bit-subset test rather than
/// re-hashing every address/topic for each block in the range.
///
/// `Bloom::contains_input` internally builds a `Bloom` from the input (a keccak
/// hash plus bit extraction) before testing it; for wide-range queries that skip
/// most blocks that derivation dominates the per-block cost. We do it once here.
struct BloomFilterMatcher {
    /// One bloom per requested address; empty means no address constraint.
    addresses: Vec<Bloom>,
    /// One entry per *constrained* topic position, each holding that position's
    /// alternatives; at least one must be present. Wildcard positions impose no
    /// constraint and are dropped (a no-op in the all-positions check), so the
    /// position index is irrelevant — the header bloom is position-agnostic.
    topic_positions: Vec<Vec<Bloom>>,
}

impl BloomFilterMatcher {
    fn new(address_filter: &HashSet<&H160>, topics: &[TopicFilter]) -> Self {
        let to_bloom = |bytes: &[u8]| Bloom::from(BloomInput::Raw(bytes));
        let addresses = address_filter
            .iter()
            .map(|address| to_bloom(address.as_bytes()))
            .collect();
        let topic_positions = topics
            .iter()
            .filter_map(|topic_filter| match topic_filter {
                // A wildcard position imposes no constraint; drop it.
                TopicFilter::Topic(None) => None,
                TopicFilter::Topic(Some(topic)) => Some(vec![to_bloom(topic.as_bytes())]),
                // An empty alternatives list, or one containing any `None`, is a
                // wildcard for this position (the `None` means "any topic" —
                // without it, `topics: [[null, T]]` would skip blocks matching
                // via the wildcard and drop valid logs); drop it.
                TopicFilter::Topics(sub_topics)
                    if sub_topics.is_empty() || sub_topics.iter().any(Option::is_none) =>
                {
                    None
                }
                // Otherwise OR over the concrete alternatives.
                TopicFilter::Topics(sub_topics) => Some(
                    sub_topics
                        .iter()
                        .flatten()
                        .map(|topic| to_bloom(topic.as_bytes()))
                        .collect(),
                ),
            })
            .collect();
        Self {
            addresses,
            topic_positions,
        }
    }

    /// Necessary-condition check: returns `true` if the block's header bloom
    /// could contain a log matching the filter, `false` only when it provably
    /// cannot.
    ///
    /// A log matches when its address is one of the requested addresses (or none
    /// were requested) AND, for every constrained topic position, the log's
    /// topic equals one of the allowed values. Since the header bloom records
    /// every logged address and topic (position-agnostic), a matching log
    /// implies its address and each constrained topic are present in the bloom.
    /// We therefore require: at least one requested address present (if any), and
    /// at least one allowed topic present for each constrained position. Bloom
    /// false positives are fine — exact filtering still runs on the blocks we
    /// don't skip.
    fn matches(&self, block_bloom: &Bloom) -> bool {
        if !self.addresses.is_empty()
            && !self
                .addresses
                .iter()
                .any(|address| block_bloom.contains_bloom(address))
        {
            return false;
        }
        self.topic_positions.iter().all(|alternatives| {
            alternatives
                .iter()
                .any(|topic| block_bloom.contains_bloom(topic))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::raw_params;
    use serde_json::json;

    #[test]
    fn test_get_logs_with_defaults() {
        let params = Some(vec![
            json!({"topics": ["0x0000000000000000000000000000000000000000000000000000000000000000"]}),
        ]);
        let request = LogsFilter::parse(&raw_params(&params)).unwrap();

        assert!(request.address_filters.is_none(), "{request:?}");
        assert!(
            matches!(request.from_block, BlockIdentifier::Tag(BlockTag::Latest)),
            "{request:?}"
        );
        assert!(
            matches!(request.to_block, BlockIdentifier::Tag(BlockTag::Latest)),
            "{request:?}"
        );
        assert_eq!(request.topics, vec![TopicFilter::Topic(Some(H256::zero()))]);
    }

    #[test]
    fn test_get_logs_without_topics() {
        // Every field of the filter object is optional; an absent `topics` asks
        // for every log in range.
        let params = Some(vec![json!({"fromBlock": "0x1", "toBlock": "0x2"})]);
        let request = LogsFilter::parse(&raw_params(&params)).unwrap();

        assert!(request.topics.is_empty(), "{request:?}");
        assert!(request.block_hash.is_none(), "{request:?}");
    }

    #[test]
    fn test_get_logs_with_empty_filter() {
        let params = Some(vec![json!({})]);
        let request = LogsFilter::parse(&raw_params(&params)).unwrap();

        assert!(request.topics.is_empty(), "{request:?}");
        assert!(request.address_filters.is_none(), "{request:?}");
        assert!(
            matches!(request.from_block, BlockIdentifier::Tag(BlockTag::Latest)),
            "{request:?}"
        );
    }

    #[test]
    fn test_get_logs_by_block_hash() {
        let params = Some(vec![json!({
            "blockHash": "0x0000000000000000000000000000000000000000000000000000000000000001"
        })]);
        let request = LogsFilter::parse(&raw_params(&params)).unwrap();

        assert_eq!(request.block_hash, Some(H256::from_low_u64_be(1)));
        assert!(request.topics.is_empty(), "{request:?}");
    }

    #[test]
    fn test_get_logs_block_hash_with_range_is_rejected() {
        // The spec models the two forms as mutually exclusive.
        for extra in ["fromBlock", "toBlock"] {
            let params = Some(vec![json!({
                "blockHash": "0x0000000000000000000000000000000000000000000000000000000000000001",
                extra: "0x1"
            })]);
            assert!(
                matches!(
                    LogsFilter::parse(&raw_params(&params)),
                    Err(RpcErr::BadParams(_))
                ),
                "expected {extra} alongside blockHash to be rejected"
            );
        }
    }

    #[test]
    fn test_get_logs_malformed_block_hash_is_rejected() {
        let params = Some(vec![json!({"blockHash": "not a hash"})]);
        assert!(matches!(
            LogsFilter::parse(&raw_params(&params)),
            Err(RpcErr::WrongParam(_))
        ));
    }

    /// `BlockNumberOrTagForRange` (execution-apis `filter.yaml`) takes every tag but
    /// `pending` as a bound of a log range.
    #[test]
    fn test_get_logs_pending_bound_is_invalid_params() {
        for filter in [
            json!({"fromBlock": "pending"}),
            json!({"toBlock": "pending"}),
            json!({"fromBlock": "0x1", "toBlock": "pending"}),
            json!({"fromBlock": "pending", "toBlock": "latest"}),
        ] {
            let err = LogsFilter::parse(&raw_params(&Some(vec![filter.clone()])))
                .expect_err("a pending bound is refused");
            assert_eq!(
                crate::utils::RpcErrorMetadata::from(err).code,
                -32602,
                "{filter}"
            );
        }
    }

    /// `fromBlock`, `toBlock` and `blockHash` are optional in execution-apis `filter.yaml`
    /// but not nullable, unlike `address` and `topics`: an explicit `null` is `-32602`.
    #[test]
    fn test_get_logs_null_bounds_and_block_hash_are_invalid_params() {
        let hash = "0x0000000000000000000000000000000000000000000000000000000000000001";
        for filter in [
            json!({"fromBlock": null}),
            json!({"toBlock": null}),
            json!({"fromBlock": "0x1", "toBlock": null}),
            json!({"blockHash": null}),
            json!({"blockHash": null, "fromBlock": "0x1"}),
            json!({"blockHash": hash, "fromBlock": null}),
            json!({"blockHash": hash, "toBlock": null}),
        ] {
            let err = LogsFilter::parse(&raw_params(&Some(vec![filter.clone()])))
                .expect_err("a null bound or block hash is refused");
            assert_eq!(
                crate::utils::RpcErrorMetadata::from(err).code,
                -32602,
                "{filter}"
            );
        }

        // An omitted bound is `latest`, and a null address or topic list matches any.
        let request = LogsFilter::parse(&raw_params(&Some(vec![
            json!({"address": null, "topics": null}),
        ])))
        .unwrap();
        assert!(
            matches!(request.from_block, BlockIdentifier::Tag(BlockTag::Latest)),
            "{request:?}"
        );
        assert!(
            matches!(request.to_block, BlockIdentifier::Tag(BlockTag::Latest)),
            "{request:?}"
        );
        assert!(request.address_filters.is_none(), "{request:?}");
        assert!(request.topics.is_empty(), "{request:?}");
    }

    /// A numeric bound is a `uint` of execution-apis `base-types.yaml`,
    /// `^0x(0|[1-9a-f][0-9a-f]*)$`, of at most 64 bits.
    #[test]
    fn test_get_logs_bounds_are_canonical_quantities_or_tags() {
        for (bound, expected) in [
            (json!("0x0"), BlockIdentifier::Number(0)),
            (json!("0x1"), BlockIdentifier::Number(1)),
            (json!("0xa"), BlockIdentifier::Number(10)),
            (json!("0x10"), BlockIdentifier::Number(16)),
            (
                json!("0xffffffffffffffff"),
                BlockIdentifier::Number(u64::MAX),
            ),
            (json!("earliest"), BlockIdentifier::Tag(BlockTag::Earliest)),
            (
                json!("finalized"),
                BlockIdentifier::Tag(BlockTag::Finalized),
            ),
            (json!("safe"), BlockIdentifier::Tag(BlockTag::Safe)),
            (json!("latest"), BlockIdentifier::Tag(BlockTag::Latest)),
        ] {
            for name in ["fromBlock", "toBlock"] {
                let request =
                    LogsFilter::parse(&raw_params(&Some(vec![json!({ name: bound.clone() })])))
                        .unwrap_or_else(|err| panic!("{name}: {bound}: {err:?}"));
                let parsed = if name == "fromBlock" {
                    request.from_block
                } else {
                    request.to_block
                };
                assert_eq!(parsed.to_string(), expected.to_string(), "{name}: {bound}");
            }
        }

        for bound in [
            json!("0x01"),
            json!("0x00"),
            json!("0x0a"),
            json!("0xA"),
            json!("0Xa"),
            json!("0x"),
            json!("0x+1"),
            json!("0x-1"),
            json!("1"),
            json!("a"),
            json!(""),
            json!("0x10000000000000000"),
            json!("Latest"),
            json!("pending"),
            json!(1),
            json!(true),
            json!({}),
            json!([]),
        ] {
            for name in ["fromBlock", "toBlock"] {
                let err =
                    LogsFilter::parse(&raw_params(&Some(vec![json!({ name: bound.clone() })])))
                        .expect_err("a bound that is no canonical quantity or tag is refused");
                assert_eq!(
                    crate::utils::RpcErrorMetadata::from(err).code,
                    -32602,
                    "{name}: {bound}"
                );
            }
        }
    }

    /// A store whose canonical chain is blocks 0 and 1, with no `safe` or `finalized`
    /// block set.
    async fn store_without_safe_or_finalized_block() -> Store {
        use ethrex_common::types::{Block, BlockBody};
        use ethrex_storage::EngineType;

        let storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        let genesis = Block::new(BlockHeader::default(), BlockBody::default());
        let genesis_hash = genesis.hash();
        let block = Block::new(
            BlockHeader {
                number: 1,
                parent_hash: genesis_hash,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let hash = block.hash();
        storage.add_block(genesis).await.unwrap();
        storage.add_block(block).await.unwrap();
        storage
            .forkchoice_update(vec![(0, genesis_hash), (1, hash)], 1, hash, None, None)
            .await
            .unwrap();
        storage.update_earliest_block_number(0).await.unwrap();
        assert_eq!(storage.get_safe_block_number().await.unwrap(), None);
        assert_eq!(storage.get_finalized_block_number().await.unwrap(), None);
        storage
    }

    fn range(from_block: BlockIdentifier, to_block: BlockIdentifier) -> LogsFilter {
        LogsFilter {
            from_block,
            to_block,
            block_hash: None,
            address_filters: None,
            topics: vec![],
        }
    }

    /// A `safe` or `finalized` bound that names no block yet is `-32000`, as an unknown
    /// `blockHash` is: execution-apis `block.yaml` asks a method for the error it gives
    /// for an unknown block.
    #[tokio::test]
    async fn test_get_logs_unset_safe_or_finalized_bound_is_server_error() {
        let storage = store_without_safe_or_finalized_block().await;
        for (from_block, to_block) in [
            (
                BlockIdentifier::Tag(BlockTag::Finalized),
                BlockIdentifier::Tag(BlockTag::Latest),
            ),
            (
                BlockIdentifier::Tag(BlockTag::Safe),
                BlockIdentifier::Number(1),
            ),
            (
                BlockIdentifier::Number(0),
                BlockIdentifier::Tag(BlockTag::Safe),
            ),
            (
                BlockIdentifier::Tag(BlockTag::Earliest),
                BlockIdentifier::Tag(BlockTag::Finalized),
            ),
        ] {
            let filter = range(from_block, to_block);
            let err = fetch_logs_with_filter(&filter, storage.clone(), &LogQueryLimits::default())
                .await
                .unwrap_err();
            assert!(matches!(err, RpcErr::ServerError(_)), "{filter:?}: {err:?}");
            assert_eq!(
                crate::utils::RpcErrorMetadata::from(err).code,
                -32000,
                "{filter:?}"
            );
        }
    }

    /// A number above the head is `-32602` before any tag resolves, so the answer does
    /// not hang on an unset `safe` or `finalized` block.
    #[tokio::test]
    async fn test_get_logs_number_above_head_is_refused_before_tags_resolve() {
        let storage = store_without_safe_or_finalized_block().await;
        for (from_block, to_block) in [
            (
                BlockIdentifier::Number(0xffff),
                BlockIdentifier::Tag(BlockTag::Finalized),
            ),
            (
                BlockIdentifier::Tag(BlockTag::Safe),
                BlockIdentifier::Number(2),
            ),
            (BlockIdentifier::Number(2), BlockIdentifier::Number(0)),
        ] {
            let filter = range(from_block, to_block);
            let err = fetch_logs_with_filter(&filter, storage.clone(), &LogQueryLimits::default())
                .await
                .unwrap_err();
            assert!(
                matches!(err, RpcErr::InvalidParams(ref m) if m == "block range extends beyond current head block"),
                "{filter:?}: {err:?}"
            );
        }

        // Bounds within the chain but out of order stay an invalid range.
        let err = fetch_logs_with_filter(
            &range(
                BlockIdentifier::Tag(BlockTag::Latest),
                BlockIdentifier::Number(0),
            ),
            storage,
            &LogQueryLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, RpcErr::InvalidParams(ref m) if m == "invalid block range params"),
            "{err:?}"
        );
    }

    /// Bounds resolve against the store's head, with `latest` the head read.
    #[tokio::test]
    async fn test_get_logs_bounds_resolve_against_the_head_read() {
        let storage = store_without_safe_or_finalized_block().await;
        let latest = BlockIdentifier::Tag(BlockTag::Latest);
        let earliest = BlockIdentifier::Tag(BlockTag::Earliest);
        assert_eq!(
            resolve_range(&latest, &latest, &storage).await.unwrap(),
            (1, 1, 1)
        );
        assert_eq!(
            resolve_range(&earliest, &BlockIdentifier::Number(1), &storage)
                .await
                .unwrap(),
            (1, 0, 1)
        );
        for unset in [BlockTag::Safe, BlockTag::Finalized] {
            assert!(matches!(
                resolve_range(&BlockIdentifier::Tag(unset), &latest, &storage).await,
                Err(RpcErr::ServerError(_))
            ));
        }
    }

    /// `safe` and `finalized` bounds resolve against the fork choice the head is read
    /// from, before and after an update that moves all three.
    #[tokio::test]
    async fn test_get_logs_tag_bounds_resolve_against_one_fork_choice() {
        use ethrex_common::types::{Block, BlockBody};
        use ethrex_storage::EngineType;

        let storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        let mut canonical = Vec::new();
        let mut parent_hash = H256::zero();
        for number in 0..=12 {
            let header = BlockHeader {
                number,
                parent_hash,
                ..Default::default()
            };
            let block = Block::new(header, BlockBody::default());
            parent_hash = block.hash();
            canonical.push((number, parent_hash));
            storage.add_block(block).await.unwrap();
        }
        let safe = BlockIdentifier::Tag(BlockTag::Safe);
        let finalized = BlockIdentifier::Tag(BlockTag::Finalized);
        let latest = BlockIdentifier::Tag(BlockTag::Latest);

        let (head, head_hash) = canonical[10];
        storage
            .forkchoice_update(canonical[..=10].to_vec(), head, head_hash, Some(8), Some(6))
            .await
            .unwrap();
        assert_eq!(
            resolve_range(&safe, &latest, &storage).await.unwrap(),
            (10, 8, 10)
        );
        assert_eq!(
            resolve_range(&finalized, &safe, &storage).await.unwrap(),
            (10, 6, 8)
        );

        let (head, head_hash) = canonical[12];
        storage
            .forkchoice_update(canonical[11..].to_vec(), head, head_hash, Some(9), Some(7))
            .await
            .unwrap();
        assert_eq!(
            resolve_range(&safe, &latest, &storage).await.unwrap(),
            (12, 9, 12)
        );
        assert_eq!(
            resolve_range(&finalized, &safe, &storage).await.unwrap(),
            (12, 7, 9)
        );
    }

    /// A bound is matched once decoded (RFC 8259, section 7): `"s\u0061fe"` is `safe`,
    /// `"\u0030x1"` is `0x1`, and the longest valid bound, written with every character
    /// escaped, is still a bound. `"\u0070ending"` is `pending` and `"0x\u00301"` is
    /// `0x01`, both `-32602`. The params are raw text, as a client sends them.
    #[test]
    fn test_get_logs_bounds_are_matched_decoded() {
        let parse = |name: &str, bound: &str| {
            let param = RawValue::from_string(format!(r#"{{"{name}": {bound}}}"#)).unwrap();
            LogsFilter::parse(&Some(vec![param]))
        };
        let escaped_max: String = "0xffffffffffffffff"
            .chars()
            .map(|c| format!("\\u{:04x}", u32::from(c)))
            .collect();
        let escaped_max = format!("\"{escaped_max}\"");
        assert_eq!(escaped_max.len(), MAX_RANGE_BOUND_JSON_LEN);
        for name in ["fromBlock", "toBlock"] {
            for (escaped, plain) in [
                (r#""s\u0061fe""#, r#""safe""#),
                (r#""\u0030x1""#, r#""0x1""#),
                (r#""\u0066inalized""#, r#""finalized""#),
                (escaped_max.as_str(), r#""0xffffffffffffffff""#),
            ] {
                let decoded =
                    parse(name, escaped).unwrap_or_else(|err| panic!("{name}: {escaped}: {err:?}"));
                let expected = parse(name, plain).unwrap();
                assert_eq!(
                    (decoded.from_block.to_string(), decoded.to_block.to_string()),
                    (
                        expected.from_block.to_string(),
                        expected.to_block.to_string()
                    ),
                    "{name}: {escaped}"
                );
            }
            for refused in [r#""\u0070ending""#, r#""0x\u00301""#] {
                let err = parse(name, refused).expect_err("the decoded bound is refused");
                assert_eq!(
                    crate::utils::RpcErrorMetadata::from(err).code,
                    -32602,
                    "{name}: {refused}"
                );
            }
        }
    }

    /// A `blockHash` filter must return the logs of exactly that block, even
    /// when the block is no longer canonical. Resolving the hash through the
    /// canonical number index would instead return the logs of whatever block
    /// replaced it at the same height after a reorg, silently, which is the
    /// substitution EIP-234 exists to prevent.
    #[tokio::test]
    async fn test_get_logs_rejects_out_of_range_blocks() {
        use ethrex_common::types::{Block, BlockBody};
        use ethrex_storage::EngineType;

        let storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        let block = Block::new(
            BlockHeader {
                number: 1,
                ..Default::default()
            },
            BlockBody::default(),
        );
        let hash = block.hash();
        storage.add_block(block).await.unwrap();
        storage
            .forkchoice_update(vec![(1, hash)], 1, hash, None, None)
            .await
            .unwrap();

        let filter_for = |from_block, to_block| LogsFilter {
            from_block,
            to_block,
            block_hash: None,
            address_filters: None,
            topics: vec![],
        };

        let err = fetch_logs_with_filter(
            &filter_for(BlockIdentifier::Number(1), BlockIdentifier::Number(3)),
            storage.clone(),
            &LogQueryLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, RpcErr::InvalidParams(ref m) if m == "block range extends beyond current head block"),
            "{err:?}"
        );

        // A number above the head is refused before the other bound is resolved.
        let err = fetch_logs_with_filter(
            &filter_for(
                BlockIdentifier::Number(2),
                BlockIdentifier::Tag(BlockTag::Latest),
            ),
            storage.clone(),
            &LogQueryLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, RpcErr::InvalidParams(ref m) if m == "block range extends beyond current head block"),
            "{err:?}"
        );

        let err = fetch_logs_with_filter(
            &filter_for(BlockIdentifier::Number(1), BlockIdentifier::Number(0)),
            storage,
            &LogQueryLimits::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, RpcErr::InvalidParams(ref m) if m == "invalid block range params"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn test_get_logs_by_block_hash_survives_reorg() {
        use ethrex_common::types::{Block, BlockBody, LegacyTransaction, Log, Receipt, TxType};
        use ethrex_storage::EngineType;

        let storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        storage.update_earliest_block_number(0).await.unwrap();

        // Two competing blocks at height 1, distinguished by their extra_data
        // and by the address their single log comes from.
        let make_block = |tag: u8| {
            let header = BlockHeader {
                number: 1,
                extra_data: vec![tag].into(),
                ..Default::default()
            };
            let body = BlockBody {
                transactions: vec![ethrex_common::types::Transaction::LegacyTransaction(
                    LegacyTransaction::default(),
                )],
                ommers: Default::default(),
                withdrawals: Default::default(),
            };
            Block::new(header, body)
        };
        let reorged_out = make_block(1);
        let canonical = make_block(2);
        let reorged_hash = reorged_out.hash();
        let canonical_hash = canonical.hash();
        assert_ne!(reorged_hash, canonical_hash);

        let receipt_logging_from = |address: H160| {
            Receipt::new(
                TxType::Legacy,
                true,
                21000,
                vec![Log {
                    address,
                    topics: vec![],
                    data: Default::default(),
                }],
            )
        };
        storage.add_block(reorged_out).await.unwrap();
        storage.add_block(canonical).await.unwrap();
        storage
            .add_receipts(
                reorged_hash,
                vec![receipt_logging_from(H160::repeat_byte(1))],
            )
            .await
            .unwrap();
        storage
            .add_receipts(
                canonical_hash,
                vec![receipt_logging_from(H160::repeat_byte(2))],
            )
            .await
            .unwrap();
        // Make the second block the canonical one at height 1, demoting the first.
        storage
            .forkchoice_update(vec![(1, canonical_hash)], 1, canonical_hash, None, None)
            .await
            .unwrap();

        let filter_for = |block_hash| LogsFilter {
            from_block: BlockIdentifier::Tag(BlockTag::Latest),
            to_block: BlockIdentifier::Tag(BlockTag::Latest),
            block_hash: Some(block_hash),
            address_filters: None,
            topics: vec![],
        };

        // The demoted block's hash returns the demoted block's own logs.
        let logs = fetch_logs_with_filter(
            &filter_for(reorged_hash),
            storage.clone(),
            &LogQueryLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert_eq!(logs[0].block_hash, reorged_hash);
        assert_eq!(logs[0].log.address, H160::repeat_byte(1));

        // The canonical block's hash returns its logs, not the demoted one's.
        let logs = fetch_logs_with_filter(
            &filter_for(canonical_hash),
            storage.clone(),
            &LogQueryLimits::default(),
        )
        .await
        .unwrap();
        assert_eq!(logs.len(), 1, "{logs:?}");
        assert_eq!(logs[0].block_hash, canonical_hash);
        assert_eq!(logs[0].log.address, H160::repeat_byte(2));

        // A hash the node has never seen is an error, not an empty result.
        let unknown = H256::repeat_byte(0xff);
        assert!(matches!(
            fetch_logs_with_filter(&filter_for(unknown), storage, &LogQueryLimits::default()).await,
            Err(RpcErr::ServerError(_))
        ));
    }

    #[test]
    fn test_get_logs_multiple_addresses() {
        let params = Some(vec![json!({
            "address": [
                "0x0000000000000000000000000000000000000001",
                "0x0000000000000000000000000000000000000002"
            ],
            "topics": ["0x0000000000000000000000000000000000000000000000000000000000000000"]
        })]);
        let request = LogsFilter::parse(&raw_params(&params)).unwrap();

        assert_eq!(
            request.address_filters.as_ref().unwrap().as_ref(),
            [H160::from_low_u64_be(1), H160::from_low_u64_be(2)],
        );
        assert!(
            matches!(request.from_block, BlockIdentifier::Tag(BlockTag::Latest)),
            "{request:?}"
        );
        assert!(
            matches!(request.to_block, BlockIdentifier::Tag(BlockTag::Latest)),
            "{request:?}"
        );
        assert_eq!(request.topics, vec![TopicFilter::Topic(Some(H256::zero()))]);
    }

    fn addr(n: u64) -> H160 {
        H160::from_low_u64_be(n)
    }

    fn topic(n: u64) -> H256 {
        H256::from_low_u64_be(n)
    }

    /// Builds a header bloom the same way the block producer does: by accruing
    /// every address and topic of every log (see `bloom_from_logs`).
    fn bloom_with(addresses: &[H160], topics: &[H256]) -> Bloom {
        let mut bloom = Bloom::zero();
        for address in addresses {
            bloom.accrue(BloomInput::Raw(address.as_bytes()));
        }
        for topic in topics {
            bloom.accrue(BloomInput::Raw(topic.as_bytes()));
        }
        bloom
    }

    fn addr_set(addresses: &[H160]) -> HashSet<&H160> {
        addresses.iter().collect()
    }

    fn bloom_matches(bloom: &Bloom, addresses: &HashSet<&H160>, topics: &[TopicFilter]) -> bool {
        BloomFilterMatcher::new(addresses, topics).matches(bloom)
    }

    #[test]
    fn bloom_match_empty_filter_always_matches() {
        // No address and no topic constraints: never skip a block.
        assert!(bloom_matches(&Bloom::zero(), &HashSet::new(), &[]));
    }

    #[test]
    fn bloom_match_address_present_and_absent() {
        let bloom = bloom_with(&[addr(1)], &[]);
        assert!(bloom_matches(&bloom, &addr_set(&[addr(1)]), &[]));
        assert!(!bloom_matches(&bloom, &addr_set(&[addr(2)]), &[]));
    }

    #[test]
    fn bloom_match_multiple_addresses_is_or() {
        let bloom = bloom_with(&[addr(1)], &[]);
        // Only one of the requested addresses needs to be present.
        assert!(bloom_matches(&bloom, &addr_set(&[addr(1), addr(2)]), &[]));
        assert!(!bloom_matches(&bloom, &addr_set(&[addr(2), addr(3)]), &[]));
    }

    #[test]
    fn bloom_match_topic_present_and_absent() {
        let bloom = bloom_with(&[], &[topic(1)]);
        assert!(bloom_matches(
            &bloom,
            &HashSet::new(),
            &[TopicFilter::Topic(Some(topic(1)))]
        ));
        assert!(!bloom_matches(
            &bloom,
            &HashSet::new(),
            &[TopicFilter::Topic(Some(topic(2)))]
        ));
    }

    #[test]
    fn bloom_match_wildcard_topic_ignored() {
        // A `None` (wildcard) topic position imposes no constraint.
        assert!(bloom_matches(
            &Bloom::zero(),
            &HashSet::new(),
            &[TopicFilter::Topic(None)]
        ));
        assert!(bloom_matches(
            &Bloom::zero(),
            &HashSet::new(),
            &[TopicFilter::Topics(vec![])]
        ));
    }

    #[test]
    fn bloom_match_topics_with_none_element_is_wildcard() {
        // A `None` inside a `Topics([...])` alternatives list means "any topic"
        // at this position, so the position is a wildcard and must not be skipped
        // even when the sibling topic is absent from the bloom. Regression test for
        // a false-negative that dropped valid logs for `topics: [[null, T]]` queries.
        let bloom = bloom_with(&[], &[]); // contains neither topic
        assert!(bloom_matches(
            &bloom,
            &HashSet::new(),
            &[TopicFilter::Topics(vec![Some(topic(2)), None])]
        ));
    }

    #[test]
    fn bloom_match_topic_position_is_or_across_positions_is_and() {
        let bloom = bloom_with(&[], &[topic(1), topic(2)]);
        // OR within a position: any allowed value present is enough.
        assert!(bloom_matches(
            &bloom,
            &HashSet::new(),
            &[TopicFilter::Topics(vec![Some(topic(2)), Some(topic(9))])]
        ));
        // AND across positions: every constrained position must be satisfied.
        assert!(bloom_matches(
            &bloom,
            &HashSet::new(),
            &[
                TopicFilter::Topic(Some(topic(1))),
                TopicFilter::Topic(Some(topic(2))),
            ]
        ));
        assert!(!bloom_matches(
            &bloom,
            &HashSet::new(),
            &[
                TopicFilter::Topic(Some(topic(1))),
                TopicFilter::Topic(Some(topic(9))),
            ]
        ));
    }

    #[test]
    fn bloom_match_requires_both_address_and_topic() {
        let bloom = bloom_with(&[addr(1)], &[topic(1)]);
        assert!(bloom_matches(
            &bloom,
            &addr_set(&[addr(1)]),
            &[TopicFilter::Topic(Some(topic(1)))]
        ));
        // Address matches but topic does not.
        assert!(!bloom_matches(
            &bloom,
            &addr_set(&[addr(1)]),
            &[TopicFilter::Topic(Some(topic(2)))]
        ));
    }

    /// A transaction in a test block: whether its receipt succeeded, and its logs as
    /// `(address, topics)` built from `addr` and `topic`.
    type TestTx = (bool, Vec<(u64, Vec<u64>)>);

    /// An in-memory chain whose block `n` holds `blocks[n]`, with header blooms built from
    /// the successful receipts' logs, all canonical.
    async fn store_with_blocks(blocks: &[Vec<TestTx>]) -> Store {
        use ethrex_common::types::{
            Block, BlockBody, LegacyTransaction, Log, Receipt, Transaction, TxType, bloom_from_logs,
        };
        use ethrex_storage::EngineType;

        let storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        storage.update_earliest_block_number(0).await.unwrap();
        let mut canonical = Vec::new();
        for (number, txs) in blocks.iter().enumerate() {
            let number = number as u64;
            let mut transactions = Vec::new();
            let mut receipts = Vec::new();
            let mut logged = Vec::new();
            for (nonce, (succeeded, logs)) in txs.iter().enumerate() {
                transactions.push(Transaction::LegacyTransaction(LegacyTransaction {
                    nonce: number * 100 + nonce as u64,
                    ..Default::default()
                }));
                let logs: Vec<Log> = logs
                    .iter()
                    .map(|(address, topics)| Log {
                        address: addr(*address),
                        topics: topics.iter().map(|t| topic(*t)).collect(),
                        data: Default::default(),
                    })
                    .collect();
                if *succeeded {
                    logged.extend(logs.iter().cloned());
                }
                receipts.push(Receipt::new(TxType::Legacy, *succeeded, 21000, logs));
            }
            let header = BlockHeader {
                number,
                timestamp: number * 12,
                logs_bloom: bloom_from_logs(&logged, &NativeCrypto),
                ..Default::default()
            };
            let block = Block::new(
                header,
                BlockBody {
                    transactions,
                    ommers: Default::default(),
                    withdrawals: Default::default(),
                },
            );
            let hash = block.hash();
            storage.add_block(block).await.unwrap();
            storage.add_receipts(hash, receipts).await.unwrap();
            canonical.push((number, hash));
        }
        let (head_number, head_hash) = *canonical.last().unwrap();
        storage
            .forkchoice_update(canonical, head_number, head_hash, None, None)
            .await
            .unwrap();
        storage
    }

    /// Where a returned log sits: `(block number, transaction index, log index, address)`.
    type LogPosition = (u64, u64, u64, u64);

    /// The positions of the logs answering `filter` (a JSON filter object).
    async fn query(storage: &Store, filter: Value) -> Vec<LogPosition> {
        let filter =
            LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![filter]))).unwrap();
        let logs = fetch_logs_with_filter(&filter, storage.clone(), &LogQueryLimits::default())
            .await
            .unwrap();
        for log in &logs {
            let header = storage.get_block_header(log.block_number).unwrap().unwrap();
            assert_eq!(log.block_hash, header.hash());
            assert_eq!(log.block_timestamp, header.timestamp);
            assert!(!log.removed);
        }
        logs.iter()
            .map(|log| {
                (
                    log.block_number,
                    log.transaction_index,
                    log.log_index,
                    log.log.address.to_low_u64_be(),
                )
            })
            .collect()
    }

    /// Pins which logs each kind of filter returns, and in what order, over a small chain
    /// with several addresses, topics, a failed receipt and empty blocks. Each block has at
    /// most one transaction: the in-memory backend's receipt iterator only returns a
    /// block's first receipt.
    #[tokio::test]
    async fn get_logs_returns_the_matching_logs_in_order() {
        let storage = store_with_blocks(&[
            vec![],
            vec![(true, vec![(1, vec![1]), (2, vec![1, 2])])],
            vec![(false, vec![(1, vec![1])])],
            vec![(true, vec![(3, vec![3])])],
            vec![(true, vec![(2, vec![2, 1])])],
            vec![],
            vec![(true, vec![(1, vec![1, 2, 3]), (1, vec![])])],
        ])
        .await;
        let t = |n: u64| format!("{:#x}", topic(n));
        let a = |n: u64| format!("{:#x}", addr(n));
        let block_1_hash = format!(
            "{:#x}",
            storage.get_block_header(1).unwrap().unwrap().hash()
        );
        let range = |filter: Value| {
            let mut filter = filter;
            filter["fromBlock"] = json!("0x0");
            filter["toBlock"] = json!("0x6");
            filter
        };
        let with_a_topic = vec![
            (1, 0, 0, 1),
            (1, 0, 1, 2),
            (3, 0, 0, 3),
            (4, 0, 0, 2),
            (6, 0, 0, 1),
        ];

        let cases: Vec<(&str, Value, Vec<LogPosition>)> = vec![
            (
                "no filter",
                range(json!({})),
                vec![
                    (1, 0, 0, 1),
                    (1, 0, 1, 2),
                    (3, 0, 0, 3),
                    (4, 0, 0, 2),
                    (6, 0, 0, 1),
                    (6, 0, 1, 1),
                ],
            ),
            (
                "one address",
                range(json!({"address": a(1)})),
                vec![(1, 0, 0, 1), (6, 0, 0, 1), (6, 0, 1, 1)],
            ),
            (
                "address list",
                range(json!({"address": [a(2), a(3)]})),
                vec![(1, 0, 1, 2), (3, 0, 0, 3), (4, 0, 0, 2)],
            ),
            (
                "topic0",
                range(json!({"topics": [t(1)]})),
                vec![(1, 0, 0, 1), (1, 0, 1, 2), (6, 0, 0, 1)],
            ),
            (
                "topic1 after a wildcard",
                range(json!({"topics": [null, t(1)]})),
                vec![(4, 0, 0, 2)],
            ),
            (
                "OR-set",
                range(json!({"topics": [[t(2), t(3)]]})),
                vec![(3, 0, 0, 3), (4, 0, 0, 2)],
            ),
            (
                "empty OR-set needs a topic at that position",
                range(json!({"topics": [[]]})),
                with_a_topic.clone(),
            ),
            (
                "OR-set with null is a wildcard",
                range(json!({"topics": [[null, t(9)]]})),
                with_a_topic,
            ),
            (
                "address and two topics",
                range(json!({"address": a(1), "topics": [t(1), t(2)]})),
                vec![(6, 0, 0, 1)],
            ),
            ("no match", range(json!({"topics": [t(9)]})), vec![]),
            (
                "sub-range",
                json!({"fromBlock": "0x3", "toBlock": "0x5"}),
                vec![(3, 0, 0, 3), (4, 0, 0, 2)],
            ),
            (
                "block hash",
                json!({"blockHash": block_1_hash, "address": a(2)}),
                vec![(1, 0, 1, 2)],
            ),
        ];
        for (name, filter, expected) in cases {
            assert_eq!(query(&storage, filter).await, expected, "{name}");
        }
    }

    /// Header reads go in chunks of `HEADER_CHUNK_SIZE` blocks; logs on both sides of each
    /// chunk boundary, and at both ends of the range, are all found, in block order.
    #[tokio::test]
    async fn get_logs_spans_header_chunks() {
        let chunk = HEADER_CHUNK_SIZE as usize;
        let logged = [
            0,
            chunk - 1,
            chunk,
            chunk + 1,
            2 * chunk - 1,
            2 * chunk,
            2 * chunk + 2,
        ];
        let mut blocks = vec![vec![]; 2 * chunk + 3];
        for number in logged {
            blocks[number] = vec![(true, vec![(1, vec![1])])];
        }
        let storage = store_with_blocks(&blocks).await;

        let found: Vec<u64> = query(
            &storage,
            json!({"fromBlock": "0x0", "toBlock": format!("{:#x}", 2 * chunk + 2)}),
        )
        .await
        .into_iter()
        .map(|(block_number, ..)| block_number)
        .collect();
        assert_eq!(found, logged.map(|number| number as u64));

        // A range that starts and ends inside chunks.
        let found: Vec<u64> = query(
            &storage,
            json!({"fromBlock": format!("{:#x}", chunk), "toBlock": format!("{:#x}", 2 * chunk - 1)}),
        )
        .await
        .into_iter()
        .map(|(block_number, ..)| block_number)
        .collect();
        assert_eq!(
            found,
            [chunk, chunk + 1, 2 * chunk - 1].map(|number| number as u64)
        );
    }

    /// Runs `filter` (a JSON filter object) through the log scan under `limits`.
    async fn query_with(
        storage: &Store,
        filter: Value,
        limits: &LogQueryLimits,
    ) -> Result<Vec<RpcLog>, RpcErr> {
        let filter =
            LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![filter]))).unwrap();
        fetch_logs_with_filter(&filter, storage.clone(), limits).await
    }

    /// The JSON-RPC code and message a failed query answers with.
    fn code_and_message(result: Result<Vec<RpcLog>, RpcErr>) -> (i32, String) {
        let error: crate::utils::RpcErrorMetadata = result.unwrap_err().into();
        (error.code, error.message)
    }

    fn hex(number: u64) -> String {
        format!("{number:#x}")
    }

    /// `count` distinct addresses as a JSON list, starting at `addr(first)`.
    fn address_list(first: u64, count: u64) -> Value {
        json!(
            (first..first + count)
                .map(|n| format!("{:#x}", addr(n)))
                .collect::<Vec<_>>()
        )
    }

    /// Limits with only `max_log_query_work` set and the given work budget.
    fn work_limits(max_log_query_work: u64, work_budget: u64) -> LogQueryLimits {
        LogQueryLimits::new(0, 0, max_log_query_work, work_budget)
    }

    /// `blocks + 1` blocks, each with one log from `addr(1)` with `topic(1)`, except the
    /// genesis block.
    async fn store_with_one_log_per_block(blocks: usize) -> Store {
        let mut chain = vec![vec![(true, vec![(1, vec![1])])]; blocks + 1];
        chain[0] = vec![];
        store_with_blocks(&chain).await
    }

    /// A log query dropped while its scan task runs SHALL keep its scan permit and its share
    /// of the work budget until that task ends, and the task SHALL see that the query was
    /// dropped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_log_query_holds_its_permit_and_budget_until_its_scan_ends() {
        use std::time::{Duration, Instant};
        let cache = Arc::new(RpcResultCache::default());
        let limits = LogQueryLimits::new(0, 0, 0, 1_000_000);
        // A query with no filter over this many blocks takes the whole budget.
        let work = LogQueryWork::new(100_000, &HashSet::new(), &[]);
        let hold = LogQueryHold::new(limits.reserve(&work).unwrap());
        let reservation = hold.reservation();
        let scans = cache.available_scan_permits();
        assert_eq!(limits.available_work_budget(), 0);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let query = tokio::spawn({
            let cache = cache.clone();
            async move {
                let _hold = hold;
                run_scan_task(Some(&cache), move || {
                    entered_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                    seen_tx.send(reservation.is_cancelled()).unwrap();
                    drop(reservation);
                    Ok(())
                })
                .await
            }
        });
        tokio::task::spawn_blocking(move || entered_rx.recv())
            .await
            .unwrap()
            .unwrap();
        query.abort();
        assert!(query.await.unwrap_err().is_cancelled());
        assert_eq!(cache.available_scan_permits(), scans - 1, "permit kept");
        assert_eq!(limits.available_work_budget(), 0, "budget kept");

        release_tx.send(()).unwrap();
        assert!(
            seen_rx.recv().unwrap(),
            "the scan sees the query was dropped"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while cache.available_scan_permits() != scans || limits.available_work_budget() == 0 {
            assert!(Instant::now() < deadline, "the permit and budget come back");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(limits.available_work_budget(), 1_000_000);
    }

    /// A chunk whose query was dropped SHALL stop before reading anything.
    #[tokio::test]
    async fn a_chunk_of_a_dropped_query_stops_before_reading() {
        let storage = store_with_one_log_per_block(4).await;
        let hold = LogQueryHold::new(None);
        let reservation = hold.reservation();
        drop(hold);
        let chunk = ChunkScan {
            storage,
            filter: Arc::new(LogScanFilter::new(&HashSet::new(), &[])),
            cache: None,
            range_start: 0,
            start: 0,
            end: 4,
            parent_hash: None,
            max_logs: None,
            reservation,
        };
        match chunk.run(Vec::new()) {
            Err(RpcErr::Internal(message)) => assert_eq!(message, "Log query cancelled"),
            Err(other) => panic!("expected the scan to stop, got {other:?}"),
            Ok(_) => panic!("expected the scan to stop"),
        }
    }

    #[tokio::test]
    async fn get_logs_rejects_ranges_over_the_block_limit() {
        let storage = store_with_one_log_per_block(15).await;
        let limits = LogQueryLimits::new(10, 0, 0, DEFAULT_LOG_QUERY_WORK_BUDGET);

        // `to - from` is the range, as in reth and geth: 11 blocks are within a limit of 10.
        let logs = query_with(
            &storage,
            json!({"fromBlock": "0x0", "toBlock": hex(10)}),
            &limits,
        )
        .await
        .unwrap();
        assert_eq!(logs.len(), 10);

        let result = query_with(
            &storage,
            json!({"fromBlock": "0x0", "toBlock": hex(11)}),
            &limits,
        )
        .await;
        assert_eq!(
            code_and_message(result),
            (-32602, "query exceeds max block range 10".to_string())
        );

        // The existing range errors keep their precedence.
        let result = query_with(
            &storage,
            json!({"fromBlock": hex(12), "toBlock": "0x0"}),
            &limits,
        )
        .await;
        assert_eq!(
            code_and_message(result),
            (-32602, "invalid block range params".to_string())
        );
    }

    #[tokio::test]
    async fn get_logs_rejects_queries_over_the_work_limit() {
        let storage = store_with_one_log_per_block(15).await;
        let limits = work_limits(100, DEFAULT_LOG_QUERY_WORK_BUDGET);
        let range = |filter: Value| {
            let mut filter = filter;
            filter["fromBlock"] = json!("0x0");
            filter["toBlock"] = json!(hex(14));
            filter
        };
        let topics = [topic(1), topic(2)].map(|t| format!("{t:#x}"));

        // 15 blocks x 3 addresses x 2 alternatives = 90.
        let within = range(json!({"address": address_list(1, 3), "topics": [topics]}));
        assert_eq!(
            query_with(&storage, within, &limits).await.unwrap().len(),
            14
        );

        // 15 blocks x 4 addresses x 2 alternatives = 120.
        let over = range(json!({"address": address_list(1, 4), "topics": [topics]}));
        assert_eq!(
            code_and_message(query_with(&storage, over, &limits).await),
            (
                -32005,
                "log query too expensive (blocks 15 x addresses 4 x topic alternatives 2 = 120 units of work, limit 100); narrow the block range or the filter".to_string()
            )
        );

        // Only the largest OR-set counts, and one containing `null` is a wildcard:
        // 15 x 1 x 6 = 90, where multiplying the positions would give 15 x 2 x 6 = 180.
        let six = (1..=6)
            .map(|n| format!("{:#x}", topic(n)))
            .collect::<Vec<_>>();
        let wildcard = json!([null, format!("{:#x}", topic(7))]);
        let positions = range(json!({"topics": [topics, six, wildcard]}));
        assert!(query_with(&storage, positions, &limits).await.is_ok());

        // A blockHash query counts one block.
        let block_hash = format!(
            "{:#x}",
            storage.get_block_header(1).unwrap().unwrap().hash()
        );
        let by_hash = json!({"blockHash": block_hash, "address": address_list(1, 100)});
        assert!(query_with(&storage, by_hash, &limits).await.is_ok());
        let by_hash = json!({"blockHash": block_hash, "address": address_list(1, 101)});
        assert_eq!(
            code_and_message(query_with(&storage, by_hash, &limits).await).0,
            -32005
        );
    }

    #[tokio::test]
    async fn get_logs_rejects_responses_over_the_log_limit() {
        // Blocks 1 to 3 have one log each, block 4 has three.
        let one_log = vec![(true, vec![(1, vec![1])])];
        let storage = store_with_blocks(&[
            vec![],
            one_log.clone(),
            one_log.clone(),
            one_log,
            vec![(true, vec![(1, vec![1]), (1, vec![1]), (1, vec![1])])],
            vec![],
        ])
        .await;
        let limits = LogQueryLimits::new(0, 2, 0, DEFAULT_LOG_QUERY_WORK_BUDGET);
        let range = |from: u64, to: u64| json!({"fromBlock": hex(from), "toBlock": hex(to)});

        assert_eq!(
            query_with(&storage, range(1, 2), &limits)
                .await
                .unwrap()
                .len(),
            2
        );
        // The third log arrives with block 3, so blocks 0 to 2 are the ones to retry.
        assert_eq!(
            code_and_message(query_with(&storage, range(0, 3), &limits).await),
            (
                -32602,
                "query exceeds max results 2, retry with the range 0-2".to_string()
            )
        );
        // The first block already goes over: the suggestion is that block alone.
        assert_eq!(
            code_and_message(query_with(&storage, range(4, 5), &limits).await).1,
            "query exceeds max results 2, retry with the range 4-4"
        );
        // A single block cannot be split, so it is exempt, by number or by hash.
        assert_eq!(
            query_with(&storage, range(4, 4), &limits)
                .await
                .unwrap()
                .len(),
            3
        );
        let block_hash = format!(
            "{:#x}",
            storage.get_block_header(4).unwrap().unwrap().hash()
        );
        let by_hash = json!({"blockHash": block_hash});
        assert_eq!(
            query_with(&storage, by_hash, &limits).await.unwrap().len(),
            3
        );
    }

    /// Heavy queries fail at once while the budget is spent, light ones never touch it,
    /// and the budget is whole again after a query succeeds or fails.
    #[tokio::test]
    async fn get_logs_work_budget_is_held_while_running_and_released_after() {
        let storage = store_with_one_log_per_block(15).await;
        let budget = 100_000;
        let limits = LogQueryLimits::new(0, 1, 0, budget);
        // 16 blocks x 700 addresses = 11,200 units, above the light threshold.
        let heavy =
            json!({"fromBlock": "0x0", "toBlock": hex(15), "address": address_list(1, 700)});
        let light = json!({"fromBlock": "0x1", "toBlock": "0x1"});

        let held = limits
            .work_budget
            .clone()
            .try_acquire_many_owned(budget as u32)
            .unwrap();
        assert_eq!(
            code_and_message(query_with(&storage, heavy.clone(), &limits).await),
            (
                -32005,
                "too many log queries in flight, retry later".to_string()
            )
        );
        assert_eq!(query_with(&storage, light, &limits).await.unwrap().len(), 1);
        drop(held);

        // Fails on the log limit after reserving its work, and gives it back.
        assert_eq!(
            code_and_message(query_with(&storage, heavy.clone(), &limits).await).0,
            -32602
        );
        assert_eq!(limits.work_budget.available_permits(), budget as usize);

        let unlimited_logs = LogQueryLimits::new(0, 0, 0, budget);
        assert_eq!(
            query_with(&storage, heavy, &unlimited_logs)
                .await
                .unwrap()
                .len(),
            15
        );
        assert_eq!(
            unlimited_logs.work_budget.available_permits(),
            budget as usize
        );
    }

    /// A query with no address or topic filter reads every block in full, so each block
    /// counts `UNFILTERED_BLOCK_WORK`: it reaches the work limit and the budget far sooner
    /// than a filtered query over the same range.
    #[tokio::test]
    async fn unfiltered_queries_count_every_block_in_full() {
        let storage = store_with_one_log_per_block(101).await;
        let range = |to: u64| json!({"fromBlock": "0x0", "toBlock": hex(to)});

        // 10 blocks x 100 = 1,000 is within a limit of 1,000; 11 blocks are not.
        let limits = work_limits(1_000, DEFAULT_LOG_QUERY_WORK_BUDGET);
        assert!(query_with(&storage, range(9), &limits).await.is_ok());
        assert_eq!(
            code_and_message(query_with(&storage, range(10), &limits).await),
            (
                -32005,
                "log query too expensive (blocks 11 x 100 for a query with no address or topic filter = 1100 units of work, limit 1000); narrow the block range or add a filter".to_string()
            )
        );
        // An OR-set holding `null` filters nothing either; a single address does.
        let wildcard = json!({"fromBlock": "0x0", "toBlock": hex(10), "topics": [[null]]});
        assert_eq!(
            code_and_message(query_with(&storage, wildcard, &limits).await).0,
            -32005
        );
        let filtered =
            json!({"fromBlock": "0x0", "toBlock": hex(10), "address": format!("{:#x}", addr(1))});
        assert!(query_with(&storage, filtered, &limits).await.is_ok());

        // 100 blocks are light; 101 take 10,100 from the budget, so they are refused while
        // it is spent.
        let limits = work_limits(0, 100_000);
        let held = limits
            .work_budget
            .clone()
            .try_acquire_many_owned(100_000)
            .unwrap();
        assert!(query_with(&storage, range(99), &limits).await.is_ok());
        assert_eq!(
            code_and_message(query_with(&storage, range(100), &limits).await).0,
            -32005
        );
        drop(held);
        assert_eq!(
            query_with(&storage, range(100), &limits)
                .await
                .unwrap()
                .len(),
            100
        );
    }

    /// A query dropped mid-scan (the client went away) gives its work back, once the chunk
    /// scan it left running stops, which the dropped query tells it to do.
    #[tokio::test]
    async fn get_logs_work_budget_is_released_when_a_query_is_dropped() {
        let storage = store_with_one_log_per_block(1_500).await;
        let budget = 100_000;
        let limits = work_limits(0, budget);
        let filter = LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![json!({
            "fromBlock": "0x0",
            "toBlock": hex(1_500),
            "address": address_list(1, 10),
        })])))
        .unwrap();

        let mut scan = Box::pin(fetch_logs_with_filter(&filter, storage.clone(), &limits));
        // Poll once: the query reserves its work and waits on its first header chunk.
        let first_poll = tokio::time::timeout(std::time::Duration::ZERO, &mut scan).await;
        assert!(first_poll.is_err(), "the scan should still be running");
        assert!(limits.work_budget.available_permits() < budget as usize);

        drop(scan);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while limits.work_budget.available_permits() != budget as usize {
            assert!(
                std::time::Instant::now() < deadline,
                "the work comes back once the scan stops"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    fn rpc_call(method: &str, params: Value) -> crate::utils::RpcRequest {
        serde_json::from_value(
            json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
        )
        .unwrap()
    }

    /// Registers `filter` (a JSON filter object) as log filter 7, as if it had been
    /// created when block 0 was the head.
    fn watch_from_genesis(context: &crate::rpc::RpcApiContext, filter: Value) {
        use crate::eth::filter::{FilterKind, PollableFilter};
        let filter =
            LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![filter]))).unwrap();
        context.active_filters.lock().unwrap().insert(
            7,
            (
                std::time::Instant::now(),
                PollableFilter {
                    last_block_number: 0,
                    kind: FilterKind::Logs(filter),
                },
            ),
        );
    }

    /// The block numbers of the logs one `eth_getFilterChanges` poll of filter 7 returns.
    async fn poll_filter(context: &crate::rpc::RpcApiContext) -> Result<Vec<u64>, RpcErr> {
        let changes = crate::rpc::map_http_requests(
            &rpc_call("eth_getFilterChanges", json!(["0x7"])),
            context.clone(),
        )
        .await?;
        Ok(changes
            .as_array()
            .unwrap()
            .iter()
            .map(|log| {
                u64::from_str_radix(
                    log["blockNumber"]
                        .as_str()
                        .unwrap()
                        .trim_start_matches("0x"),
                    16,
                )
                .unwrap()
            })
            .collect())
    }

    /// `eth_getFilterChanges` returns what `eth_getLogs` returns for the same range, and
    /// `eth_newFilter` refuses a filter that could not scan even one block.
    #[tokio::test]
    async fn filter_changes_match_get_logs() {
        use crate::rpc::map_http_requests;
        use crate::test_utils::default_context_with_storage;

        let storage = store_with_one_log_per_block(5).await;
        let mut context = default_context_with_storage(storage.clone()).await;
        let address = format!("{:#x}", addr(1));

        watch_from_genesis(&context, json!({"address": address}));
        let changes = map_http_requests(
            &rpc_call("eth_getFilterChanges", json!(["0x7"])),
            context.clone(),
        )
        .await
        .unwrap();
        let logs = map_http_requests(
            &rpc_call(
                "eth_getLogs",
                json!([{"fromBlock": "0x1", "toBlock": "0x5", "address": address}]),
            ),
            context.clone(),
        )
        .await
        .unwrap();
        assert_eq!(changes, logs);
        assert_eq!(changes.as_array().unwrap().len(), 5);

        context.log_query_limits = work_limits(10, DEFAULT_LOG_QUERY_WORK_BUDGET);
        let error: crate::utils::RpcErrorMetadata = map_http_requests(
            &rpc_call("eth_newFilter", json!([{"address": address_list(1, 11)}])),
            context.clone(),
        )
        .await
        .unwrap_err()
        .into();
        assert_eq!(error.code, -32005);
        let accepted = map_http_requests(
            &rpc_call("eth_newFilter", json!([{"address": address_list(1, 10)}])),
            context.clone(),
        )
        .await;
        assert!(accepted.is_ok(), "{accepted:?}");
    }

    /// A poll's range is whatever arrived since the previous poll, which its client cannot
    /// narrow. When it does not fit the block range, work or results limit, the poll
    /// reports the first part that does and the next polls go on from there, instead of
    /// failing the same way on every poll.
    #[tokio::test]
    async fn filter_changes_report_ranges_over_the_limits_in_parts() {
        use crate::test_utils::default_context_with_storage;

        let storage = store_with_one_log_per_block(5).await;
        let mut context = default_context_with_storage(storage).await;
        let budget = DEFAULT_LOG_QUERY_WORK_BUDGET;
        let cases = [
            (
                "results",
                LogQueryLimits::new(0, 2, 0, budget),
                vec![vec![1, 2], vec![3, 4], vec![5]],
            ),
            (
                "block range",
                LogQueryLimits::new(2, 0, 0, budget),
                vec![vec![1, 2, 3], vec![4, 5]],
            ),
            (
                "work",
                work_limits(4, budget),
                vec![vec![1, 2, 3, 4], vec![5]],
            ),
        ];
        for (limit, limits, expected) in cases {
            context.log_query_limits = limits;
            watch_from_genesis(&context, json!({"address": format!("{:#x}", addr(1))}));
            let mut polls = Vec::new();
            for _ in 0..10 {
                let blocks = poll_filter(&context).await.unwrap();
                if blocks.is_empty() {
                    break;
                }
                polls.push(blocks);
            }
            assert_eq!(polls, expected, "{limit} limit");
        }
    }

    /// A first block with more logs than the results cap is reported whole, so a poll is
    /// never stuck on a block it cannot split.
    #[tokio::test]
    async fn filter_changes_report_a_block_over_the_results_cap_whole() {
        use crate::test_utils::default_context_with_storage;

        let storage = store_with_blocks(&[
            vec![],
            vec![(true, vec![(1, vec![1]), (1, vec![1]), (1, vec![1])])],
            vec![(true, vec![(1, vec![1])])],
        ])
        .await;
        let mut context = default_context_with_storage(storage).await;
        context.log_query_limits = LogQueryLimits::new(0, 2, 0, DEFAULT_LOG_QUERY_WORK_BUDGET);
        watch_from_genesis(&context, json!({"address": format!("{:#x}", addr(1))}));

        assert_eq!(poll_filter(&context).await.unwrap(), vec![1, 1, 1]);
        assert_eq!(poll_filter(&context).await.unwrap(), vec![2]);
        assert_eq!(poll_filter(&context).await.unwrap(), Vec::<u64>::new());
    }

    /// A poll refused because the work budget is full moves the filter nowhere, so the
    /// next poll reports the same blocks.
    #[tokio::test]
    async fn filter_changes_retry_when_the_work_budget_is_full() {
        use crate::test_utils::default_context_with_storage;

        let storage = store_with_one_log_per_block(5).await;
        let mut context = default_context_with_storage(storage).await;
        context.log_query_limits = work_limits(DEFAULT_MAX_LOG_QUERY_WORK, 20_000);
        // 1,000 addresses x 3 topics over 5 blocks is 15,000 units of work, too heavy to skip the
        // budget while staying within `MAX_LOG_FILTER_ADDRESSES`.
        watch_from_genesis(
            &context,
            json!({
                "address": address_list(1, 1_000),
                "topics": [[
                    format!("{:#x}", topic(1)),
                    format!("{:#x}", topic(2)),
                    format!("{:#x}", topic(3)),
                ]],
            }),
        );

        let held = context
            .log_query_limits
            .work_budget
            .clone()
            .try_acquire_many_owned(20_000)
            .unwrap();
        let error: crate::utils::RpcErrorMetadata = poll_filter(&context).await.unwrap_err().into();
        assert_eq!(error.code, -32005);
        drop(held);
        assert_eq!(poll_filter(&context).await.unwrap(), vec![1, 2, 3, 4, 5]);
    }

    /// The logs of blocks `from..=to` matching `filter`, read the way the scan read them
    /// before it read receipts first: each block's whole body and receipts, paired by
    /// index, with no header bloom check.
    async fn logs_from_whole_bodies(
        storage: &Store,
        filter: &LogsFilter,
        from: BlockNumber,
        to: BlockNumber,
    ) -> Vec<RpcLog> {
        let addresses = filter.address_set();
        let mut logs = Vec::new();
        for number in from..=to {
            let header = storage.get_block_header(number).unwrap().unwrap();
            let body = storage
                .get_block_body_by_hash(header.hash())
                .await
                .unwrap()
                .unwrap();
            let receipts = storage
                .get_receipts_for_block(&header.hash())
                .await
                .unwrap();
            collect_receipt_logs(
                &header,
                &body,
                &receipts,
                &addresses,
                &filter.topics,
                &mut logs,
            )
            .unwrap();
        }
        logs
    }

    /// Reading the receipts first, and decoding only the transactions with matching logs,
    /// SHALL give the logs reading every body whole gives, transaction hashes and log
    /// indices included, for blocks of several transactions with failed ones among them.
    #[tokio::test]
    async fn receipts_first_logs_match_the_whole_bodies() {
        let storage = store_with_blocks(&[
            vec![],
            vec![
                (true, vec![(1, vec![1]), (2, vec![2])]),
                (false, vec![(1, vec![1])]),
                (true, vec![(3, vec![1, 2])]),
                (true, vec![]),
                (true, vec![(2, vec![3]), (1, vec![2, 1])]),
            ],
            vec![(true, vec![(4, vec![4])])],
            vec![
                (true, vec![(2, vec![2])]),
                (true, vec![(2, vec![2]), (2, vec![1])]),
                (true, vec![(1, vec![4])]),
            ],
            vec![],
        ])
        .await;
        for filter in [
            json!({}),
            json!({"address": format!("{:#x}", addr(1))}),
            json!({"address": [format!("{:#x}", addr(2)), format!("{:#x}", addr(3))]}),
            json!({"topics": [format!("{:#x}", topic(1))]}),
            json!({"topics": [null, format!("{:#x}", topic(2))]}),
            json!({"address": format!("{:#x}", addr(1)), "topics": [format!("{:#x}", topic(2))]}),
            json!({"topics": [[format!("{:#x}", topic(3)), format!("{:#x}", topic(4))]]}),
            json!({"address": format!("{:#x}", addr(9))}),
        ] {
            let filter = with_range(filter, 0, 4);
            let parsed =
                LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![filter.clone()])))
                    .unwrap();
            let logs = fetch_logs_with_filter(&parsed, storage.clone(), &LogQueryLimits::default())
                .await
                .unwrap();
            let expected = logs_from_whole_bodies(&storage, &parsed, 0, 4).await;
            assert_eq!(
                serde_json::to_value(&logs).unwrap(),
                serde_json::to_value(&expected).unwrap(),
                "{filter}"
            );
        }
        // The unfiltered query sees every successful log of the chain.
        let everything =
            LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![with_range(
                json!({}),
                0,
                4,
            )])))
            .unwrap();
        let logs = fetch_logs_with_filter(&everything, storage, &LogQueryLimits::default())
            .await
            .unwrap();
        assert_eq!(logs.len(), 10);
    }

    /// `filter` limited to blocks `from..=to`.
    fn with_range(mut filter: Value, from: u64, to: u64) -> Value {
        let fields = filter.as_object_mut().unwrap();
        fields.insert("fromBlock".to_string(), json!(hex(from)));
        fields.insert("toBlock".to_string(), json!(hex(to)));
        filter
    }

    /// A block whose header bloom lets a filter through but none of whose logs match it
    /// SHALL still be checked against its body's transaction count, so with no body stored
    /// it SHALL answer the error a block with a matching log answers, rather than no logs.
    #[tokio::test]
    async fn bloom_false_positives_still_need_the_body() {
        use ethrex_common::types::{Log, Receipt, TxType, bloom_from_logs};
        use ethrex_storage::EngineType;

        let storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        storage.update_earliest_block_number(0).await.unwrap();
        // Address 1 logs topic 2, address 2 logs topic 1: the bloom holds address 1 and
        // topic 1, which no single log does.
        let logs = vec![
            Log {
                address: addr(1),
                topics: vec![topic(2)],
                data: Default::default(),
            },
            Log {
                address: addr(2),
                topics: vec![topic(1)],
                data: Default::default(),
            },
        ];
        let genesis = BlockHeader::default();
        let block = BlockHeader {
            parent_hash: genesis.hash(),
            number: 1,
            timestamp: 12,
            logs_bloom: bloom_from_logs(&logs, &NativeCrypto),
            ..Default::default()
        };
        let hash = block.hash();
        // Headers and receipts alone: neither body is stored.
        storage
            .add_block_headers(vec![genesis.clone(), block])
            .await
            .unwrap();
        storage
            .add_receipts(hash, vec![Receipt::new(TxType::Legacy, true, 21000, logs)])
            .await
            .unwrap();
        storage
            .forkchoice_update(vec![(0, genesis.hash()), (1, hash)], 1, hash, None, None)
            .await
            .unwrap();
        assert!(
            storage
                .get_block_body_by_hash(hash)
                .await
                .unwrap()
                .is_none()
        );

        let false_positive = json!({
            "address": format!("{:#x}", addr(1)),
            "topics": [format!("{:#x}", topic(1))],
        });
        let matching = json!({"address": format!("{:#x}", addr(1))});
        let by_hash = |filter: &Value| {
            let mut filter = filter.clone();
            filter
                .as_object_mut()
                .unwrap()
                .insert("blockHash".to_string(), json!(format!("{hash:#x}")));
            filter
        };
        let fetch = |filter: Value| {
            let storage = storage.clone();
            async move {
                let filter =
                    LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![filter]))).unwrap();
                fetch_logs_with_filter(&filter, storage, &LogQueryLimits::default()).await
            }
        };
        for filter in [false_positive, matching] {
            let error = fetch(with_range(filter.clone(), 1, 1)).await.unwrap_err();
            assert!(
                matches!(&error, RpcErr::Internal(message) if message == "Could not get body for block 1"),
                "{filter}: {error:?}"
            );
            let error = fetch(by_hash(&filter)).await.unwrap_err();
            assert!(
                matches!(&error, RpcErr::Internal(message) if *message == format!("Could not get body for block {hash:#x}")),
                "{filter}: {error:?}"
            );
        }
    }

    /// A block whose receipts stop at a missing one, with a later one stored that alone holds
    /// the filter's log, SHALL be reported as missing that receipt by the scan with and
    /// without a cache, which keeps nothing of it, and SHALL fail an `eth_getFilterChanges`
    /// poll without moving the filter past it. Once the receipt is stored, the next poll
    /// SHALL report the log, as the scans do.
    #[tokio::test]
    async fn a_receipt_missing_before_the_matching_one_fails_scans_and_polls() {
        use crate::rpc::map_http_requests;
        use crate::test_utils::default_context_with_storage;
        use ethrex_common::types::{Log, Receipt, TxType};

        let receipt_logging = |address: u64| {
            Receipt::new(
                TxType::Legacy,
                true,
                21000,
                vec![Log {
                    address: addr(address),
                    topics: vec![topic(1)],
                    data: Default::default(),
                }],
            )
        };
        // Block 1 holds three transactions, and only the last one logs address 2. Its first
        // receipt is stored at its index, the second is not, and the third is stored at its
        // own index.
        let chain: Vec<Vec<TestTx>> = vec![
            vec![],
            vec![
                (true, vec![(1, vec![1])]),
                (true, vec![(1, vec![1])]),
                (true, vec![(2, vec![1])]),
            ],
            vec![(true, vec![(1, vec![1])])],
        ];
        let storage = store_with_parts(&chain, |n| {
            if n == 1 {
                Stored::Receipts(1)
            } else {
                Stored::Whole
            }
        })
        .await;
        let header = storage.get_block_header(1).unwrap().unwrap();
        let hash = header.hash();
        storage
            .add_receipt(hash, 2, receipt_logging(2))
            .await
            .unwrap();
        assert_eq!(
            storage.scan_block_logs_sync(&hash, |_, _| true).unwrap().0,
            1
        );

        let address = format!("{:#x}", addr(2));
        let parsed = LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![
            json!({"address": address}),
        ])))
        .unwrap();
        let scan_filter = LogScanFilter::new(&parsed.address_set(), &parsed.topics);
        let block = LogBlock::of(&header);
        let cache = RpcResultCache::default();
        for cache in [None, Some(&cache)] {
            let scanned = scan_block_logs(&storage, &block, &scan_filter, cache).unwrap();
            assert!(
                matches!(scanned, BlockScan::MissingReceipts { found: 1 }),
                "cache {}",
                cache.is_some()
            );
        }
        assert!(cache.cached_log_summary(&hash).is_none());
        assert!(cache.cached_block_logs(&hash).is_none());

        let context = default_context_with_storage(storage.clone()).await;
        watch_from_genesis(&context, json!({"address": address}));
        let last_polled = || {
            context
                .active_filters
                .lock()
                .unwrap()
                .get(&7)
                .unwrap()
                .1
                .last_block_number
        };
        let error = poll_filter(&context).await.unwrap_err();
        assert!(
            matches!(&error, RpcErr::Internal(message) if message == "Missing receipt for block 1 tx 1"),
            "{error:?}"
        );
        assert_eq!(last_polled(), 0, "the failed poll moves the filter nowhere");
        let error = map_http_requests(
            &rpc_call(
                "eth_getLogs",
                json!([{"fromBlock": "0x1", "toBlock": "0x2", "address": address}]),
            ),
            context.clone(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, RpcErr::Internal(message) if message == "Missing receipt for block 1 tx 1"),
            "{error:?}"
        );

        storage
            .add_receipt(hash, 1, receipt_logging(1))
            .await
            .unwrap();
        assert_eq!(poll_filter(&context).await.unwrap(), vec![1]);
        assert_eq!(last_polled(), 2);
        for cache in [None, Some(&cache)] {
            let BlockScan::Logs(logs) =
                scan_block_logs(&storage, &block, &scan_filter, cache).unwrap()
            else {
                panic!(
                    "cache {}: the block's receipts are all stored",
                    cache.is_some()
                );
            };
            assert_eq!(logs.len(), 1);
            assert_eq!(logs[0].transaction_index, 2);
            assert_eq!(logs[0].log_index, 2);
        }
    }

    /// `eth_getLogs` SHALL be answered with its logs serialized as the logs are, byte for
    /// byte, parsing to what the JSON-tree path answers, for results small enough to be
    /// serialized in place and large ones, and SHALL give the same error over the results
    /// limit.
    #[tokio::test]
    async fn serialized_logs_match_the_tree_path() {
        use crate::rpc::{dispatch_public_request, map_http_requests};
        use crate::test_utils::default_context_with_storage;

        let blocks = 2 * MIN_OFFLOADED_LOGS;
        let storage = store_with_one_log_per_block(blocks).await;
        let mut context = default_context_with_storage(storage.clone()).await;
        let address = format!("{:#x}", addr(1));
        for to in [3, blocks as u64] {
            let filter = json!({"fromBlock": "0x1", "toBlock": hex(to), "address": address});
            let req = rpc_call("eth_getLogs", json!([filter]));
            let Ok(RpcOutput::Raw(raw)) = dispatch_public_request(&req, &context).await else {
                panic!("{filter}: expected a serialized result");
            };
            let parsed =
                LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![filter.clone()])))
                    .unwrap();
            let logs = fetch_logs_with_filter(&parsed, storage.clone(), &LogQueryLimits::default())
                .await
                .unwrap();
            assert_eq!(logs.len(), to as usize, "{filter}");
            assert_eq!(raw.as_ref(), serde_json::to_vec(&logs).unwrap().as_slice());
            let tree = map_http_requests(&req, context.clone()).await.unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap(), tree);
        }
        context.log_query_limits = LogQueryLimits::new(
            DEFAULT_MAX_BLOCKS_PER_FILTER,
            5,
            DEFAULT_MAX_LOG_QUERY_WORK,
            DEFAULT_LOG_QUERY_WORK_BUDGET,
        );
        let req = rpc_call(
            "eth_getLogs",
            json!([{"fromBlock": "0x1", "toBlock": "0x9", "address": address}]),
        );
        let direct = dispatch_public_request(&req, &context).await.unwrap_err();
        let tree = map_http_requests(&req, context.clone()).await.unwrap_err();
        assert_eq!(format!("{direct:?}"), format!("{tree:?}"));
        assert!(
            format!("{direct:?}").contains("retry with the range 1-5"),
            "{direct:?}"
        );
    }

    /// Collecting a block's logs SHALL hash only the transactions with a matching log of
    /// a successful receipt, and none when no log matches.
    #[test]
    fn only_transactions_with_matching_logs_are_hashed() {
        use ethrex_common::types::{LegacyTransaction, Log, Receipt, Transaction, TxType};

        let body = BlockBody {
            transactions: (0..5)
                .map(|nonce| {
                    Transaction::LegacyTransaction(LegacyTransaction {
                        nonce,
                        ..Default::default()
                    })
                })
                .collect(),
            ommers: Default::default(),
            withdrawals: Default::default(),
        };
        let log_from = |address: u64| Log {
            address: addr(address),
            topics: vec![topic(1)],
            data: Default::default(),
        };
        // Transaction 1 failed with a log from address 1; transaction 3 logged from it.
        let receipts: Vec<Receipt> = [(true, 2), (false, 1), (true, 2), (true, 1), (true, 2)]
            .into_iter()
            .map(|(succeeded, address)| {
                Receipt::new(TxType::Legacy, succeeded, 21000, vec![log_from(address)])
            })
            .collect();
        let hashed = |body: &BlockBody| -> Vec<bool> {
            body.transactions
                .iter()
                .map(|transaction| match transaction {
                    Transaction::LegacyTransaction(tx) => tx.inner_hash.get().is_some(),
                    _ => unreachable!(),
                })
                .collect()
        };
        let header = BlockHeader::default();
        let collect = |body: &BlockBody, address: u64| {
            let wanted = [addr(address)];
            let addresses = addr_set(&wanted);
            let mut logs = Vec::new();
            collect_receipt_logs(&header, body, &receipts, &addresses, &[], &mut logs).unwrap();
            logs
        };

        let unmatched = body.clone();
        assert!(collect(&unmatched, 9).is_empty());
        assert_eq!(hashed(&unmatched), vec![false; 5]);

        let matched = body.clone();
        let logs = collect(&matched, 1);
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].transaction_index, 3);
        assert_eq!(hashed(&matched), vec![false, false, false, true, false]);
        assert_eq!(
            logs[0].transaction_hash,
            body.transactions[3].hash(&NativeCrypto)
        );
    }

    /// How much of a test block the store holds.
    #[derive(Clone, Copy)]
    enum Stored {
        /// Its body and all its receipts.
        Whole,
        /// Its header and its receipts, not its body.
        NoBody,
        /// Its body and only its first receipts, this many.
        Receipts(usize),
        /// Its body and its receipts, in order, each stored at the index this lists in its
        /// place rather than at its own.
        ReceiptsAt(&'static [u64]),
    }

    /// [`store_with_blocks`] with block `n` stored as `stored(n)` says.
    async fn store_with_parts(blocks: &[Vec<TestTx>], stored: impl Fn(u64) -> Stored) -> Store {
        store_with_parts_and_blooms(blocks, stored, |_, bloom| bloom).await
    }

    /// [`store_with_parts`] with block `n`'s header bloom `bloom(n, the bloom of its logs)`.
    async fn store_with_parts_and_blooms(
        blocks: &[Vec<TestTx>],
        stored: impl Fn(u64) -> Stored,
        bloom: impl Fn(u64, Bloom) -> Bloom,
    ) -> Store {
        use ethrex_common::types::{
            Block, LegacyTransaction, Log, Receipt, Transaction, TxType, bloom_from_logs,
        };
        use ethrex_storage::EngineType;

        let storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        storage.update_earliest_block_number(0).await.unwrap();
        let mut canonical = Vec::new();
        for (number, txs) in blocks.iter().enumerate() {
            let number = number as u64;
            let mut transactions = Vec::new();
            let mut receipts = Vec::new();
            let mut logged = Vec::new();
            for (nonce, (succeeded, logs)) in txs.iter().enumerate() {
                transactions.push(Transaction::LegacyTransaction(LegacyTransaction {
                    nonce: number * 100 + nonce as u64,
                    ..Default::default()
                }));
                let logs: Vec<Log> = logs
                    .iter()
                    .map(|(address, topics)| Log {
                        address: addr(*address),
                        topics: topics.iter().map(|t| topic(*t)).collect(),
                        data: Default::default(),
                    })
                    .collect();
                if *succeeded {
                    logged.extend(logs.iter().cloned());
                }
                receipts.push(Receipt::new(TxType::Legacy, *succeeded, 21000, logs));
            }
            let header = BlockHeader {
                number,
                timestamp: number * 12,
                logs_bloom: bloom(number, bloom_from_logs(&logged, &NativeCrypto)),
                ..Default::default()
            };
            let block = Block::new(
                header.clone(),
                BlockBody {
                    transactions,
                    ommers: Default::default(),
                    withdrawals: Default::default(),
                },
            );
            let hash = block.hash();
            match stored(number) {
                Stored::Whole => storage.add_block(block).await.unwrap(),
                Stored::NoBody => storage.add_block_headers(vec![header]).await.unwrap(),
                Stored::Receipts(kept) => {
                    storage.add_block(block).await.unwrap();
                    receipts.truncate(kept);
                }
                Stored::ReceiptsAt(indices) => {
                    storage.add_block(block).await.unwrap();
                    for (receipt, index) in std::mem::take(&mut receipts).into_iter().zip(indices) {
                        storage.add_receipt(hash, *index, receipt).await.unwrap();
                    }
                }
            }
            if !receipts.is_empty() {
                storage.add_receipts(hash, receipts).await.unwrap();
            }
            canonical.push((number, hash));
        }
        let (head_number, head_hash) = *canonical.last().unwrap();
        storage
            .forkchoice_update(canonical, head_number, head_hash, None, None)
            .await
            .unwrap();
        storage
    }

    /// `count` blocks of varied shape: empty ones, failed receipts, several transactions
    /// and several logs each, from addresses 1 to 5 with topics 1 to 7, and blocks whose
    /// bloom holds address 1 and topic 1 though no log of theirs has both.
    fn varied_chain(count: u64) -> Vec<Vec<TestTx>> {
        (0..count)
            .map(|n| {
                if n % 5 == 0 {
                    return vec![];
                }
                if n % 7 == 3 {
                    return vec![(true, vec![(1, vec![2]), (2, vec![1])])];
                }
                (0..n % 4 + 1)
                    .map(|i| {
                        let succeeded = !(i == 1 && n % 3 == 0);
                        let logs = (0..(n + i) % 3 + 1)
                            .map(|j| {
                                (
                                    (n + i + j) % 5 + 1,
                                    vec![(n * 3 + j) % 7 + 1, (i + j) % 7 + 1],
                                )
                            })
                            .collect();
                        (succeeded, logs)
                    })
                    .collect()
            })
            .collect()
    }

    /// What a scan answered: the logs and the last block they cover, or the error.
    type ScanOutcome = Result<(Vec<RpcLog>, BlockNumber), String>;

    /// Scans `from..=to` for `filter` (a JSON filter object) under `max_logs` one block at
    /// a time and in parallel, the parallel scan with scan permits when `with_permits`,
    /// asserts that both answer alike, logs, last block covered and errors included, and
    /// returns the answer.
    async fn assert_scans_match(
        storage: &Store,
        filter: &Value,
        range: (u64, u64),
        max_logs: Option<usize>,
        with_permits: bool,
    ) -> ScanOutcome {
        let cache = with_permits.then(|| Arc::new(RpcResultCache::default()));
        assert_scans_match_with(storage, filter, range, max_logs, cache.as_ref()).await
    }

    /// [`assert_scans_match`], the parallel scan with `cache`'s scan permits and its log
    /// headers and logs when given.
    async fn assert_scans_match_with(
        storage: &Store,
        filter: &Value,
        (from, to): (u64, u64),
        max_logs: Option<usize>,
        cache: Option<&Arc<RpcResultCache>>,
    ) -> ScanOutcome {
        let parsed =
            LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![filter.clone()]))).unwrap();
        let addresses = parsed.address_set();
        let matcher = Arc::new(BloomFilterMatcher::new(&addresses, &parsed.topics));
        let serial = scan_block_range_serially(
            storage,
            &matcher,
            &addresses,
            &parsed.topics,
            from,
            to,
            max_logs,
        )
        .await
        .map_err(|error| format!("{error:?}"));
        let scan_filter = Arc::new(LogScanFilter::new(&addresses, &parsed.topics));
        let hold = LogQueryHold::new(None);
        let parallel = scan_block_range(storage, &scan_filter, from, to, max_logs, cache, &hold)
            .await
            .map_err(|error| format!("{error:?}"));
        let shape = |outcome: &ScanOutcome| {
            outcome
                .as_ref()
                .map(|(logs, last)| (serde_json::to_vec(logs).unwrap(), *last))
                .map_err(Clone::clone)
        };
        assert_eq!(
            shape(&parallel),
            shape(&serial),
            "{filter} {from}-{to} max {max_logs:?}"
        );
        parallel
    }

    /// The scan reading blocks in parallel waves SHALL answer what the scan one block at a
    /// time answers, logs, their order, hashes and indices, and the last block covered,
    /// for unfiltered, address, topic and bloom false positive filters, over ranges of
    /// several waves, of one block and with no match, with no results limit and with
    /// limits that cut the scan in its first block, inside a wave and in a later wave.
    #[tokio::test]
    async fn parallel_scans_match_the_serial_scan() {
        let storage = store_with_blocks(&varied_chain(300)).await;
        let a = |n: u64| format!("{:#x}", addr(n));
        let t = |n: u64| format!("{:#x}", topic(n));
        let filters = [
            json!({}),
            json!({"address": a(1)}),
            json!({"address": [a(2), a(3)]}),
            json!({"topics": [t(1)]}),
            json!({"topics": [null, [t(2), t(5)]]}),
            json!({"address": a(1), "topics": [t(1)]}),
            json!({"address": a(9)}),
        ];
        let ranges = [(0, 299), (5, 150), (64, 64), (1, 1), (100, 103)];
        let limits = [None, Some(1), Some(10), Some(57), Some(300), Some(5_000)];
        let mut cut = 0;
        for filter in &filters {
            for range in ranges {
                for max_logs in limits {
                    let outcome = assert_scans_match(&storage, filter, range, max_logs, false)
                        .await
                        .unwrap();
                    cut += usize::from(outcome.1 < range.1);
                }
            }
        }
        // Some limits did cut the scans short.
        assert!(cut > 10, "{cut}");
        // The unfiltered scan of the whole chain reads several waves.
        let (logs, last) = assert_scans_match(&storage, &json!({}), (0, 299), None, true)
            .await
            .unwrap();
        assert_eq!(last, 299);
        let blocks: HashSet<u64> = logs.iter().map(|log| log.block_number).collect();
        assert!(blocks.len() > 2 * LOG_SCAN_WAVE_BLOCKS, "{}", blocks.len());
        // A cut in a later wave, with scan permits.
        let (logs, last) = assert_scans_match(&storage, &json!({}), (0, 299), Some(400), true)
            .await
            .unwrap();
        assert!(
            logs.len() <= 400 && last > LOG_SCAN_WAVE_BLOCKS as u64,
            "{last}"
        );
    }

    /// Scans across header chunks SHALL answer what the serial scan answers, with and
    /// without a cut in a later chunk.
    #[tokio::test]
    async fn parallel_scans_span_header_chunks() {
        let blocks = 2 * HEADER_CHUNK_SIZE + 10;
        let chain: Vec<Vec<TestTx>> = (0..blocks)
            .map(|n| {
                if n % 9 == 0 {
                    vec![(true, vec![(n % 3 + 1, vec![1]), (2, vec![2])])]
                } else {
                    vec![]
                }
            })
            .collect();
        let storage = store_with_blocks(&chain).await;
        for filter in [json!({}), json!({"address": format!("{:#x}", addr(1))})] {
            for max_logs in [None, Some(150), Some(260)] {
                assert_scans_match(&storage, &filter, (0, blocks - 1), max_logs, true)
                    .await
                    .unwrap();
                assert_scans_match(&storage, &filter, (500, blocks - 3), max_logs, false)
                    .await
                    .unwrap();
            }
        }
    }

    /// A block missing its body or receipts SHALL stop the parallel scan with the error the
    /// serial scan gives, for the first such block in block order whatever the order the
    /// waves read them in, unless a results limit cut the scan before it; and one at the
    /// earliest block, whose receipts are not kept, SHALL answer pruned history.
    #[tokio::test]
    async fn parallel_scans_report_the_first_missing_block() {
        let one_log = |address: u64| vec![(true, vec![(address, vec![1])])];
        let chain: Vec<Vec<TestTx>> = (0..60)
            .map(|n| match n {
                0 => vec![],
                40 => vec![
                    (true, vec![(1, vec![1])]),
                    (true, vec![(1, vec![1])]),
                    (true, vec![(1, vec![1])]),
                ],
                20 => one_log(2),
                _ => one_log(1),
            })
            .collect();
        let stored = |n: u64| match n {
            10 | 20 => Stored::NoBody,
            30 => Stored::Receipts(0),
            40 => Stored::Receipts(1),
            _ => Stored::Whole,
        };
        let storage = store_with_parts(&chain, stored).await;
        let everything = json!({});
        let address_2 = json!({"address": format!("{:#x}", addr(2))});
        let cases = vec![
            (
                &everything,
                (1, 59),
                None,
                "Could not get body for block 10",
            ),
            (
                &everything,
                (11, 59),
                None,
                "Could not get body for block 20",
            ),
            (&address_2, (1, 59), None, "Could not get body for block 20"),
            (
                &everything,
                (21, 59),
                None,
                "Missing receipt for block 30 tx 0",
            ),
            (
                &everything,
                (31, 59),
                None,
                "Missing receipt for block 40 tx 1",
            ),
            (&everything, (41, 59), None, ""),
            // Cut at block 6, before the first missing block.
            (&everything, (1, 59), Some(5), ""),
        ];
        // A cache shared by every scan, so the later ones find the complete blocks' logs
        // kept and the others read again, and one keeping only the log summaries.
        let shared = Arc::new(RpcResultCache::default());
        let summaries_only = Arc::new(RpcResultCache::without_block_logs());
        for _ in 0..2 {
            for (filter, range, max_logs, error) in &cases {
                for cache in [
                    None,
                    Some(Arc::new(RpcResultCache::default())),
                    Some(shared.clone()),
                    Some(summaries_only.clone()),
                ] {
                    let outcome = assert_scans_match_with(
                        &storage,
                        filter,
                        *range,
                        *max_logs,
                        cache.as_ref(),
                    )
                    .await;
                    match outcome {
                        Ok(_) => assert!(error.is_empty(), "{filter} {range:?}"),
                        Err(message) => assert!(
                            !error.is_empty() && message.contains(error),
                            "{filter} {range:?}: {message}"
                        ),
                    }
                }
            }
        }
        // Only complete blocks were kept, logs and summaries: never the ones missing a body
        // or receipts.
        for number in [10, 20, 30, 40] {
            let hash = storage.get_canonical_block_hash(number).await.unwrap();
            for cache in [&shared, &summaries_only] {
                assert!(
                    hash.is_none_or(|hash| cache.cached_block_logs(&hash).is_none()
                        && cache.cached_log_summary(&hash).is_none()),
                    "{number}"
                );
            }
        }
        let complete = storage.get_canonical_block_hash(41).await.unwrap().unwrap();
        assert!(shared.cached_block_logs(&complete).is_some());
        assert!(shared.cached_log_summary(&complete).is_some());
        assert!(summaries_only.cached_block_logs(&complete).is_none());
        assert!(summaries_only.cached_log_summary(&complete).is_some());
        // At the earliest block, the receipts missing are pruned history.
        storage.update_earliest_block_number(30).await.unwrap();
        let message = assert_scans_match(&storage, &everything, (30, 59), None, true)
            .await
            .unwrap_err();
        assert!(
            message.contains("PrunedHistoryUnavailable")
                && message.contains("receipts of block 30 are unavailable"),
            "{message}"
        );
    }

    /// Scans sharing a cache SHALL answer what the serial scan answers, logs, their order,
    /// hashes and indices, and the last block covered, the first time a block is read and
    /// every time after it from the log headers and logs kept, for unfiltered, address,
    /// topic, dense and bloom false positive filters, with and without results limits.
    #[tokio::test]
    async fn cached_scans_match_the_serial_scan_cold_and_warm() {
        let storage = store_with_blocks(&varied_chain(300)).await;
        let a = |n: u64| format!("{:#x}", addr(n));
        let t = |n: u64| format!("{:#x}", topic(n));
        let filters = [
            json!({}),
            json!({"address": a(1)}),
            json!({"address": [a(2), a(3)]}),
            json!({"topics": [t(1)]}),
            json!({"topics": [null, [t(2), t(5)]]}),
            json!({"address": a(1), "topics": [t(1)]}),
            json!({"address": a(9)}),
        ];
        let cache = Arc::new(RpcResultCache::default());
        for pass in 0..2 {
            for filter in &filters {
                for range in [(0, 299), (5, 150), (64, 64), (100, 103)] {
                    for max_logs in [None, Some(10), Some(300)] {
                        assert_scans_match_with(&storage, filter, range, max_logs, Some(&cache))
                            .await
                            .unwrap_or_else(|error| panic!("pass {pass}: {error}"));
                    }
                }
            }
        }
        // Blocks below the head had their log headers kept, and the blocks with logs their
        // logs, with the hashes of the transactions that logged.
        let block = storage.get_canonical_block_hash(5).await.unwrap().unwrap();
        assert!(cache.cached_log_header(&block).is_some());
        let mut kept_logs = 0;
        for number in 0..300 {
            let hash = storage
                .get_canonical_block_hash(number)
                .await
                .unwrap()
                .unwrap();
            if let Some(kept) = cache.cached_block_logs(&hash) {
                kept_logs += 1;
                for (tx_index, _, _) in &kept.logs {
                    assert!(kept.tx_hashes[*tx_index].get().is_some(), "{number}");
                }
            }
        }
        assert!(kept_logs > 100, "{kept_logs}");
    }

    /// On a chain longer than the store keeps canonical hashes of, scans sharing a cache
    /// SHALL answer what the serial scan answers over old heights too, cold and warm, and
    /// the cold scan SHALL keep the log headers it read for them.
    #[tokio::test]
    async fn cached_scans_cover_heights_older_than_the_kept_canonical_hashes() {
        let blocks = 4_400u64;
        let chain: Vec<Vec<TestTx>> = (0..blocks)
            .map(|n| {
                if n % 37 == 0 {
                    vec![(true, vec![(n % 3 + 1, vec![n % 5 + 1])])]
                } else {
                    vec![]
                }
            })
            .collect();
        let storage = store_with_blocks(&chain).await;
        let cache = Arc::new(RpcResultCache::default());
        let filters = [json!({}), json!({"address": format!("{:#x}", addr(2))})];
        for _ in 0..2 {
            for filter in &filters {
                for range in [(0, 499), (100, 140), (blocks - 300, blocks - 1)] {
                    assert_scans_match_with(&storage, filter, range, None, Some(&cache))
                        .await
                        .unwrap();
                }
            }
        }
        for number in [0, 250, 499] {
            let hash = storage
                .get_canonical_block_hash(number)
                .await
                .unwrap()
                .unwrap();
            assert!(cache.cached_log_header(&hash).is_some(), "{number}");
        }
    }

    /// After a reorg, scans sharing a cache filled before it SHALL answer what the serial
    /// scan answers on the new chain: what is kept is kept by block hash, and the blocks of
    /// the new chain have other hashes.
    #[tokio::test]
    async fn cached_scans_follow_a_reorg() {
        use ethrex_common::types::{
            Block, LegacyTransaction, Receipt, Transaction, TxType, bloom_from_logs,
        };
        let storage = store_with_blocks(&varied_chain(120)).await;
        let a = |n: u64| format!("{:#x}", addr(n));
        let filters = [
            json!({}),
            json!({"address": a(1)}),
            json!({"address": a(4)}),
        ];
        // One cache keeping the blocks' logs and their summaries, one keeping only the
        // summaries.
        let caches = [
            Arc::new(RpcResultCache::default()),
            Arc::new(RpcResultCache::without_block_logs()),
        ];
        for cache in &caches {
            for filter in &filters {
                assert_scans_match_with(&storage, filter, (0, 119), None, Some(cache))
                    .await
                    .unwrap();
            }
        }

        // Blocks 80 to 125 replaced by others with other logs.
        let mut canonical = Vec::new();
        for number in 80..=125u64 {
            let logs = vec![Log {
                address: addr(number % 4 + 1),
                topics: vec![topic(number % 7 + 1)],
                data: Default::default(),
            }];
            let header = BlockHeader {
                number,
                timestamp: number * 12 + 1,
                logs_bloom: bloom_from_logs(&logs, &NativeCrypto),
                extra_data: vec![0xb].into(),
                ..Default::default()
            };
            let transaction = Transaction::LegacyTransaction(LegacyTransaction {
                nonce: 1_000_000 + number,
                ..Default::default()
            });
            let block = Block::new(
                header,
                BlockBody {
                    transactions: vec![transaction],
                    ommers: Default::default(),
                    withdrawals: Default::default(),
                },
            );
            let hash = block.hash();
            storage.add_block(block).await.unwrap();
            storage
                .add_receipts(hash, vec![Receipt::new(TxType::Legacy, true, 21000, logs)])
                .await
                .unwrap();
            canonical.push((number, hash));
        }
        let (head_number, head_hash) = *canonical.last().unwrap();
        storage
            .forkchoice_update(canonical, head_number, head_hash, None, None)
            .await
            .unwrap();
        for cache in &caches {
            for filter in &filters {
                for _ in 0..2 {
                    let (logs, _) =
                        assert_scans_match_with(&storage, filter, (0, 125), None, Some(cache))
                            .await
                            .unwrap();
                    assert!(logs.iter().any(|log| log.block_number > 80) || *filter != json!({}));
                }
            }
        }
    }

    /// `count` blocks for log summaries: logs with no topic up to four, from addresses 1 to
    /// 3 with topics 1 to 5 at every position, empty blocks and failed receipts, so most
    /// blocks hold a filter's address or topic in some log, or at another position, without
    /// a log that matches.
    fn summary_chain(count: u64) -> Vec<Vec<TestTx>> {
        (0..count)
            .map(|n| {
                if n % 6 == 0 {
                    return vec![];
                }
                (0..n % 3 + 1)
                    .map(|i| {
                        let succeeded = !(i == 2 && n % 4 == 0);
                        let logs = (0..(n + i) % 4 + 1)
                            .map(|j| {
                                let topics = (0..(n + j) % 5)
                                    .map(|position| (n * 7 + i * 3 + j + position) % 5 + 1)
                                    .collect();
                                ((n + i + j) % 3 + 1, topics)
                            })
                            .collect();
                        (succeeded, logs)
                    })
                    .collect()
            })
            .collect()
    }

    /// Filters over [`summary_chain`]'s addresses and topics: wildcards, alternatives,
    /// topics at every position, a position past most logs' topics, and an address none
    /// logged.
    fn summary_filters() -> Vec<Value> {
        let a = |n: u64| format!("{:#x}", addr(n));
        let t = |n: u64| format!("{:#x}", topic(n));
        vec![
            json!({}),
            json!({"address": a(1)}),
            json!({"address": [a(2), a(3)]}),
            json!({"topics": [t(1)]}),
            json!({"topics": [null, null, t(2)]}),
            json!({"topics": [null, null, null, [t(4), t(5)]]}),
            json!({"topics": [[t(1), t(3)], null, t(2)]}),
            json!({"topics": [[null, t(1)], t(2)]}),
            json!({"topics": [null, null, null, null]}),
            json!({"address": a(1), "topics": [null, t(3)]}),
            json!({"address": [a(1), a(3)], "topics": [t(2), [t(4), t(1)], null, t(5)]}),
            json!({"address": a(9)}),
        ]
    }

    /// A block's log summary SHALL never rule out a block holding a log the filter matches,
    /// whatever position the matching topic is at and whichever alternative it is, and SHALL
    /// rule out blocks whose address and topics appear only at other positions.
    #[test]
    fn log_summaries_never_rule_out_a_matching_block() {
        let address_filters = [
            Value::Null,
            json!(format!("{:#x}", addr(1))),
            json!([format!("{:#x}", addr(2)), format!("{:#x}", addr(3))]),
        ];
        let t = |n: u64| json!(format!("{:#x}", topic(n)));
        let topic_filters = [
            json!([]),
            json!([null]),
            json!([t(1)]),
            json!([[t(1), t(2)]]),
            json!([[]]),
            json!([[null, t(1)]]),
            json!([null, t(2)]),
            json!([null, null, t(3)]),
            json!([null, null, [t(4), t(2)]]),
            json!([null, null, null, t(1)]),
            json!([null, null, null, [t(3), t(4)]]),
            json!([t(1), [t(2), t(3)], null, t(4)]),
            json!([null, null, null, null]),
        ];
        // Every list of up to 4 topics out of 4, from each of 3 addresses.
        let mut topic_lists: Vec<Vec<u64>> = vec![vec![]];
        let mut longest: Vec<Vec<u64>> = vec![vec![]];
        for _ in 0..4 {
            longest = longest
                .iter()
                .flat_map(|topics| (1..=4).map(|next| [topics.as_slice(), &[next]].concat()))
                .collect();
            topic_lists.extend(longest.iter().cloned());
        }
        let logs: Vec<Log> = (1..=3)
            .flat_map(|address| {
                topic_lists.iter().map(move |topics| Log {
                    address: addr(address),
                    topics: topics.iter().copied().map(topic).collect(),
                    data: Default::default(),
                })
            })
            .collect();
        // Blocks of every single log, and of up to 4 logs picked across the list.
        let mut blocks: Vec<Vec<&Log>> = vec![vec![]];
        blocks.extend(logs.iter().map(|log| vec![log]));
        for n in 0..4_000usize {
            blocks.push(
                (0..n % 4 + 1)
                    .map(|k| &logs[(n * 131 + k * 977) % logs.len()])
                    .collect(),
            );
        }
        for address_filter in &address_filters {
            for topic_filter in &topic_filters {
                let mut filter = json!({ "topics": topic_filter });
                if !address_filter.is_null() {
                    filter["address"] = address_filter.clone();
                }
                let parsed =
                    LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![filter.clone()])))
                        .unwrap();
                let addresses = parsed.address_set();
                let scan_filter = LogScanFilter::new(&addresses, &parsed.topics);
                let (mut matching, mut ruled_out) = (0, 0);
                for block in &blocks {
                    let summary = BlockLogSummary::of(
                        block
                            .iter()
                            .map(|log| (&log.address, log.topics.as_slice())),
                    )
                    .unwrap();
                    let matches = block
                        .iter()
                        .any(|log| log_matches(log, &addresses, &parsed.topics));
                    let may_match = scan_filter.may_match(&summary);
                    assert!(may_match || !matches, "{filter} ruled out {block:?}");
                    matching += usize::from(matches);
                    ruled_out += usize::from(!may_match);
                }
                assert!(matching > 0, "{filter} matches no block");
                // The empty block at least is always ruled out.
                assert!(ruled_out > 0, "{filter} rules out no block");
            }
        }

        // Address 1 and topic 1 logged, but topic 1 never at position 1.
        let block = [Log {
            address: addr(1),
            topics: vec![topic(1), topic(2), topic(1)],
            data: Default::default(),
        }];
        let summary = BlockLogSummary::of(
            block
                .iter()
                .map(|log| (&log.address, log.topics.as_slice())),
        )
        .unwrap();
        let address_1 = addr(1);
        let addresses: HashSet<&H160> = std::iter::once(&address_1).collect();
        for (topics, may_match) in [
            (
                vec![TopicFilter::Topic(None), TopicFilter::Topic(Some(topic(1)))],
                false,
            ),
            (
                vec![TopicFilter::Topic(None), TopicFilter::Topic(Some(topic(2)))],
                true,
            ),
            (
                vec![
                    TopicFilter::Topic(None),
                    TopicFilter::Topic(None),
                    TopicFilter::Topics(vec![Some(topic(3)), Some(topic(1))]),
                ],
                true,
            ),
            (vec![TopicFilter::Topic(None); 4], false),
        ] {
            let scan_filter = LogScanFilter::new(&addresses, &topics);
            assert_eq!(scan_filter.may_match(&summary), may_match, "{topics:?}");
        }
    }

    /// Scans with only the blocks' log summaries kept SHALL answer what the serial scan
    /// answers, cold and warm, for filters with topics at every position, alternatives and
    /// wildcards, over blocks whose header blooms let every filter through, and SHALL rule
    /// out blocks by their summaries once warm.
    #[tokio::test]
    async fn summary_only_scans_match_the_serial_scan() {
        let chain = summary_chain(400);
        // Every third block's bloom is saturated, as busy mainnet blocks' are.
        let storage = store_with_parts_and_blooms(
            &chain,
            |_| Stored::Whole,
            |number, bloom| {
                if number % 3 == 1 {
                    Bloom::repeat_byte(0xff)
                } else {
                    bloom
                }
            },
        )
        .await;
        let cache = Arc::new(RpcResultCache::without_block_logs());
        for run in 0..2 {
            for filter in &summary_filters() {
                for range in [(0, 399), (7, 130), (64, 64), (200, 203)] {
                    for max_logs in [None, Some(10), Some(300)] {
                        assert_scans_match_with(&storage, filter, range, max_logs, Some(&cache))
                            .await
                            .unwrap_or_else(|error| panic!("run {run}: {error}"));
                    }
                }
            }
        }
        assert!(
            cache.summary_rejections() > 1_000,
            "{}",
            cache.summary_rejections()
        );
        let mut summaries = 0;
        for number in 0..400 {
            let hash = storage
                .get_canonical_block_hash(number)
                .await
                .unwrap()
                .unwrap();
            assert!(cache.cached_block_logs(&hash).is_none(), "{number}");
            summaries += usize::from(cache.cached_log_summary(&hash).is_some());
        }
        assert!(summaries > 300, "{summaries}");
    }

    /// After a reorg across a header chunk boundary, scans whose cache holds only the log
    /// summaries of the old chain SHALL answer what the serial scan answers on the new one.
    #[tokio::test]
    async fn summary_only_scans_follow_a_reorg_across_chunks() {
        use ethrex_common::types::{
            Block, LegacyTransaction, Receipt, Transaction, TxType, bloom_from_logs,
        };
        let blocks = HEADER_CHUNK_SIZE + 100;
        let storage = store_with_blocks(&summary_chain(blocks)).await;
        // Read in two header chunks, the second from block `HEADER_CHUNK_SIZE` on.
        let range = (0, blocks - 1);
        let cache = Arc::new(RpcResultCache::without_block_logs());
        for filter in &summary_filters() {
            assert_scans_match_with(&storage, filter, range, None, Some(&cache))
                .await
                .unwrap();
        }

        // The blocks around the chunk boundary replaced by others, each logging address 3
        // with topic 4 at position 2.
        let mut canonical = Vec::new();
        for number in HEADER_CHUNK_SIZE - 20..blocks {
            let logs = vec![Log {
                address: addr(3),
                topics: vec![topic(number % 5 + 1), topic(1), topic(4)],
                data: Default::default(),
            }];
            let header = BlockHeader {
                number,
                timestamp: number * 12 + 1,
                logs_bloom: bloom_from_logs(&logs, &NativeCrypto),
                extra_data: vec![0xb].into(),
                ..Default::default()
            };
            let transaction = Transaction::LegacyTransaction(LegacyTransaction {
                nonce: 1_000_000 + number,
                ..Default::default()
            });
            let block = Block::new(
                header,
                BlockBody {
                    transactions: vec![transaction],
                    ommers: Default::default(),
                    withdrawals: Default::default(),
                },
            );
            let hash = block.hash();
            storage.add_block(block).await.unwrap();
            storage
                .add_receipts(hash, vec![Receipt::new(TxType::Legacy, true, 21000, logs)])
                .await
                .unwrap();
            canonical.push((number, hash));
        }
        let (head_number, head_hash) = *canonical.last().unwrap();
        storage
            .forkchoice_update(canonical, head_number, head_hash, None, None)
            .await
            .unwrap();
        let t = |n: u64| format!("{:#x}", topic(n));
        let on_the_new_chain =
            json!({"address": format!("{:#x}", addr(3)), "topics": [null, null, t(4)]});
        for _ in 0..2 {
            for filter in summary_filters().iter().chain([&on_the_new_chain]) {
                assert_scans_match_with(&storage, filter, range, None, Some(&cache))
                    .await
                    .unwrap();
            }
        }
        let (logs, _) =
            assert_scans_match_with(&storage, &on_the_new_chain, range, None, Some(&cache))
                .await
                .unwrap();
        assert!(
            logs.iter()
                .any(|log| log.block_number >= HEADER_CHUNK_SIZE - 20
                    && log.block_number < HEADER_CHUNK_SIZE),
            "no log before the chunk boundary"
        );
        assert!(
            logs.iter().any(|log| log.block_number >= HEADER_CHUNK_SIZE),
            "no log after the chunk boundary"
        );
    }

    /// Replaces the canonical blocks from `first` to `last` with others, each logging
    /// address 3 with topic 4 at position 2 and `tag` in its extra data, so each call makes
    /// blocks of other hashes.
    async fn reorganize(storage: &Store, first: BlockNumber, last: BlockNumber, tag: u8) {
        use ethrex_common::types::{
            Block, LegacyTransaction, Receipt, Transaction, TxType, bloom_from_logs,
        };
        let mut canonical = Vec::new();
        for number in first..=last {
            let logs = vec![Log {
                address: addr(3),
                topics: vec![topic(number % 5 + 1), topic(1), topic(4)],
                data: Default::default(),
            }];
            let header = BlockHeader {
                number,
                timestamp: number * 12 + 1,
                logs_bloom: bloom_from_logs(&logs, &NativeCrypto),
                extra_data: vec![tag].into(),
                ..Default::default()
            };
            let transaction = Transaction::LegacyTransaction(LegacyTransaction {
                nonce: 1_000_000 + number,
                ..Default::default()
            });
            let block = Block::new(
                header,
                BlockBody {
                    transactions: vec![transaction],
                    ommers: Default::default(),
                    withdrawals: Default::default(),
                },
            );
            let hash = block.hash();
            storage.add_block(block).await.unwrap();
            storage
                .add_receipts(hash, vec![Receipt::new(TxType::Legacy, true, 21000, logs)])
                .await
                .unwrap();
            canonical.push((number, hash));
        }
        let (head_number, head_hash) = *canonical.last().unwrap();
        storage
            .forkchoice_update(canonical, head_number, head_hash, None, None)
            .await
            .unwrap();
    }

    /// A chain reorganized while one scan reads it, between the reads of the two header runs
    /// of a chunk, whichever reads first, or between two chunks, SHALL not mix two chains
    /// in one answer: the scan SHALL start over and answer what the serial scan answers on
    /// the new chain, each log from the block the chain holds at its height.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scans_read_one_chain_when_it_reorganizes_between_runs() {
        let blocks = HEADER_CHUNK_SIZE + 64;
        let storage = store_with_blocks(&summary_chain(blocks)).await;
        // The range, the first block replaced, and the run a reorganization goes before:
        // `None` for right after whichever run reads first, while the other waits for it.
        let cases = [
            ((0, 63), 20, None),
            (
                (0, HEADER_CHUNK_SIZE + 40),
                HEADER_CHUNK_SIZE - 10,
                Some(HEADER_CHUNK_SIZE),
            ),
        ];
        for (case, ((from, to), replaced_from, before_run)) in cases.into_iter().enumerate() {
            // Whether a run took the read the reorganization follows, whether the chain was
            // reorganized, and how many times the range's first run was read.
            let state = Arc::new((
                std::sync::Mutex::new((false, false, 0)),
                std::sync::Condvar::new(),
            ));
            let cache = Arc::new(RpcResultCache::default());
            let handle = tokio::runtime::Handle::current();
            let (hook_state, hook_storage) = (state.clone(), storage.clone());
            let tag = u8::try_from(case + 1).unwrap();
            cache.set_header_run_hook(Arc::new(move |first, read| {
                let (lock, reorganized) = &*hook_state;
                let mut follows_read = false;
                {
                    let mut state = lock.lock().unwrap();
                    if first == from {
                        state.2 += 1;
                    }
                    match before_run {
                        Some(run) if run == first && !state.1 => {
                            handle.block_on(reorganize(
                                &hook_storage,
                                replaced_from,
                                blocks - 1,
                                tag,
                            ));
                            state.1 = true;
                        }
                        Some(_) => {}
                        None if !state.0 => {
                            state.0 = true;
                            follows_read = true;
                        }
                        None => {
                            while !state.1 {
                                state = reorganized.wait(state).unwrap();
                            }
                        }
                    }
                }
                read();
                if follows_read {
                    handle.block_on(reorganize(&hook_storage, replaced_from, blocks - 1, tag));
                    lock.lock().unwrap().1 = true;
                    reorganized.notify_all();
                }
            }));

            let filter = json!({});
            let parsed =
                LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![filter.clone()])))
                    .unwrap();
            let addresses = parsed.address_set();
            let scan_filter = Arc::new(LogScanFilter::new(&addresses, &parsed.topics));
            let hold = LogQueryHold::new(None);
            let (logs, last) =
                scan_block_range(&storage, &scan_filter, from, to, None, Some(&cache), &hold)
                    .await
                    .unwrap();
            let (_, reorganized, first_run_reads) = *state.0.lock().unwrap();
            assert!(reorganized, "case {case}");
            assert_eq!(
                first_run_reads, 2,
                "case {case}: the scan did not start over"
            );

            let matcher = Arc::new(BloomFilterMatcher::new(&addresses, &parsed.topics));
            let serial = scan_block_range_serially(
                &storage,
                &matcher,
                &addresses,
                &parsed.topics,
                from,
                to,
                None,
            )
            .await
            .unwrap();
            assert_eq!(
                (serde_json::to_vec(&logs).unwrap(), last),
                (serde_json::to_vec(&serial.0).unwrap(), serial.1),
                "case {case}"
            );
            for log in &logs {
                assert_eq!(
                    storage
                        .get_canonical_block_hash(log.block_number)
                        .await
                        .unwrap(),
                    Some(log.block_hash),
                    "case {case}: block {}",
                    log.block_number
                );
            }
            assert!(
                logs.iter().any(|log| log.block_number < replaced_from)
                    && logs.iter().any(|log| log.block_number >= replaced_from),
                "case {case}"
            );
        }
    }

    /// Logs serialized in parallel SHALL be byte for byte what `serde_json::to_vec` gives,
    /// for no log, a few, around a chunk's size, and around and well past the parallel
    /// threshold.
    #[tokio::test]
    async fn logs_serialized_in_parallel_match_serde_json() {
        let chain: Vec<Vec<TestTx>> = (0..200)
            .map(|n| {
                vec![(
                    true,
                    (0..4).map(|i| ((n + i) % 3 + 1, vec![n, i])).collect(),
                )]
            })
            .collect();
        let storage = store_with_blocks(&chain).await;
        let (logs, _) = assert_scans_match(&storage, &json!({}), (0, 199), None, false)
            .await
            .unwrap();
        assert_eq!(logs.len(), 800);
        for len in [
            0,
            1,
            LOG_JSON_CHUNK_SIZE - 1,
            LOG_JSON_CHUNK_SIZE,
            LOG_JSON_CHUNK_SIZE + 1,
            PARALLEL_SERIALIZED_LOGS - 1,
            PARALLEL_SERIALIZED_LOGS,
            PARALLEL_SERIALIZED_LOGS + 1,
            3 * LOG_JSON_CHUNK_SIZE,
            3 * LOG_JSON_CHUNK_SIZE + 1,
            500,
            800,
        ] {
            let json = serialize_logs(&logs[..len]).unwrap();
            assert_eq!(
                json,
                serde_json::to_vec(&logs[..len]).unwrap(),
                "{len} logs"
            );
        }
    }

    /// A log scan's filter SHALL accept exactly the logs the filter's addresses and topics
    /// accept, for no address, one, or several with repeats, and topic positions that are
    /// wildcards, one topic or several, including wildcard positions a log must still reach.
    #[test]
    fn scan_filter_matches_as_the_filter_does() {
        let address_filters = [
            Value::Null,
            json!(format!("{:#x}", addr(1))),
            json!([format!("{:#x}", addr(1))]),
            json!([
                format!("{:#x}", addr(1)),
                format!("{:#x}", addr(2)),
                format!("{:#x}", addr(1))
            ]),
        ];
        let t = |n: u64| json!(format!("{:#x}", topic(n)));
        let topic_filters = [
            json!([]),
            json!([null]),
            json!([t(1)]),
            json!([[t(1)]]),
            json!([[t(1), t(2)]]),
            json!([[]]),
            json!([[null, t(1)]]),
            json!([t(1), null]),
            json!([null, t(2)]),
            json!([t(1), [t(2), t(3)]]),
            json!([null, null, null]),
            json!([[t(1)], [t(2)], [t(3), t(1)]]),
        ];
        // Every list of up to 3 topics out of 3, from each of 3 addresses.
        let mut topic_lists: Vec<Vec<u64>> = vec![vec![]];
        let mut longest: Vec<Vec<u64>> = vec![vec![]];
        for _ in 0..3 {
            longest = longest
                .iter()
                .flat_map(|topics| (1..=3).map(|next| [topics.as_slice(), &[next]].concat()))
                .collect();
            topic_lists.extend(longest.iter().cloned());
        }
        let logs: Vec<Log> = (1..=3)
            .flat_map(|address| {
                topic_lists.iter().map(move |topics| Log {
                    address: addr(address),
                    topics: topics.iter().copied().map(topic).collect(),
                    data: Default::default(),
                })
            })
            .collect();
        assert_eq!(logs.len(), 3 * (1 + 3 + 9 + 27));
        for address_filter in &address_filters {
            for topic_filter in &topic_filters {
                let mut filter = json!({ "topics": topic_filter });
                if !address_filter.is_null() {
                    filter["address"] = address_filter.clone();
                }
                let parsed =
                    LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![filter.clone()])))
                        .unwrap();
                let addresses = parsed.address_set();
                let scan_filter = LogScanFilter::new(&addresses, &parsed.topics);
                let mut accepted = 0;
                for log in &logs {
                    let expected = log_matches(log, &addresses, &parsed.topics);
                    assert_eq!(
                        scan_filter.matches(&log.address, &log.topics),
                        expected,
                        "{filter} {log:?}"
                    );
                    accepted += usize::from(expected);
                }
                assert!(accepted > 0, "{filter} accepts no log");
            }
        }
    }

    #[test]
    fn logs_filter_parse_canonicalizes_wildcard_topics_and_enforces_caps() {
        // Wildcard topic arrays containing `null` must canonicalize immediately to Topic(None).
        let wildcard_only = json!({
            "topics": [vec![Value::Null; 256], [format!("{:#x}", topic(1)), Value::Null]]
        });
        let parsed =
            LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![wildcard_only]))).unwrap();
        assert_eq!(
            parsed.topics,
            vec![TopicFilter::Topic(None), TopicFilter::Topic(None)]
        );

        // Exactly 4 topic positions is allowed; 5 topic positions is rejected.
        let four_topics = json!({"topics": [null, null, null, null]});
        assert_eq!(
            LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![four_topics])))
                .unwrap()
                .topics
                .len(),
            MAX_LOG_FILTER_TOPICS
        );
        let five_topics = json!({"topics": [null, null, null, null, null]});
        assert!(matches!(
            LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![five_topics]))),
            Err(RpcErr::BadParams(msg)) if msg == "exceed max topics"
        ));

        // Oversized address array (> MAX_LOG_FILTER_ADDRESSES) is rejected.
        let max_addrs = json!({"address": address_list(1, MAX_LOG_FILTER_ADDRESSES as u64)});
        assert!(LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![max_addrs]))).is_ok());
        let too_many_addrs =
            json!({"address": address_list(1, MAX_LOG_FILTER_ADDRESSES as u64 + 1)});
        assert!(matches!(
            LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![too_many_addrs]))),
            Err(RpcErr::BadParams(msg)) if msg.contains("exceed max addresses")
        ));

        // Oversized per-position topic array (> MAX_LOG_FILTER_TOPICS_PER_POSITION) is rejected,
        // including all-null arrays, with the per-position error message.
        let too_many_nulls =
            json!({"topics": [vec![Value::Null; MAX_LOG_FILTER_TOPICS_PER_POSITION + 1]]});
        assert!(matches!(
            LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![too_many_nulls]))),
            Err(RpcErr::BadParams(msg)) if msg.contains("exceed max topics per search position")
        ));
        let too_many_hashes = json!({
            "topics": [(0..=MAX_LOG_FILTER_TOPICS_PER_POSITION)
                .map(|i| format!("{:#x}", topic(i as u64)))
                .collect::<Vec<_>>()]
        });
        assert!(matches!(
            LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![too_many_hashes]))),
            Err(RpcErr::BadParams(msg)) if msg.contains("exceed max topics per search position")
        ));
    }

    /// A block of two transactions whose receipts are stored at indices 0 and 2 SHALL be
    /// answered as missing its receipt 1, with or without a cache, by any filter its header
    /// bloom lets through, including one matching only the log of the receipt stored past the
    /// gap, SHALL pair no log with another transaction than its own, and SHALL keep neither its
    /// logs nor their summary.
    #[tokio::test]
    async fn receipts_stored_past_a_missing_one_are_never_kept() {
        let chain: Vec<Vec<TestTx>> = vec![
            vec![],
            vec![(true, vec![(1, vec![1])]), (true, vec![(2, vec![2])])],
        ];
        let storage = store_with_parts(&chain, |number| match number {
            1 => Stored::ReceiptsAt(&[0, 2]),
            _ => Stored::Whole,
        })
        .await;
        let hash = storage.get_canonical_block_hash(1).await.unwrap().unwrap();
        let (receipt_count, logs) = storage.scan_block_logs_sync(&hash, |_, _| true).unwrap();
        assert_eq!(receipt_count, 1);
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].2.address, addr(1));

        let a = |n: u64| format!("{:#x}", addr(n));
        let caches = [
            None,
            Some(Arc::new(RpcResultCache::default())),
            Some(Arc::new(RpcResultCache::without_block_logs())),
        ];
        for cache in &caches {
            for run in 0..2 {
                for (filter, missing) in [
                    (json!({}), true),
                    (json!({"address": a(1)}), true),
                    (json!({"address": a(2)}), true),
                    // Ruled out by the header bloom, so its receipts are never read.
                    (json!({"address": a(9)}), false),
                ] {
                    let parsed = LogsFilter::parse(&crate::test_utils::raw_params(&Some(vec![
                        filter.clone(),
                    ])))
                    .unwrap();
                    let addresses = parsed.address_set();
                    let scan_filter = Arc::new(LogScanFilter::new(&addresses, &parsed.topics));
                    let hold = LogQueryHold::new(None);
                    let scanned =
                        scan_block_range(&storage, &scan_filter, 0, 1, None, cache.as_ref(), &hold)
                            .await;
                    match scanned {
                        Err(error) => {
                            assert!(missing, "run {run}: {filter}: {error:?}");
                            assert!(
                                format!("{error:?}").contains("Missing receipt for block 1 tx 1"),
                                "run {run}: {filter}: {error:?}"
                            );
                        }
                        Ok((logs, last)) => {
                            assert!(!missing, "run {run}: {filter}: {logs:?}");
                            assert_eq!((logs.len(), last), (0, 1), "run {run}: {filter}");
                        }
                    }
                }
            }
            if let Some(cache) = cache {
                assert!(cache.cached_block_logs(&hash).is_none());
                assert!(cache.cached_log_summary(&hash).is_none());
            }
        }
    }
}
