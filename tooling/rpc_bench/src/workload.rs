//! The workload bundle: validated requests grouped into targets, saved as a directory.
//!
//! ```text
//! <dir>/workload.json        metadata, harvest parameters, target list
//! <dir>/<target>.jsonl       one validated request per line
//! ```
//!
//! A *target* is the unit a sweep steps through (one JSON-RPC method, or one batch
//! size). Its requests are tagged with a *variant* (for example hydrated vs hash-only
//! blocks) so a single run reports each variant on its own line.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Cost class of a target; each class has its own default sweep rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    Cheap,
    Medium,
    Heavy,
    Batch,
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Cheap => "cheap",
            Class::Medium => "medium",
            Class::Heavy => "heavy",
            Class::Batch => "batch",
        }
    }
}

/// Every target the harvester can produce, in sweep order.
pub const TARGETS: &[(&str, Class)] = &[
    ("eth_syncing", Class::Cheap),
    ("eth_chainId", Class::Cheap),
    ("eth_blockNumber", Class::Cheap),
    ("eth_gasPrice", Class::Cheap),
    ("eth_getTransactionCount", Class::Cheap),
    ("eth_getBalance", Class::Cheap),
    ("eth_call", Class::Medium),
    ("eth_getTransactionReceipt", Class::Medium),
    ("eth_getBlockByNumber", Class::Medium),
    ("eth_getBlockByHash", Class::Medium),
    ("eth_getBlockReceipts", Class::Medium),
    ("batch10", Class::Batch),
    ("batch50", Class::Batch),
    ("eth_simulateV1", Class::Heavy),
    ("eth_callBundle", Class::Heavy),
    ("debug_traceBlockByNumber", Class::Heavy),
    ("debug_traceBlockByHash", Class::Heavy),
];

/// Targets whose requests need the state of a recent block. The node keeps state for
/// about 128 blocks, so these are re-resolved near the head before each run.
pub const HEAD_RELATIVE_TARGETS: &[&str] = &[
    "eth_callBundle",
    "debug_traceBlockByNumber",
    "debug_traceBlockByHash",
];

/// Targets with a cold pool: historical reads that a node can keep in memory once served.
/// A cold pool lives in the [`COLD_DIR`] subdirectory of a workload, as a workload bundle
/// of its own, so the targets above never draw from it.
pub const COLD_TARGETS: &[&str] = &[
    "eth_getTransactionReceipt",
    "eth_getBlockByNumber",
    "eth_getBlockByHash",
    "eth_getBlockReceipts",
];

pub const COLD_DIR: &str = "cold";

/// Splits `target:variant` into its parts; a bare `target` has no variant.
pub fn split_key(key: &str) -> (&str, Option<&str>) {
    match key.split_once(':') {
        Some((target, variant)) => (target, Some(variant)),
        None => (key, None),
    }
}

pub fn class_of(target: &str) -> Option<Class> {
    TARGETS
        .iter()
        .find(|(name, _)| *name == target)
        .map(|(_, class)| *class)
}

pub fn is_head_relative(target: &str) -> bool {
    HEAD_RELATIVE_TARGETS.contains(&target)
}

/// The production mix of a block builder and relay, by share of calls. Weights name a
/// target (all of its variants share it equally) or `target:variant`.
pub const BUILDER_RELAY_MIX: &[(&str, f64)] = &[
    ("eth_simulateV1", 18.0),
    ("eth_getTransactionCount", 16.0),
    ("eth_getBalance", 15.0),
    ("eth_callBundle", 10.0),
    ("eth_syncing", 9.0),
    ("eth_getBlockByNumber", 7.0),
    ("eth_chainId", 6.0),
    ("eth_getTransactionReceipt", 5.0),
    ("eth_blockNumber", 4.0),
    ("eth_gasPrice", 3.0),
    ("eth_getBlockByHash", 3.0),
    ("eth_call", 2.5),
    ("eth_getBlockReceipts", 1.0),
    ("debug_traceBlockByNumber", 0.5),
];

/// One validated request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub variant: String,
    /// The full JSON-RPC request object, or an array of them for a batch.
    pub body: Value,
    /// Fingerprint of the result at harvest time, for results that never change
    /// (blocks, receipts and transactions by number or hash).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// The block a head-relative request is pinned to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<u64>,
}

impl Request {
    pub fn new(variant: &str, body: Value) -> Self {
        Self {
            variant: variant.to_string(),
            body,
            fingerprint: None,
            block: None,
        }
    }

    /// The number of calls in a batch body, `None` for a single request.
    pub fn batch_len(&self) -> Option<usize> {
        self.body.as_array().map(Vec::len)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetInfo {
    pub name: String,
    pub class: Class,
    pub head_relative: bool,
    pub requests: usize,
    pub variants: BTreeMap<String, usize>,
    /// Candidates the harvester built but dropped because the node did not answer them
    /// with a usable result.
    pub rejected: usize,
}

/// Parameters for re-resolving head-relative targets against a newer head.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeadRelativeParams {
    pub seed: u64,
    /// Number of distinct recent blocks to pin.
    pub blocks: usize,
    /// Pinned blocks are drawn from `head - depth_max ..= head - depth_min`.
    pub depth_min: u64,
    pub depth_max: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkloadMeta {
    pub tool_version: String,
    pub url: String,
    pub chain_id: u64,
    pub created_at_unix: u64,
    pub seed: u64,
    pub head: u64,
    /// Oldest block whose body the node still serves.
    pub body_floor: u64,
    /// Lowest block sampled for historical reads.
    pub sample_from: u64,
    pub harvest_blocks: u64,
    pub head_relative: HeadRelativeParams,
    pub targets: Vec<TargetInfo>,
}

#[derive(Debug, Clone)]
pub struct Target {
    pub name: String,
    pub class: Class,
    pub requests: Vec<Request>,
    pub rejected: usize,
}

impl Target {
    /// The same target with only the requests of one variant.
    pub fn only_variant(&self, variant: &str) -> Target {
        Target {
            name: self.name.clone(),
            class: self.class,
            requests: self
                .requests
                .iter()
                .filter(|request| request.variant == variant)
                .cloned()
                .collect(),
            rejected: 0,
        }
    }

    pub fn info(&self) -> TargetInfo {
        let mut variants = BTreeMap::new();
        for request in &self.requests {
            *variants.entry(request.variant.clone()).or_insert(0) += 1;
        }
        TargetInfo {
            name: self.name.clone(),
            class: self.class,
            head_relative: is_head_relative(&self.name),
            requests: self.requests.len(),
            variants,
            rejected: self.rejected,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Workload {
    pub meta: WorkloadMeta,
    pub targets: Vec<Target>,
}

impl Workload {
    pub fn target(&self, name: &str) -> Option<&Target> {
        self.targets.iter().find(|t| t.name == name)
    }

    pub fn replace_target(&mut self, target: Target) {
        match self.targets.iter_mut().find(|t| t.name == target.name) {
            Some(existing) => *existing = target,
            None => self.targets.push(target),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let mut meta = self.meta.clone();
        meta.targets = self.targets.iter().map(Target::info).collect();
        let meta_path = dir.join("workload.json");
        fs::write(&meta_path, serde_json::to_vec_pretty(&meta)?)
            .with_context(|| format!("writing {}", meta_path.display()))?;
        for target in &self.targets {
            let path = dir.join(format!("{}.jsonl", target.name));
            let file =
                fs::File::create(&path).with_context(|| format!("creating {}", path.display()))?;
            let mut out = BufWriter::new(file);
            for request in &target.requests {
                serde_json::to_writer(&mut out, request)?;
                out.write_all(b"\n")?;
            }
            out.flush()?;
        }
        Ok(())
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let meta_path = dir.join("workload.json");
        let meta: WorkloadMeta = serde_json::from_slice(
            &fs::read(&meta_path).with_context(|| format!("reading {}", meta_path.display()))?,
        )
        .with_context(|| format!("parsing {}", meta_path.display()))?;
        let mut targets = Vec::with_capacity(meta.targets.len());
        for info in &meta.targets {
            ensure!(
                class_of(&info.name).is_some(),
                "unknown target {:?} in {}",
                info.name,
                meta_path.display()
            );
            let path = dir.join(format!("{}.jsonl", info.name));
            let file =
                fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?;
            let mut requests = Vec::with_capacity(info.requests);
            for (line_no, line) in BufReader::new(file).lines().enumerate() {
                let line = line?;
                if line.trim().is_empty() {
                    continue;
                }
                let request: Request = serde_json::from_str(&line)
                    .with_context(|| format!("{}:{}", path.display(), line_no + 1))?;
                requests.push(request);
            }
            targets.push(Target {
                name: info.name.clone(),
                class: info.class,
                requests,
                rejected: info.rejected,
            });
        }
        Ok(Self { meta, targets })
    }
}

/// A target's requests, serialized once and grouped by variant.
#[derive(Debug, Clone)]
pub struct Pool {
    pub target: String,
    pub class: Class,
    pub variants: Vec<String>,
    /// Entry indices of each variant, parallel to `variants`.
    pub by_variant: Vec<Vec<usize>>,
    pub entries: Vec<PoolEntry>,
}

#[derive(Debug, Clone)]
pub struct PoolEntry {
    pub body: Bytes,
    pub variant: usize,
    pub batch_len: Option<usize>,
    pub fingerprint: Option<String>,
    pub block: Option<u64>,
}

impl Pool {
    pub fn from_target(target: &Target) -> Result<Self> {
        let mut variants: Vec<String> = Vec::new();
        let mut by_variant: Vec<Vec<usize>> = Vec::new();
        let mut entries = Vec::with_capacity(target.requests.len());
        for request in &target.requests {
            let variant = match variants.iter().position(|v| *v == request.variant) {
                Some(index) => index,
                None => {
                    variants.push(request.variant.clone());
                    by_variant.push(Vec::new());
                    variants.len() - 1
                }
            };
            by_variant[variant].push(entries.len());
            entries.push(PoolEntry {
                body: Bytes::from(serde_json::to_vec(&request.body)?),
                variant,
                batch_len: request.batch_len(),
                fingerprint: request.fingerprint.clone(),
                block: request.block,
            });
        }
        Ok(Self {
            target: target.name.clone(),
            class: target.class,
            variants,
            by_variant,
            entries,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn variant_label(&self, variant: usize) -> String {
        variant_label(&self.target, &self.variants[variant])
    }

    /// Range of pinned blocks, for head-relative targets.
    pub fn pinned_range(&self) -> Option<(u64, u64)> {
        let blocks = self.entries.iter().filter_map(|e| e.block);
        let min = blocks.clone().min()?;
        let max = blocks.max()?;
        Some((min, max))
    }
}

pub fn variant_label(target: &str, variant: &str) -> String {
    if variant == "default" {
        target.to_string()
    } else {
        format!("{target}:{variant}")
    }
}

/// Weights per `(pool, variant)`, normalized to probabilities.
#[derive(Debug, Clone)]
pub struct MixWeights {
    /// `(pool index, variant index, weight)`
    pub slots: Vec<(usize, usize, f64)>,
}

impl MixWeights {
    /// Resolves weights keyed by `target` or `target:variant` against the loaded pools.
    /// A target weight is split equally among its variants.
    pub fn resolve(weights: &[(String, f64)], pools: &[Pool]) -> Result<Self> {
        let mut slots: Vec<(usize, usize, f64)> = Vec::new();
        for (key, weight) in weights {
            ensure!(
                weight.is_finite() && *weight >= 0.0,
                "weight for {key:?} must be a non-negative number"
            );
            if *weight == 0.0 {
                continue;
            }
            let (target, variant) = match key.split_once(':') {
                Some((target, variant)) => (target, Some(variant)),
                None => (key.as_str(), None),
            };
            let Some(pool_index) = pools.iter().position(|p| p.target == target) else {
                bail!("weight names target {target:?}, which the workload does not contain");
            };
            let pool = &pools[pool_index];
            ensure!(!pool.is_empty(), "target {target:?} has no requests");
            match variant {
                Some(variant) => {
                    let Some(variant_index) = pool.variants.iter().position(|v| v == variant)
                    else {
                        bail!("target {target:?} has no variant {variant:?}");
                    };
                    slots.push((pool_index, variant_index, *weight));
                }
                None => {
                    let share = weight / pool.variants.len() as f64;
                    for variant_index in 0..pool.variants.len() {
                        slots.push((pool_index, variant_index, share));
                    }
                }
            }
        }
        let total: f64 = slots.iter().map(|s| s.2).sum();
        ensure!(total > 0.0, "the mix has no weight on any target");
        for slot in &mut slots {
            slot.2 /= total;
        }
        Ok(Self { slots })
    }

    /// Parses a weights file: a JSON object of `"target" | "target:variant": weight`.
    pub fn parse_file(path: &Path) -> Result<Vec<(String, f64)>> {
        let text = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let map: BTreeMap<String, f64> = serde_json::from_slice(&text)
            .with_context(|| format!("{} must be a JSON object of weights", path.display()))?;
        Ok(map.into_iter().collect())
    }

    pub fn builder_relay() -> Vec<(String, f64)> {
        BUILDER_RELAY_MIX
            .iter()
            .map(|(name, weight)| (name.to_string(), *weight))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn target(name: &str, variants: &[(&str, usize)]) -> Target {
        let mut requests = Vec::new();
        for (variant, count) in variants {
            for i in 0..*count {
                requests.push(Request::new(
                    variant,
                    json!({"jsonrpc": "2.0", "id": 1, "method": name, "params": [i]}),
                ));
            }
        }
        Target {
            name: name.to_string(),
            class: class_of(name).unwrap_or(Class::Medium),
            requests,
            rejected: 0,
        }
    }

    #[test]
    fn builder_relay_mix_sums_to_one_hundred() {
        let total: f64 = BUILDER_RELAY_MIX.iter().map(|(_, w)| w).sum();
        assert!((total - 100.0).abs() < 1e-9);
        for (name, _) in BUILDER_RELAY_MIX {
            assert!(class_of(name).is_some(), "{name} is not a known target");
        }
    }

    #[test]
    fn target_weights_split_across_variants() {
        let pools = vec![
            Pool::from_target(&target(
                "eth_getBlockByNumber",
                &[("hashes", 3), ("full", 1)],
            ))
            .unwrap(),
            Pool::from_target(&target("eth_chainId", &[("default", 1)])).unwrap(),
        ];
        let weights = vec![
            ("eth_getBlockByNumber".to_string(), 6.0),
            ("eth_chainId".to_string(), 2.0),
        ];
        let mix = MixWeights::resolve(&weights, &pools).unwrap();
        let share = |pool: usize, variant: usize| {
            mix.slots
                .iter()
                .find(|s| s.0 == pool && s.1 == variant)
                .map(|s| s.2)
                .unwrap()
        };
        assert!((share(0, 0) - 0.375).abs() < 1e-12);
        assert!((share(0, 1) - 0.375).abs() < 1e-12);
        assert!((share(1, 0) - 0.25).abs() < 1e-12);
    }

    #[test]
    fn variant_weights_and_unknown_names() {
        let pools = vec![Pool::from_target(&target("eth_call", &[("a", 1), ("b", 1)])).unwrap()];
        let mix = MixWeights::resolve(&[("eth_call:b".to_string(), 1.0)], &pools).unwrap();
        assert_eq!(mix.slots, vec![(0, 1, 1.0)]);
        assert!(MixWeights::resolve(&[("eth_call:c".to_string(), 1.0)], &pools).is_err());
        assert!(MixWeights::resolve(&[("eth_nope".to_string(), 1.0)], &pools).is_err());
        assert!(MixWeights::resolve(&[("eth_call".to_string(), -1.0)], &pools).is_err());
        assert!(MixWeights::resolve(&[("eth_call".to_string(), 0.0)], &pools).is_err());
    }

    #[test]
    fn keys_and_variant_filters() {
        assert_eq!(split_key("eth_call"), ("eth_call", None));
        assert_eq!(
            split_key("eth_simulateV1:8block_mutating"),
            ("eth_simulateV1", Some("8block_mutating"))
        );
        let full = target("eth_getBlockByNumber", &[("hashes", 3), ("full", 2)]);
        let only = full.only_variant("full");
        assert_eq!(only.name, "eth_getBlockByNumber");
        assert_eq!(only.requests.len(), 2);
        assert!(only.requests.iter().all(|r| r.variant == "full"));
        assert!(full.only_variant("latest").requests.is_empty());
        for name in COLD_TARGETS {
            assert_eq!(class_of(name), Some(Class::Medium), "{name}");
        }
    }

    #[test]
    fn bundle_round_trips_through_disk() {
        let dir = std::env::temp_dir().join(format!("rpc-bench-wl-{}", std::process::id()));
        let mut batch = target("batch10", &[]);
        batch.requests.push(Request {
            variant: "mixed".to_string(),
            body: json!([{"id": 1}, {"id": 2}]),
            fingerprint: Some("00ff".to_string()),
            block: Some(7),
        });
        let workload = Workload {
            meta: WorkloadMeta {
                tool_version: "test".to_string(),
                url: "http://x".to_string(),
                chain_id: 1,
                created_at_unix: 0,
                seed: 42,
                head: 100,
                body_floor: 1,
                sample_from: 2,
                harvest_blocks: 8,
                head_relative: HeadRelativeParams {
                    seed: 42,
                    blocks: 4,
                    depth_min: 2,
                    depth_max: 32,
                },
                targets: Vec::new(),
            },
            targets: vec![target("eth_chainId", &[("default", 2)]), batch],
        };
        workload.save(&dir).unwrap();
        let loaded = Workload::load(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(loaded.targets.len(), 2);
        assert_eq!(loaded.meta.targets[0].requests, 2);
        let batch = loaded.target("batch10").unwrap();
        assert_eq!(batch.requests[0].batch_len(), Some(2));
        assert_eq!(batch.requests[0].fingerprint.as_deref(), Some("00ff"));
        assert_eq!(batch.requests[0].block, Some(7));
        let pool = Pool::from_target(batch).unwrap();
        assert_eq!(pool.pinned_range(), Some((7, 7)));
        assert_eq!(pool.variant_label(0), "batch10:mixed");
    }
}
