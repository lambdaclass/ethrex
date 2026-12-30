//! Publisher side: upload a packed snapshot to an S3 bucket, make clients see it, and delete what
//! no snapshot needs any more.
//!
//! Only one publisher may work on an address at a time. `publish.sh` sees to that on one machine.
use super::{
    CHUNK, Entry, INDEX, INDEX_VERSION, Index, MAX_ENTRIES, MAX_INDEX, MAX_JOBS, MAX_MANIFEST,
    fetch::{get_hashed, with_retry},
    object, parse_index, parse_json, printable,
    source::{FetchError, HttpSource, Source, encode, read_body, timestamp},
};
use crate::{
    Manifest,
    bundle::{Anchor, Bundle, parse_packing},
    read_object, requires, sign, timed,
};
use anyhow::{Context, Result, anyhow, ensure};
use clap::Args;
use rayon::prelude::*;
use reqwest::Method;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

/// Manifests that left the index, and when.
const RETIRED: &str = "retired.json";
const MAX_LISTING: u64 = 16 * 1024 * 1024;
const FOREVER: &str = "public, max-age=31536000, immutable";
/// For the index and signatures. Short, because the index points to the latest snapshots.
const BRIEFLY: &str = "public, max-age=60";
/// For the publisher's own record.
const NO_CACHE: &str = "no-cache";

#[derive(Args, Debug)]
pub(crate) struct Publish {
    /// Directory that `pack-dir --index` wrote. Its newest snapshot is published.
    objects: PathBuf,
    /// S3 address to publish to: https://host/bucket/prefix.
    bucket: String,
    /// How many of the newest snapshots clients can choose from.
    #[arg(long, default_value_t = 3)]
    keep: usize,
    /// How long the objects of a snapshot stay after it left the index, for running downloads.
    /// Unknown objects younger than this also stay.
    #[arg(long, default_value_t = 24)]
    grace_hours: u64,
    /// Parallel requests, at most 64.
    #[arg(long, default_value_t = 16)]
    jobs: usize,
    /// Only publish a snapshot that is signed with this Ed25519 key, the one that clients trust.
    #[arg(long, conflicts_with = "allow_unsigned")]
    trusted_key: Option<sign::TrustedKey>,
    /// Publish a snapshot without a signature.
    #[arg(long)]
    allow_unsigned: bool,
    /// Only report what would be uploaded and deleted.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Retired {
    version: u8,
    /// When the index or this record was found missing. Nobody knows then what clients were
    /// downloading, so nothing is deleted for one grace period.
    uncertain_since: Option<u64>,
    /// No time yet for those about to leave. A run that stops there leaves dating them to the next.
    snapshots: BTreeMap<String, Option<u64>>,
}

struct Stored {
    bytes: u64,
    /// As `YYYYMMDDTHHMMSS`, or empty if the server's answer made no sense.
    modified: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Page {
    is_truncated: bool,
    next_continuation_token: Option<String>,
    #[serde(default)]
    contents: Vec<Item>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Item {
    key: String,
    last_modified: String,
    size: u64,
}

struct Bucket {
    source: HttpSource,
    /// Path of the bucket and the key prefix below it.
    root: String,
    prefix: String,
    stop: AtomicBool,
}

impl Bucket {
    fn new(source: HttpSource) -> Result<Self> {
        ensure!(
            source.has_credentials(),
            "publishing needs ETHREX_CLONE_S3_ACCESS_KEY_ID and ETHREX_CLONE_S3_SECRET_ACCESS_KEY"
        );
        let path = source.base().path().trim_matches('/').to_owned();
        ensure!(
            path.split('/').all(|part| !part.is_empty()
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))),
            "publish to https://host/bucket or https://host/bucket/prefix, with letters, digits, dots, dashes and underscores"
        );
        let (root, prefix) = match path.split_once('/') {
            Some((bucket, prefix)) => (bucket.to_owned(), format!("{prefix}/")),
            None => (path, String::new()),
        };
        Ok(Self {
            source,
            root,
            prefix,
            stop: AtomicBool::new(false),
        })
    }

    /// Everything directly below the prefix.
    fn list(&self) -> Result<HashMap<String, Stored>> {
        let (mut all, mut token) = (HashMap::new(), None::<String>);
        let mut seen = HashSet::new();
        loop {
            let mut url = self.source.base().clone();
            url.set_path(&self.root);
            let mut query = String::new();
            if let Some(token) = &token {
                query = format!("continuation-token={}&", encode(token));
            }
            url.set_query(Some(&format!(
                "{query}list-type=2&prefix={}",
                encode(&self.prefix)
            )));
            let raw = with_retry("listing", &self.stop, None, || {
                let answer = self.source.send(Method::GET, &url, &[], Vec::new())?;
                read_body(answer, MAX_LISTING)
            })?;
            let page: Page = quick_xml::de::from_str(&String::from_utf8(raw)?)
                .map_err(|err| anyhow!("malformed listing: {}", printable(err)))?;
            for item in page.contents {
                if let Some(name) = item.key.strip_prefix(&self.prefix) {
                    let modified = compact_time(&item.last_modified).unwrap_or_default();
                    let bytes = item.size;
                    all.insert(name.to_owned(), Stored { bytes, modified });
                }
            }
            if !page.is_truncated {
                return Ok(all);
            }
            let next = page.next_continuation_token;
            let next = next.filter(|next| !next.is_empty() && seen.insert(next.clone()));
            token = Some(next.context("the listing repeats itself")?);
        }
    }

    fn put(&self, name: &str, data: &[u8], cache: &str) -> Result<()> {
        let url = self.source.url(name);
        with_retry(name, &self.stop, None, || {
            let headers = [("cache-control", cache)];
            self.source
                .send(Method::PUT, &url, &headers, data.to_vec())
                .map(drop)
        })
        .map_err(|err| anyhow!("upload {err}"))
    }

    fn delete(&self, name: &str) -> Result<()> {
        let url = self.source.url(name);
        let result = with_retry(name, &self.stop, None, || {
            self.source
                .send(Method::DELETE, &url, &[], Vec::new())
                .map(drop)
        });
        match result {
            Err(err) if !err.missing => Err(anyhow!("delete {err}")),
            _ => Ok(()),
        }
    }

    /// A small mutable object. Only a clear "not found" counts as absent.
    fn read(&self, name: &str) -> Result<Option<Vec<u8>>> {
        match with_retry(name, &self.stop, None, || self.source.get(name, MAX_INDEX)) {
            Ok(data) => Ok(Some(data)),
            Err(err) if err.missing => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Run `work` on every item in parallel and stop at the first failure.
    fn each<T: Sync>(
        &self,
        jobs: usize,
        items: &[T],
        work: impl Fn(&T) -> Result<()> + Sync,
    ) -> Result<()> {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(jobs).build()?;
        pool.install(|| {
            items.par_iter().with_max_len(1).try_for_each(|item| {
                work(item).inspect_err(|_| self.stop.store(true, Ordering::Relaxed))
            })
        })
    }
}

/// `2026-12-28T03:04:05.678Z` as `20261228T030405`, which sorts by time like [`timestamp`].
fn compact_time(text: &str) -> Option<String> {
    let text: String = text
        .get(..19)?
        .chars()
        .filter(|c| !matches!(c, '-' | ':'))
        .collect();
    let valid = text.len() == 15
        && text.char_indices().all(|(at, c)| {
            if at == 8 {
                c == 'T'
            } else {
                c.is_ascii_digit()
            }
        });
    valid.then_some(text)
}

/// Every object of a snapshot except its signature, with its size. A publisher that is too old for a
/// snapshot leaves it alone.
fn objects_of(
    manifest: &str,
    read: impl Fn(&str) -> Result<Vec<u8>>,
) -> Result<BTreeMap<String, u64>> {
    let raw = read(manifest)?;
    let bundle: Bundle = parse_json(&raw, "directory manifest")?;
    requires::check(&bundle.requires)?;
    let raw_state = read(&bundle.state_manifest)?;
    let state: Manifest = parse_json(&raw_state, "state manifest")?;
    let mut all = BTreeMap::from([
        (manifest.to_owned(), raw.len() as u64),
        (bundle.state_manifest.clone(), raw_state.len() as u64),
    ]);
    ensure!(bundle.has_known_version(), "unsupported directory manifest");
    if let Some(id) = &bundle.packing {
        let raw = read(id)?;
        let packing = parse_packing(&raw, state.bytes, &bundle.files)?;
        all.insert(id.clone(), raw.len() as u64);
        all.extend(packing.objects().map(|(id, bytes)| (id.to_owned(), bytes)));
        return Ok(all);
    }
    let files = bundle.files.iter().map(|file| (file.bytes, &file.chunks));
    for (mut left, chunks) in files.chain([(state.bytes, &state.chunks)]) {
        ensure!(
            left.div_ceil(CHUNK as u64) == chunks.len() as u64,
            "invalid file length"
        );
        for id in chunks {
            object(Path::new(""), id)?;
            let bytes = left.min(CHUNK as u64);
            left -= bytes;
            all.insert(id.clone(), bytes);
        }
    }
    Ok(all)
}

/// Whether a name is one that snapshots use. Nothing else is ever deleted.
fn is_ours(name: &str) -> bool {
    object(Path::new(""), name.strip_suffix(".sig").unwrap_or(name)).is_ok()
}

fn is_stored(listing: &HashMap<String, Stored>, name: &str, bytes: u64) -> bool {
    listing
        .get(name)
        .is_some_and(|stored| stored.bytes == bytes)
}

/// The index with `new` in it, newest first and at most `keep` long.
fn merge(current: &[u8], new: &Entry, keep: usize) -> Result<Index> {
    let index: Index = parse_json(current, "index.json in the bucket")?;
    ensure!(
        index.version == INDEX_VERSION && index.snapshots.len() <= MAX_ENTRIES,
        "unsupported index.json in the bucket"
    );
    let number = new.parse()?.header.number;
    let mut entries = vec![(number, new.clone())];
    for entry in index.snapshots {
        // A block that was packed again replaces the older snapshot of it.
        let other = entry.parse()?.header.number;
        if other != number {
            entries.push((other, entry));
        }
    }
    entries.sort_by_key(|(number, _)| std::cmp::Reverse(*number));
    entries.truncate(keep);
    ensure!(
        entries
            .iter()
            .any(|(_, entry)| entry.manifest == new.manifest),
        "the bucket already has {keep} newer snapshots"
    );
    Ok(Index {
        version: INDEX_VERSION,
        snapshots: entries.into_iter().map(|(_, entry)| entry).collect(),
    })
}

fn ids(index: &Index) -> HashSet<&str> {
    let entries = index.snapshots.iter();
    entries.map(|entry| entry.manifest.as_str()).collect()
}

pub(crate) fn run(args: &Publish) -> Result<()> {
    let bucket = Bucket::new(HttpSource::new(&args.bucket)?)?;
    let clock = || Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs());
    println!("{}", publish(args, &bucket, &clock)?);
    Ok(())
}

/// Refuse to mix chains at one address, and to replace the work of a newer publisher.
fn check_chain(bucket: &Bucket, listed: &Index, anchor: &Anchor) -> Result<()> {
    for id in ids(listed) {
        let raw = match get_hashed(&bucket.source, id, MAX_MANIFEST, None, &bucket.stop) {
            // Such a snapshot is lost already, which must not keep new ones away.
            Err(err) if err.missing => {
                eprintln!("clone: WARNING: the listed snapshot {id} is missing in the bucket");
                continue;
            }
            answer => answer.with_context(|| format!("read listed snapshot {id}"))?,
        };
        let other: Bundle = parse_json(&raw, "directory manifest")?;
        requires::check(&other.requires).with_context(|| format!("listed snapshot {id}"))?;
        ensure!(
            other.anchor.is_same_chain(anchor),
            "the address holds snapshots of another chain"
        );
    }
    Ok(())
}

fn publish(
    args: &Publish,
    bucket: &Bucket,
    clock: &dyn Fn() -> Result<u64>,
) -> Result<serde_json::Value> {
    let started = clock()?;
    ensure!(
        (1..=MAX_JOBS).contains(&args.jobs) && (1..=MAX_ENTRIES).contains(&args.keep),
        "--jobs and --keep must be between 1 and 64"
    );
    ensure!(args.grace_hours > 0, "--grace-hours must be at least 1");
    let local = fs::read(args.objects.join(INDEX)).context("read the packed index.json")?;
    let newest = parse_index(&local)?;
    let newest = newest.first().context("the packed index.json is empty")?;
    let id = newest.manifest.clone();
    let index: Index = parse_json(&local, "packed index.json")?;
    let entry = index
        .snapshots
        .into_iter()
        .find(|entry| entry.manifest == id);
    let entry = entry.context("the packed index.json changed")?;
    let read_local = |id: &str| read_object(&args.objects, id, MAX_MANIFEST);
    let wanted = objects_of(&id, read_local)?;
    let bundle: Bundle = parse_json(&read_local(&id)?, "directory manifest")?;
    let signature_name = sign::object_name(&id);
    let signature = match fs::read(args.objects.join(&signature_name)) {
        Ok(data) => Some(data),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && args.allow_unsigned => None,
        Err(err) => {
            return Err(err).context(
                "read the snapshot's signature. Sign it with pack-dir --signing-key, or use --allow-unsigned",
            );
        }
    };
    // Clients refuse the snapshot otherwise, and it takes the place of one that they accept.
    if let Some(signature) = &signature {
        ensure!(
            sign::parse(&id, signature).is_some(),
            "{signature_name} is damaged or of another snapshot. Sign it again with pack-dir --signing-key"
        );
        if let Some(key) = &args.trusted_key {
            ensure!(
                key.check(&id, signature).is_some(),
                "{signature_name} is not signed with --trusted-key"
            );
        }
    }

    let old_raw = bucket.read(INDEX)?;
    let empty = serde_json::to_vec(&Index {
        version: INDEX_VERSION,
        ..Default::default()
    })?;
    let old_bytes = old_raw.as_deref().unwrap_or(&empty);
    let new_index = merge(old_bytes, &entry, args.keep)?;
    let old_index: Index = parse_json(old_bytes, "index.json in the bucket")?;
    check_chain(bucket, &old_index, &bundle.anchor)?;
    let old_retired = bucket.read(RETIRED)?;
    let mut retired: Retired = match &old_retired {
        Some(raw) => parse_json(raw, RETIRED)?,
        None => Retired {
            version: 1,
            uncertain_since: None,
            snapshots: BTreeMap::new(),
        },
    };
    ensure!(retired.version == 1, "unsupported {RETIRED}");
    let live = ids(&new_index);

    let stored = bucket.list()?;
    let lost =
        (old_raw.is_none() || old_retired.is_none()) && stored.keys().any(|name| is_ours(name));
    let missing: Vec<_> = wanted
        .iter()
        .filter(|(name, bytes)| !is_stored(&stored, name, **bytes))
        .collect();
    let upload_bytes: u64 = missing.iter().map(|(_, bytes)| **bytes).sum();
    let total_bytes: u64 = wanted.values().sum();
    eprintln!(
        "clone: {} of {} objects are new, {:.1} of {:.1} GB",
        missing.len(),
        wanted.len(),
        upload_bytes as f64 / 1e9,
        total_bytes as f64 / 1e9
    );
    if !args.dry_run {
        timed("uploaded", || {
            bucket.each(args.jobs, &missing, |(name, bytes)| {
                // Also checks the hash. The server checks it again, as it is part of the request.
                let data = read_object(&args.objects, name, **bytes)?;
                ensure!(
                    data.len() as u64 == **bytes,
                    "object {name} has a wrong size"
                );
                bucket.put(name, &data, FOREVER)
            })?;
            if let Some(signature) = &signature {
                bucket.put(&signature_name, signature, BRIEFLY)?;
            }
            Ok(())
        })?;
        // Clients may see the snapshot only once all of it is there.
        let stored = bucket.list()?;
        let absent = wanted
            .iter()
            .find(|(name, bytes)| !is_stored(&stored, name, **bytes));
        if let Some((name, _)) = absent {
            anyhow::bail!("object {name} is not in the bucket after the upload");
        }
        ensure!(
            signature.is_none() || stored.contains_key(&signature_name),
            "the signature is not in the bucket after the upload"
        );
    }
    // Everything listed until now is recorded before the index changes, so that no interruption
    // can lose it.
    for id in ids(&old_index) {
        retired.snapshots.insert(id.to_owned(), None);
    }
    if lost {
        retired.uncertain_since = Some(clock()?);
    }
    if !args.dry_run {
        bucket.put(RETIRED, &serde_json::to_vec_pretty(&retired)?, NO_CACHE)?;
        ensure!(
            bucket.read(INDEX)? == old_raw,
            "someone else changed index.json in the meantime, nothing was published"
        );
        let raw = serde_json::to_vec_pretty(&new_index)?;
        bucket.put(INDEX, &raw, BRIEFLY)?;
        ensure!(
            bucket.read(INDEX)?.as_ref() == Some(&raw),
            "someone else changed index.json in the meantime, nothing was deleted"
        );
        eprintln!("clone: published {id}");
    }

    // Clients could pick the old snapshots until this moment.
    let left = clock()?;
    retired
        .snapshots
        .retain(|id, _| !live.contains(id.as_str()));
    for since in retired.snapshots.values_mut() {
        since.get_or_insert(left);
    }
    if !args.dry_run {
        bucket.put(RETIRED, &serde_json::to_vec_pretty(&retired)?, NO_CACHE)?;
    }
    let is_expired =
        |since: Option<u64>| since.is_some_and(|since| expired(since, args.grace_hours, started));
    let garbage = if retired.uncertain_since.is_some() && !is_expired(retired.uncertain_since) {
        eprintln!(
            "clone: index.json or {RETIRED} had disappeared. Nothing is deleted until {} hours after that was noticed",
            args.grace_hours
        );
        Vec::new()
    } else {
        timed("looked for unused objects", || {
            collect(args, bucket, &new_index, &retired, (&id, &wanted), started)
        })
        .context("clean up. Nothing was deleted")?
    };
    let garbage_bytes: u64 = garbage.iter().map(|(_, bytes)| bytes).sum();
    if args.dry_run {
        for (name, _) in &garbage {
            eprintln!("clone: would delete {name}");
        }
    } else {
        timed("deleted", || {
            bucket.each(args.jobs, &garbage, |(name, _)| bucket.delete(name))
        })
        .context(
            "the snapshot is published, but cleaning up is unfinished. The next run continues",
        )?;
        let recorded = (retired.uncertain_since, retired.snapshots.len());
        if is_expired(retired.uncertain_since) {
            retired.uncertain_since = None;
        }
        if retired.uncertain_since.is_none() {
            retired.snapshots.retain(|_, since| !is_expired(*since));
        }
        if (retired.uncertain_since, retired.snapshots.len()) != recorded {
            bucket.put(RETIRED, &serde_json::to_vec_pretty(&retired)?, NO_CACHE)?;
        }
    }
    Ok(serde_json::json!({
        "manifest": id,
        "block_number": newest.header.number,
        "dry_run": args.dry_run,
        "listed": new_index.snapshots.len(),
        "retired": retired.snapshots.len(),
        "snapshot_bytes": total_bytes,
        "uploaded_objects": missing.len(),
        "uploaded_bytes": upload_bytes,
        "deleted_objects": garbage.len(),
        "deleted_bytes": garbage_bytes,
    }))
}

fn expired(since: u64, grace_hours: u64, now: u64) -> bool {
    since.saturating_add(grace_hours.saturating_mul(3_600)) <= now
}

/// Objects that no listed or recently retired snapshot uses and that are older than the grace
/// period. Any doubt about what is in use is an error.
fn collect(
    args: &Publish,
    bucket: &Bucket,
    index: &Index,
    retired: &Retired,
    (new, wanted): (&str, &BTreeMap<String, u64>),
    now: u64,
) -> Result<Vec<(String, u64)>> {
    let stored = bucket.list()?;
    let mut used: HashSet<String> = wanted.keys().cloned().collect();
    used.insert(sign::object_name(new));
    let waiting = retired
        .snapshots
        .iter()
        .filter(|(_, since)| !since.is_some_and(|since| expired(since, args.grace_hours, now)))
        .map(|(id, _)| id.as_str());
    for id in ids(index).into_iter().chain(waiting) {
        if id == new {
            continue;
        }
        let objects = objects_of(id, |id| {
            let read = get_hashed(&bucket.source, id, MAX_MANIFEST, None, &bucket.stop);
            read.map_err(|err: FetchError| err.into())
        })
        .with_context(|| format!("read snapshot {id}"))?;
        if let Some((name, _)) = objects
            .iter()
            .find(|(name, bytes)| !is_stored(&stored, name, **bytes))
        {
            eprintln!("clone: WARNING: object {name} of snapshot {id} is missing in the bucket");
        }
        used.extend(objects.into_keys());
        used.insert(sign::object_name(id));
    }
    let cutoff = timestamp(now.saturating_sub(args.grace_hours.saturating_mul(3_600)));
    let mut garbage: Vec<_> = stored
        .into_iter()
        .filter(|(name, object)| {
            is_ours(name)
                && !used.contains(name)
                && !object.modified.is_empty()
                && object.modified.as_str() < &cutoff[..15]
        })
        .map(|(name, object)| (name, object.bytes))
        .collect();
    garbage.sort();
    Ok(garbage)
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod tests;
