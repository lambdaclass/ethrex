//! Bootstrap a datadir from a snapshot on a host that is not trusted.
//! See `docs/l1/architecture/clone_download.md` for the design and its trust model.
mod anchor;
mod arrivals;
pub mod bootstrap;
mod fetch;
mod import;
mod pool;
pub(crate) mod publish;
mod raw;
pub(crate) mod source;
pub(crate) mod state;
#[cfg(test)]
mod tests;

use crate::{
    CHUNK, MAX_MANIFEST, Manifest,
    bundle::{self, Bundle, Sidecar},
    object,
    packing::{Packed, Packing, SLOTS_FILENAME},
    requires,
    sign::{self, Statement, TrustedKey},
    timed,
};
use anchor::{Answer, BeaconNode, ask_all};
use anyhow::{Context, Result, anyhow, bail, ensure};
use arrivals::Arrivals;
use clap::Args;
use ethrex_common::{
    H256,
    types::{BlockHeader, ChainConfig, Genesis},
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::{
    CHAIN_HISTORY_SUBDIR, DATADIR_LOCK_FILENAME, ETHREXDB_STATE_FILENAME, EthrexDbConfig,
    STORAGE_META_FILENAME, configured_external_code_slab_paths_without_datadir,
    offline_import::HistoryArchive,
    verification::{Check, Method, Verification},
};
use ethrexdb::PAGE_SIZE;
use import::Target;
use pool::Pool;
use rayon::prelude::*;
use rustix::fs::{CWD, OFlags, RenameFlags, renameat_with, statvfs};
use serde::{Deserialize, Serialize};
use source::{FetchError, HttpSource, Source};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const INDEX: &str = "index.json";
const INDEX_VERSION: u8 = 1;
const MAX_INDEX: u64 = 1024 * 1024;
const MAX_ENTRIES: usize = 64;
const MAX_FILES: usize = 65_536;
const MAX_JOBS: usize = 64;
const GB: u64 = 1_000_000_000;
/// Opening the history replays its write-ahead logs into memory, where small rows take several
/// times their size. A node that was stopped cleanly has far less.
const MAX_WAL: u64 = 512 * 1024 * 1024;

/// A network's genesis and the name of its directory inside a node's `--datadir`.
pub type Network = (Genesis, Option<String>);

/// A data epoch, if there is one.
pub type Epoch = Result<Option<String>>;

/// What the program around this library knows about networks and its own settings.
pub struct Host {
    /// Resolve a network name or genesis path.
    pub network: fn(&str) -> Result<Network>,
    /// The data epoch a new node would record in this datadir.
    pub data_epoch: Box<dyn Fn(&Path) -> Epoch + Send + Sync>,
    /// The data epoch that the user's settings ask for. A node refuses or resets a datadir that
    /// has another one, or none. Without this setting it keeps what a datadir has.
    pub requested_epoch: Box<dyn Fn() -> Epoch + Send + Sync>,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            network: |path| {
                let genesis = Genesis::try_from(Path::new(path))?;
                let name = format!("chain-{}", genesis.config.chain_id);
                Ok((genesis, Some(name)))
            },
            data_epoch: Box::new(|_| Ok(None)),
            requested_epoch: Box::new(|| Ok(None)),
        }
    }
}

#[derive(Args, Debug)]
pub(crate) struct Download {
    /// Address that holds index.json and the snapshot objects.
    source: String,
    /// New datadir to create, for example ./data/mainnet for `--datadir ./data`.
    destination: PathBuf,
    /// Network name or trusted genesis file.
    #[arg(long)]
    network: String,
    /// Synced beacon node that says which blocks are finalized. Repeat to require agreement.
    #[arg(
        long = "beacon-url",
        required_unless_present = "block_hash",
        conflicts_with = "block_hash"
    )]
    beacon_urls: Vec<String>,
    /// Hash of a finalized execution block from a source you trust, instead of a beacon node.
    #[arg(long)]
    block_hash: Option<String>,
    /// Allow plain http to a beacon node on another machine.
    #[arg(long, requires = "beacon_urls")]
    allow_insecure_beacon: bool,
    /// Use the files of a snapshot signed with this Ed25519 key as they are, instead of building
    /// new databases from them. They are checked, but some internal hashes have to be trusted.
    #[arg(long)]
    trusted_key: Option<TrustedKey>,
    /// Also check the structure of everything stored next to the accounts and slots. This takes
    /// several minutes more and 43 GB of memory on Mainnet.
    #[arg(long, requires = "trusted_key")]
    deep_verify: bool,
    /// Use only this snapshot from the index.
    #[arg(long)]
    manifest: Option<String>,
    /// Fail unless bodies and receipts reach back to this block.
    #[arg(long)]
    require_history_from: Option<u64>,
    /// Refuse snapshots of blocks older than this.
    #[arg(long, default_value_t = 7)]
    max_age_days: u64,
    /// The same for callers that count in hours.
    #[arg(skip)]
    max_age_hours: Option<u64>,
    /// Refuse snapshots larger than this.
    #[arg(long, default_value_t = 1024)]
    max_size_gb: u64,
    /// Parallel downloads, at most 64.
    #[arg(long, default_value_t = 16)]
    jobs: usize,
    /// Delete any unfinished download, forget rejected snapshots, and start again.
    #[arg(long)]
    discard_partial: bool,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Index {
    version: u8,
    snapshots: Vec<Entry>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Entry {
    manifest: String,
    header: String,
    bytes: u64,
}

/// An index entry whose header could be read. Nothing about it is trusted yet.
struct Candidate {
    manifest: String,
    header: BlockHeader,
    hash: H256,
    bytes: u64,
    /// What a trusted publisher states. Only set with --trusted-key.
    signed: Option<Statement>,
}

impl Entry {
    fn parse(&self) -> Result<Candidate> {
        object(Path::new(""), &self.manifest)?;
        let digits = self
            .header
            .strip_prefix("0x")
            .context("header without 0x")?;
        let raw = hex::decode(digits).map_err(|_| anyhow!("header is not hexadecimal"))?;
        let header = BlockHeader::decode(&raw)?;
        Ok(Candidate {
            manifest: self.manifest.clone(),
            hash: header.compute_block_hash(&NativeCrypto),
            header,
            bytes: self.bytes,
            signed: None,
        })
    }
}

/// The snapshot contradicts the trusted block, as opposed to something failing locally.
#[derive(Debug)]
pub(crate) struct BadSnapshot(pub(crate) String);

impl std::fmt::Display for BadSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadSnapshot {}

/// Mark a failure as the snapshot's fault.
pub(crate) fn bad(err: impl std::fmt::Display) -> anyhow::Error {
    BadSnapshot(printable(format!("{err:#}"))).into()
}

/// Text for the terminal that may quote the snapshot host.
fn printable(text: impl std::fmt::Display) -> String {
    let mut out = String::new();
    for c in text.to_string().chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

fn parse_json<T: serde::de::DeserializeOwned>(raw: &[u8], what: &str) -> Result<T> {
    serde_json::from_slice(raw).map_err(|err| anyhow!("malformed {what}: {}", printable(err)))
}

/// Limits that apply to every snapshot, checked by publishers and clients.
pub(crate) fn check_logs(files: &[Sidecar]) -> Result<()> {
    let prefix = format!("{CHAIN_HISTORY_SUBDIR}/wal-");
    let logs = files.iter().filter(|file| file.name.starts_with(&prefix));
    ensure!(
        logs.fold(0u64, |sum, file| sum.saturating_add(file.bytes)) <= MAX_WAL,
        "the snapshot's write-ahead logs are too large. The publisher has to start and stop the node cleanly"
    );
    Ok(())
}

enum Trust {
    Beacon(Vec<BeaconNode>),
    Hash(H256),
    /// The publisher's signed word that the block is final.
    Publisher,
}

impl Trust {
    fn new(args: &Download) -> Result<Self> {
        if let Some(hash) = &args.block_hash {
            let raw = hex::decode(hash.strip_prefix("0x").unwrap_or(hash))?;
            ensure!(raw.len() == 32, "--block-hash needs 32 bytes");
            return Ok(Self::Hash(H256::from_slice(&raw)));
        }
        Ok(Self::Beacon(
            args.beacon_urls
                .iter()
                .map(|url| BeaconNode::new(url, args.allow_insecure_beacon))
                .collect::<Result<_>>()?,
        ))
    }

    /// Time of the newest finalized slot that a beacon node reports. One of them has to. With
    /// --block-hash there is only the local clock.
    fn finalized_time(&self) -> Result<Option<u64>> {
        let Self::Beacon(nodes) = self else {
            return Ok(None);
        };
        let (mut newest, mut failure) = (None, None);
        for node in nodes {
            match node.finalized_time() {
                Ok(time) => newest = newest.max(Some(time)),
                Err(err) => failure = Some(err),
            }
        }
        match failure {
            Some(err) if newest.is_none() => {
                Err(err).context("no beacon node says what its newest finalized slot is")
            }
            _ => Ok(newest),
        }
    }

    /// Whether the candidate's block is final. The reason is for the user.
    fn check(&self, candidate: &Candidate) -> Result<std::result::Result<(), String>> {
        Ok(match self {
            Self::Hash(hash) if *hash == candidate.hash => Ok(()),
            Self::Hash(_) => Err("not the block given with --block-hash".into()),
            Self::Publisher if candidate.signed.as_ref().is_some_and(|s| s.finalized) => Ok(()),
            Self::Publisher => Err("its publisher does not say that the block is final".into()),
            Self::Beacon(nodes) => match ask_all(nodes, &candidate.header, candidate.hash)? {
                Answer::Finalized => Ok(()),
                Answer::NotFinalized => Err("not finalized yet".into()),
                Answer::Wrong(why) => Err(format!("NOT ON THE CHAIN: {why}")),
                Answer::Unknown => Err(
                    "the beacon node has no block at its slot. Either the index is wrong or the beacon node lacks that part of the chain".into(),
                ),
            },
        })
    }
}

/// How the names of unfinished files in a staging directory start.
const TEMPORARY: &str = ".ethrex-clone-tmp-";

/// What the lock of a staging directory holds. It tells that a download made the directory, which it may
/// delete then.
const LOCK_TEXT: &str = "Made by ethrex clone download, version 1. It deletes this directory.\n";

/// Private working directory next to the destination, held by one process at a time.
struct Staging {
    path: PathBuf,
    _lock: File,
}

impl Staging {
    fn path_for(destination: &Path) -> Result<PathBuf> {
        let name = destination
            .file_name()
            .and_then(|name| name.to_str())
            .context("the destination needs a plain name")?;
        Ok(parent(destination).join(format!(".ethrex-clone-download-{name}")))
    }

    fn open(path: PathBuf) -> Result<Self> {
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(&path)?;
                ensure!(
                    meta.is_dir()
                        && meta.uid() == rustix::process::geteuid().as_raw()
                        && meta.mode() & 0o077 == 0,
                    "{} is not a private directory of yours",
                    path.display()
                );
                // A download makes the lock before anything else.
                ensure!(
                    path.join("lock").symlink_metadata().is_ok()
                        || fs::read_dir(&path)?.next().is_none(),
                    "{} is in the way. It has files, but none of a download",
                    path.display()
                );
            }
            result => result.with_context(|| format!("create {}", path.display()))?,
        }
        let lock_path = path.join("lock");
        let mut lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            // Neither follow a link nor wait for the other end of a pipe.
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(&lock_path)
            .with_context(|| format!("open {}", lock_path.display()))?;
        ensure!(
            lock.metadata()?.is_file(),
            "{} is not a file",
            lock_path.display()
        );
        lock.try_lock()
            .map_err(|_| anyhow!("another download into this destination is running"))?;
        // The previous holder may have deleted the directory just before the lock was taken.
        let (held, on_disk) = (lock.metadata()?, fs::symlink_metadata(&lock_path)?);
        ensure!(
            (held.dev(), held.ino()) == (on_disk.dev(), on_disk.ino()),
            "another download just finished, try again"
        );
        // It would be the lock of another directory too, which a mark in this one says nothing about.
        ensure!(
            !held.is_file() || held.nlink() == 1,
            "{} is in the way. Its lock has another name",
            path.display()
        );
        let mut text = Vec::new();
        if held.is_file() {
            (&lock)
                .take(LOCK_TEXT.len() as u64 + 1)
                .read_to_end(&mut text)?;
        }
        if text != LOCK_TEXT.as_bytes() {
            // It is new, or a kill left it when it was. Then there is nothing else yet.
            let is_new = held.is_file()
                && LOCK_TEXT.as_bytes().starts_with(&text)
                && fs::read_dir(&path)?.count() == 1;
            ensure!(
                is_new,
                "{} is in the way. Its lock is not the one of a download",
                path.display()
            );
            lock.write_all(&LOCK_TEXT.as_bytes()[text.len()..])?;
            lock.sync_all()?;
            File::open(&path)?.sync_all()?;
        }
        Ok(Self { path, _lock: lock })
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    fn read(&self, name: &str) -> Result<Option<String>> {
        match fs::read_to_string(self.join(name)) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// Replace a small file so that a crash leaves the old or the new contents.
    fn write(&self, name: &str, text: &str) -> Result<()> {
        let mut file = tempfile::Builder::new()
            .prefix(TEMPORARY)
            .tempfile_in(&self.path)?;
        file.write_all(text.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(self.join(name))?;
        Ok(File::open(&self.path)?.sync_all()?)
    }

    fn is_auto(&self) -> Result<bool> {
        Ok(self.join(bootstrap::AUTO).try_exists()?)
    }

    fn remove(&self, name: &str) -> Result<()> {
        let path = self.join(name);
        let result = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() && self.is_auto()? => {
                // At a node's start nobody asks before anything is deleted.
                ensure!(name == "archive", bootstrap::foreign(&path));
                return bootstrap::delete_archive(&path);
            }
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
            Ok(_) => fs::remove_file(path),
            Err(err) => Err(err),
        };
        match result {
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            result => Ok(result?),
        }
    }

    /// Forget the current archive, most telling file last.
    fn discard(&self) -> Result<()> {
        for name in ["build", "archive", SLOTS_FILENAME, "publishing", "manifest"] {
            self.remove(name)?;
        }
        Ok(())
    }

    fn rejected(&self) -> Result<BTreeSet<String>> {
        let text = self.read("rejected")?.unwrap_or_default();
        Ok(text.lines().map(str::to_owned).collect())
    }

    /// The lock goes last, as it tells the next download that the rest is not someone else's, and before it
    /// the note that the destination is there already.
    fn delete(self) -> Result<()> {
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            if ["lock", "publishing"]
                .iter()
                .any(|name| entry.file_name() == *name)
            {
                continue;
            }
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        self.remove("publishing")?;
        fs::remove_file(self.join("lock"))?;
        Ok(fs::remove_dir(&self.path)?)
    }
}

/// Refuse to write below or clean up a resumed archive that leads anywhere else. Its parent is
/// private, so nobody else can change it afterwards.
fn check_archive(archive: &Path) -> Result<()> {
    let user = rustix::process::geteuid().as_raw();
    for dir in [archive.to_owned(), archive.join(CHAIN_HISTORY_SUBDIR)] {
        match fs::symlink_metadata(&dir) {
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            meta => ensure!(
                meta.as_ref()
                    .is_ok_and(|meta| meta.is_dir() && meta.uid() == user),
                "{} is not a directory of yours",
                dir.display()
            ),
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            ensure!(
                meta.uid() == user && (meta.is_dir() || (meta.is_file() && meta.nlink() == 1)),
                "{} is a link or not a plain file. Nothing was changed",
                entry.path().display()
            );
        }
    }
    Ok(())
}

/// Left next to a datadir that is about to be published, in case nothing after that happens.
#[derive(Serialize, Deserialize)]
struct Publishing {
    directory: String,
    request: serde_json::Value,
    result: serde_json::Value,
}

/// What the caller asked to be guaranteed about the result.
fn request(args: &Download, genesis: &Genesis, epoch: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "genesis": format!("{:#x}", genesis.get_block().hash()),
        // Chain ID and later forks are not part of the genesis hash.
        "config": genesis.config,
        "max_age_days": args.max_age_days,
        "max_size_gb": args.max_size_gb,
        "block_hash": args.block_hash,
        "beacon_urls": args.beacon_urls,
        "manifest": args.manifest,
        "trusted_key": args.trusted_key.as_ref().map(ToString::to_string),
        "deep_verify": args.deep_verify,
        "require_history_from": args.require_history_from,
        "data_epoch": epoch,
    })
}

fn identity(dir: &Path) -> Result<String> {
    let meta = fs::symlink_metadata(dir)?;
    Ok(format!("{}:{}", meta.dev(), meta.ino()))
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub(crate) fn run(args: &Download, host: &Host) -> Result<()> {
    ensure!(
        (1..=MAX_JOBS).contains(&args.jobs),
        "--jobs must be between 1 and {MAX_JOBS}"
    );
    if let Some(id) = &args.manifest {
        object(Path::new(""), id)?;
    }
    // Checked before anything can be blamed on the snapshot.
    ensure!(
        configured_external_code_slab_paths_without_datadir(&EthrexDbConfig::default())?.is_empty(),
        "unset ETHREXDB_CODE_SLAB_PATH, the new datadir must hold its own bytecode"
    );
    let trust = Trust::new(args)?;
    let source = HttpSource::new(&args.source)?;
    let (genesis, name) = (host.network)(&args.network).context("--network")?;
    let path = Staging::path_for(&args.destination)?;
    let left = path.symlink_metadata().is_ok();
    if args.destination.symlink_metadata().is_ok() {
        ensure!(left, "destination already exists");
        let staging = Staging::open(path)?;
        // The marker names the directory that was about to be published.
        let published = identity(&args.destination)?;
        let marker = staging.read("publishing")?;
        let marker = marker.and_then(|text| serde_json::from_str::<Publishing>(&text).ok());
        let marker = marker
            .filter(|marker| marker.directory == published)
            .context("destination already exists")?;
        ensure!(
            marker.request == request(args, &genesis, (host.requested_epoch)()?.as_deref()),
            "an earlier download with other options had already created the destination: {}. Repeat it with the same options, or delete {}",
            marker.result,
            staging.path.display()
        );
        // Interrupted after publishing. Only the archive is left to remove.
        File::open(parent(&args.destination))?.sync_all()?;
        staging.delete()?;
        println!("{}", marker.result);
        eprintln!("clone: the download had already finished, removed its leftovers");
        return Ok(());
    }
    let staging = Staging::open(path)?;
    let node = Node {
        genesis: &genesis,
        data_epoch: (host.data_epoch)(&args.destination)?,
        requested_epoch: (host.requested_epoch)()?,
    };
    let result = prepare(args, &trust, &source, &node, &staging).and_then(|ready| {
        complete(
            args,
            &source,
            &node,
            &staging,
            &ready,
            None,
            &publish_new,
            false,
        )
    });
    match result {
        Ok(summary) => {
            staging.delete()?;
            println!("{summary}");
            let base = parent(&args.destination).display();
            let found = args.destination.file_name().and_then(|name| name.to_str());
            if found == name.as_deref() {
                eprintln!(
                    "clone: done. Start the node with --network {} --datadir {base}",
                    args.network
                );
            } else if let Some(name) = name {
                eprintln!(
                    "clone: done. With --datadir DIR the node looks in DIR/{name}, so rename the directory first"
                );
            }
            Ok(())
        }
        Err(err) => {
            if staging.read("manifest")?.is_none() && staging.rejected()?.is_empty() {
                staging.delete()?;
            }
            Err(err)
        }
    }
}

/// The node that the datadir is for.
struct Node<'a> {
    genesis: &'a Genesis,
    /// The data epoch that a new datadir would get.
    data_epoch: Option<String>,
    /// The one that the operator asks for, if any.
    requested_epoch: Option<String>,
}

impl Node<'_> {
    fn target<'a>(&'a self, chosen: &'a Candidate) -> Target<'a> {
        Target {
            genesis: self.genesis,
            header: &chosen.header,
            hash: chosen.hash,
            // Files that are used as they are keep their epoch.
            data_epoch: match &chosen.signed {
                Some(statement) => statement.data_epoch.as_deref(),
                None => self.data_epoch.as_deref(),
            },
        }
    }
}

/// A snapshot that fits, with everything known about it but its files.
struct Ready {
    chosen: Candidate,
    contents: Contents,
    /// Bytes still to fetch, which is less than what they take on the disk.
    wire_bytes: u64,
}

/// Choose a snapshot, and check its manifests and the free space.
fn prepare(
    args: &Download,
    trust: &Trust,
    source: &dyn Source,
    node: &Node<'_>,
    staging: &Staging,
) -> Result<Ready> {
    let own = Own {
        config: &node.genesis.config,
        data_epoch: node.data_epoch.as_deref(),
        epoch_requested: node.requested_epoch.is_some(),
    };
    let chosen = choose(args, trust, source, staging, &own)?;
    let contents = manifests(
        source,
        &chosen,
        &node.target(&chosen),
        args.max_size_gb.saturating_mul(GB),
    )?;
    let archive = staging.join("archive");
    check_archive(&archive)?;
    // They take space, and nothing continues them.
    for leftover in ["publishing", "build"] {
        staging.remove(leftover)?;
    }
    let needed = contents.missing_bytes(staging) + rebuilt_bytes(args, &contents.files);
    require_space(&staging.path, needed)?;
    Ok(Ready {
        chosen,
        wire_bytes: contents.wire_bytes(staging),
        contents,
    })
}

/// A signed snapshot becomes the datadir. Otherwise the datadir is built next to the archive.
fn rebuilt_bytes(args: &Download, files: &[Sidecar]) -> u64 {
    let total: u64 = files.iter().map(|file| file.bytes).sum();
    match args.trusted_key {
        Some(_) => GB,
        None => total + total / 20 + GB,
    }
}

/// Workers that fetch the bytecode and the history, whatever the check of the state asks for. These files are about
/// a quarter of a Mainnet snapshot. So they are complete well before the state, and so are the checks that need
/// them.
fn reserved_workers(jobs: usize) -> usize {
    jobs.div_ceil(3)
}

/// How long the start of a node waits for the last checks after that of the state.
const PATIENCE: Duration = Duration::from_secs(30);

/// Move a finished datadir to a place where there is nothing yet.
fn publish_new(build: &Path, destination: &Path) -> Result<()> {
    renameat_with(CWD, build, CWD, destination, RenameFlags::NOREPLACE)
        .context("publish the datadir")
}

/// Bring the archive to what the manifests say.
fn fetch_all(
    args: &Download,
    source: &dyn Source,
    staging: &Staging,
    Contents { files, packed }: &Contents,
    limit: Option<Duration>,
    arrivals: &Arrivals,
    pool: Option<&Pool>,
) -> Result<()> {
    let start = Instant::now();
    let smaller = match packed {
        None => None,
        Some(Smaller {
            slots,
            objects,
            hashes,
        }) => {
            // Kept in a file until the end, so that a resumed download has it.
            let table = std::slice::from_ref(slots);
            fetch::download(source, &staging.path, table, None, args.jobs, limit, None)?;
            Some(fetch::Smaller {
                objects,
                hashes,
                slots: fetch::read_back(&staging.path, slots)?,
                pool,
            })
        }
    };
    let limit = limit.map(|limit| limit.saturating_sub(start.elapsed()));
    let archive = staging.join("archive");
    let smaller = smaller.as_ref();
    fetch::download(
        source,
        &archive,
        files,
        smaller,
        args.jobs,
        limit,
        Some(arrivals),
    )
}

/// Download, check and publish a snapshot. Gives up if fetching takes longer than `limit`. With
/// `starts_node` the caller opens the result as a node, which can do the longer checks itself.
#[allow(clippy::too_many_arguments)]
fn complete(
    args: &Download,
    source: &dyn Source,
    node: &Node<'_>,
    staging: &Staging,
    Ready {
        chosen, contents, ..
    }: &Ready,
    limit: Option<Duration>,
    publish: &dyn Fn(&Path, &Path) -> Result<()>,
    starts_node: bool,
) -> Result<serde_json::Value> {
    let (target, genesis) = (node.target(chosen), node.genesis);
    let files = &contents.files;
    let archive = staging.join("archive");
    staging.write("manifest", &chosen.manifest)?;
    fs::create_dir_all(archive.join(CHAIN_HISTORY_SUBDIR))?;
    let early = args.trusted_key.is_some() && !args.deep_verify;
    // The state comes last then, so that the checks of everything else can begin.
    let last = if early { ETHREXDB_STATE_FILENAME } else { "" };
    let arrivals = Arc::new(match early {
        true => Arrivals::reserving(files, last, reserved_workers(args.jobs)),
        false => Arrivals::new(files, last),
    });
    if early {
        if staging.is_auto()? {
            bootstrap::check_contents(&archive)?;
        }
        raw::keep_only(&archive, files, false)?;
    }
    let pool = match early {
        true => {
            fetch::open(&archive, ETHREXDB_STATE_FILENAME)?;
            let bytes = files[0].bytes;
            let path = archive.join(ETHREXDB_STATE_FILENAME);
            Some(Arc::new(Pool::new(&path, bytes, arrivals.clone())?))
        }
        false => None,
    };
    let pool = pool.as_ref();
    // A node checks the rest while it runs, and vouches for nothing until then. Everyone else gets a
    // checked database.
    let optimistic = early && starts_node;
    let claimed = chosen.signed.as_ref().map_or(u64::MAX, |s| s.history_from);
    let (fetched, early) = std::thread::scope(|scope| {
        // The scope waits for the checks, also after a panic here.
        let _ended = arrivals.guard();
        let (mounted, store) = std::sync::mpsc::channel();
        let (index, indexed) = std::sync::mpsc::channel();
        let checks = early.then(|| {
            scope.spawn(|| {
                // There is one whenever the checks begin early.
                let pool = pool.context("no pool")?;
                let beside = raw::Beside {
                    arrivals: &arrivals,
                    pool,
                    indexed: index,
                    mounted: store,
                };
                raw::check_early(&archive, files, &target, claimed, beside)
            })
        });
        let fetched = timed("downloaded", || {
            let pool = pool.map(Arc::as_ref);
            fetch_all(args, source, staging, contents, limit, &arrivals, pool)
        });
        // Also after a failure, so that no check waits for more.
        arrivals.end();
        let Some(checks) = checks else {
            return (fetched, None);
        };
        let ready = fetched.is_ok().then(|| {
            // Not while the index is being made, which locks the file. This fails if that did, and then the
            // check says why.
            let has_index = indexed.recv().is_ok();
            let store = timed("opened", || {
                raw::adopt_unchecked(&archive, files, &target, claimed, has_index)
            })?;
            let _ = mounted.send(store);
            timed("sealed and synced", || {
                import::seal_opened(&archive, &target)
            })
        });
        if !matches!(ready, Some(Ok(()))) {
            arrivals.stop();
        } else if optimistic {
            // A node executes nothing on a state that was not checked, so it does not start before. The pool is
            // closed when that check ends. The others take seconds by now, and a node would begin them again.
            let is_state_checked = || pool.is_none_or(|pool| pool.is_closed());
            let mut until = None;
            while !checks.is_finished() && until.is_none_or(|until| Instant::now() < until) {
                if until.is_none() && is_state_checked() {
                    until = Some(Instant::now() + PATIENCE);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            arrivals.stop();
        }
        drop(mounted);
        let checked = checks
            .join()
            .unwrap_or_else(|_| Err(anyhow!("the checks crashed")));
        // A wrong state root says more than what follows from it.
        let checked = checked.and_then(|checked| ready.transpose().map(|_| checked));
        (fetched, Some(checked))
    });
    fetched.map_err(|err| match err.downcast_ref::<BadSnapshot>() {
        Some(_) => reject(err, staging, &chosen.manifest),
        // The start of a node deletes it and uses snap sync.
        None if staging.is_auto().unwrap_or_default() => err.context("the download failed"),
        None => err.context("the download is incomplete. Run the same command again to resume it"),
    })?;
    staging.remove(SLOTS_FILENAME)?;
    require_space(&staging.path, rebuilt_bytes(args, files))?;

    let build = match args.trusted_key {
        Some(_) => archive.clone(),
        None => staging.join("build"),
    };
    let attempt = || match args.trusted_key {
        // The files may hold older history, but the publisher did not vouch for it.
        Some(_) => {
            if staging.is_auto()? {
                bootstrap::check_contents(&archive)?;
            }
            raw::adopt(&archive, files, &target, claimed, args.deep_verify).map(|()| claimed)
        }
        None => rebuild(&archive, &build, &target),
    };
    let again = early.is_some();
    let mut checked = raw::Checked {
        state: args.trusted_key.is_some(),
        structure: false,
    };
    let result = match early {
        Some(Ok(done)) => {
            checked = done;
            Ok(claimed)
        }
        // Nothing speaks for another look before snap sync.
        Some(Err(err)) if optimistic && err.downcast_ref::<BadSnapshot>().is_some() => Err(err),
        // The node does the other checks again, and tells wrong data from local trouble. So only what it needs
        // to start is tried once more, and the state is checked below.
        Some(Err(err)) if optimistic => {
            eprintln!("clone: the snapshot could not be used, trying once more: {err:#}");
            checked = raw::Checked::default();
            raw::adopt_unchecked(&archive, files, &target, claimed, false)
                .map(drop)
                .and_then(|()| timed("sealed and synced", || import::seal_opened(&build, &target)))
                .map(|()| claimed)
        }
        early => {
            let mut result = match early {
                Some(Err(err)) => Err(err),
                _ => attempt(),
            };
            if let Err(err) = &result
                && (again || err.downcast_ref::<BadSnapshot>().is_some())
            {
                // A passing shortage of memory or file handles looks the same. The snapshot's own
                // faults come back.
                eprintln!("clone: the snapshot could not be used, trying once more: {err:#}");
                staging.remove("build")?;
                result = attempt();
            }
            result.and_then(|first| {
                timed("sealed and synced", || import::seal(&build, &target))?;
                Ok(first)
            })
        }
    };
    // A node executes on this state from its first second. So whatever kept the check beside the download from
    // ending well, without it there is no start.
    let result = result.and_then(|first| {
        if optimistic && !checked.state {
            raw::check_complete_state(&build, &target)?;
            checked.state = true;
        }
        Ok(first)
    });
    let first = match result {
        Ok(first) => first,
        Err(err) => return Err(explain(err, staging, &archive, files, &chosen.manifest)),
    };
    if let Some(wanted) = args.require_history_from {
        ensure!(
            first <= wanted,
            "the snapshot has bodies and receipts from block {first} on, not from {wanted}"
        );
    }
    // The node has to find the rest out by itself, see `ethrex_storage::verification`.
    let mut record = Verification::new(Method::Clone, &chosen.header, chosen.hash);
    record.history_from = chosen.signed.as_ref().map(|signed| signed.history_from);
    for (done, check) in [
        (checked.state, Check::State),
        (checked.structure, Check::Structure),
    ] {
        if done {
            record.pass(check, chosen.header.number, chosen.hash);
        } else if args.trusted_key.is_some() {
            eprintln!("clone: the node has to do this check: {check:?}");
        }
    }
    record.write(&build)?;
    let result = serde_json::json!({
        "destination": args.destination,
        "manifest": chosen.manifest,
        "block_number": chosen.header.number,
        "block_hash": format!("{:#x}", chosen.hash),
        "state_root": format!("{:#x}", chosen.header.state_root),
        "history_from": first,
    });
    let marker = Publishing {
        directory: identity(&build)?,
        request: request(args, genesis, node.requested_epoch.as_deref()),
        result: result.clone(),
    };
    staging.write("publishing", &serde_json::to_string(&marker)?)?;
    publish(&build, &args.destination)?;
    File::open(parent(&args.destination))
        .and_then(|dir| dir.sync_all())
        .context("datadir published, durability unknown")?;
    Ok(result)
}

fn rebuild(archive: &Path, build: &Path, target: &Target<'_>) -> Result<u64> {
    let lock = archive.join(DATADIR_LOCK_FILENAME);
    if !lock.try_exists()? {
        File::create_new(lock)?;
    }
    bundle::check_layout(archive).map_err(bad)?;
    fs::DirBuilder::new().mode(0o700).create(build)?;
    import::import(archive, build, target)
}

/// Decide whether a failed rebuild is the snapshot's fault, and keep what a retry can use.
fn explain(
    err: anyhow::Error,
    staging: &Staging,
    archive: &Path,
    files: &[Sidecar],
    manifest: &str,
) -> anyhow::Error {
    if err.downcast_ref::<BadSnapshot>().is_none() {
        return err
            .context("the snapshot could not be used, the download was kept for another try");
    }
    match fetch::is_intact(archive, files) {
        Ok(true) => reject(err, staging, manifest),
        Ok(false) => err.context(
            "the downloaded files changed on disk. Run the same command again to repair them",
        ),
        Err(check) => err.context(format!("could not check the download again: {check:#}")),
    }
}

/// Delete a snapshot that is surely bad and remember it.
fn reject(err: anyhow::Error, staging: &Staging, manifest: &str) -> anyhow::Error {
    let mut rejected = staging.rejected().unwrap_or_default();
    rejected.insert(manifest.to_owned());
    let lines = rejected.into_iter().collect::<Vec<_>>().join("\n");
    if let Err(err) = staging
        .write("rejected", &lines)
        .and_then(|()| staging.discard())
    {
        eprintln!("clone: could not remove the rejected snapshot: {err:#}");
    }
    err.context(format!(
        "snapshot {manifest} is invalid. It was deleted and will be skipped from now on"
    ))
}

pub(crate) fn rebuild_instant(
    archive: &Path,
    state: &Path,
    build: &Path,
    genesis: &Genesis,
    header: &BlockHeader,
    statement: &sign::Statement,
) -> Result<()> {
    let target = Target {
        genesis,
        header,
        hash: header.compute_block_hash(&NativeCrypto),
        data_epoch: statement.data_epoch.as_deref(),
    };
    import::import_with_state(
        archive,
        build,
        &target,
        Some((state, statement.history_from)),
    )?;
    import::seal(build, &target)
}

pub(crate) fn require_space(dir: &Path, needed: u64) -> Result<()> {
    let stat = statvfs(dir)?;
    let free = stat.f_bavail.saturating_mul(stat.f_frsize);
    ensure!(
        free >= needed,
        "{} GB of free disk space needed, {} GB available",
        needed.div_ceil(GB),
        free / GB
    );
    Ok(())
}

/// What a signed snapshot has to fit.
struct Own<'a> {
    config: &'a ChainConfig,
    data_epoch: Option<&'a str>,
    epoch_requested: bool,
}

impl Own<'_> {
    /// Nodes that were started with an explicit storage backend, or in full sync, record no epoch.
    /// A node keeps such a datadir unless its settings ask for an epoch.
    fn accepts(&self, epoch: Option<&str>) -> bool {
        epoch == self.data_epoch || (epoch.is_none() && !self.epoch_requested)
    }
}

fn choose(
    args: &Download,
    trust: &Trust,
    source: &dyn Source,
    staging: &Staging,
    own: &Own<'_>,
) -> Result<Candidate> {
    let raw = fetch::get_with_retry(
        source,
        INDEX,
        MAX_INDEX,
        &AtomicBool::new(false),
        |_| Ok(()),
    )
    .context("read the snapshot index")?;
    let mut candidates = parse_index(&raw)?;
    // A local clock that is behind must not make an old snapshot look new.
    let clock = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let now = clock.max(trust.finalized_time()?.unwrap_or_default());
    let usable = |candidate: &mut Candidate| -> Result<std::result::Result<(), String>> {
        let hours = now.saturating_sub(candidate.header.timestamp) / 3_600;
        match args.max_age_hours {
            Some(max) if hours >= max => {
                return Ok(Err(format!(
                    "{hours} hours old, but at most {max} are allowed"
                )));
            }
            None if hours / 24 >= args.max_age_days.max(1) => {
                return Ok(Err(format!("{} days old, see --max-age-days", hours / 24)));
            }
            _ => {}
        }
        if let Some(key) = &args.trusted_key {
            match check_signature(source, key, candidate, own, args.require_history_from)? {
                Ok(statement) => candidate.signed = Some(statement),
                Err(why) => return Ok(Err(why)),
            }
        }
        trust.check(candidate)
    };
    if args.discard_partial {
        staging.discard()?;
        staging.remove("rejected")?;
    }
    if let Some(started) = staging.read("manifest")? {
        let problem = match candidates.iter().position(|c| c.manifest == started) {
            None => "it is no longer in the index".to_owned(),
            Some(_) if args.manifest.as_ref().is_some_and(|id| *id != started) => {
                "--manifest names another one".to_owned()
            }
            Some(index) => match usable(&mut candidates[index])? {
                Ok(()) => {
                    eprintln!("clone: resuming snapshot {started}");
                    return Ok(candidates.swap_remove(index));
                }
                Err(why) => why,
            },
        };
        bail!(
            "an unfinished download of snapshot {} cannot continue: {problem}. Use --discard-partial to delete it and start again",
            printable(started)
        );
    }
    let rejected = staging.rejected()?;
    for mut candidate in candidates {
        if args
            .manifest
            .as_ref()
            .is_some_and(|id| *id != candidate.manifest)
        {
            continue;
        }
        let verdict = if rejected.contains(&candidate.manifest) {
            Err("rejected by an earlier run. --discard-partial forgets that".to_owned())
        } else {
            usable(&mut candidate)?
        };
        let number = candidate.header.number;
        match verdict {
            Ok(()) => {
                eprintln!(
                    "clone: block {number} {:#x} is final and {:.1} hours old. Announced size {:.1} GB",
                    candidate.hash,
                    now.saturating_sub(candidate.header.timestamp) as f64 / 3_600.0,
                    candidate.bytes as f64 / 1e9
                );
                return Ok(candidate);
            }
            Err(why) => eprintln!("clone: skipping the snapshot of block {number}: {why}"),
        }
    }
    bail!("the index has no snapshot that can be used")
}

/// The publisher's statement, if the owner of this key signed the manifest for a
/// node with this chain configuration and data epoch. The reason is for the user.
fn check_signature(
    source: &dyn Source,
    key: &TrustedKey,
    candidate: &Candidate,
    own: &Own<'_>,
    history_wanted: Option<u64>,
) -> Result<std::result::Result<Statement, String>> {
    let name = sign::object_name(&candidate.manifest);
    let stop = AtomicBool::new(false);
    // Some hosts answer with a web page instead of "not found".
    match fetch::get_with_retry(source, &name, MAX_INDEX, &stop, |_| Ok(())) {
        Ok(signature) => Ok(match key.check(&candidate.manifest, &signature) {
            None => Err("not signed with --trusted-key".into()),
            Some(statement) if statement.chain_config != *own.config => Err(
                "made with another chain configuration. Without --trusted-key the database is built with your own".into(),
            ),
            Some(statement) if !own.accepts(statement.data_epoch.as_deref()) => Err(format!(
                "made under data epoch {:?}, but this node uses {:?}. Without --trusted-key the database is built anew",
                statement.data_epoch, own.data_epoch
            )),
            Some(statement) if statement.history_from > candidate.header.number => {
                Err("the publisher checked no history".into())
            }
            Some(statement) => match (statement.history_from, history_wanted) {
                (first, Some(wanted)) if first > wanted => Err(format!(
                    "it has bodies and receipts from block {first} on, not from {wanted}"
                )),
                _ => Ok(statement),
            },
        }),
        Err(err) if !err.retry => Ok(Err(format!("no signature for --trusted-key: {err}"))),
        Err(err) => Err(err).context("read the snapshot's signature"),
    }
}

/// Entries by block number, newest first.
fn parse_index(raw: &[u8]) -> Result<Vec<Candidate>> {
    let index: Index = parse_json(raw, "snapshot index")?;
    ensure!(
        index.version == INDEX_VERSION && index.snapshots.len() <= MAX_ENTRIES,
        "unsupported snapshot index"
    );
    let mut candidates = Vec::new();
    for entry in &index.snapshots {
        match entry.parse() {
            Ok(candidate) => candidates.push(candidate),
            Err(err) => eprintln!(
                "clone: skipping a malformed index entry: {}",
                printable(format!("{err:#}"))
            ),
        }
    }
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.header.number));
    Ok(candidates)
}

struct Contents {
    files: Vec<Sidecar>,
    /// How chunks are stored, if not as they are.
    packed: Option<Smaller>,
}

struct Smaller {
    /// The table of common slot hashes.
    slots: Sidecar,
    /// Objects for the chunks of each file.
    objects: Vec<Vec<Packed>>,
    /// Hashes that the objects of the first file, the state, leave out, if they do.
    hashes: Vec<Packed>,
}

impl Contents {
    /// Bytes that the download still adds to the disk.
    fn missing_bytes(&self, staging: &Staging) -> u64 {
        let archive = fetch::missing_bytes(&staging.join("archive"), &self.files);
        let slots = self.packed.as_ref().map_or(0, |packed| {
            fetch::missing_bytes(&staging.path, std::slice::from_ref(&packed.slots))
        });
        archive + slots
    }

    /// About how many bytes there are still to fetch, without the hashes that the check computes.
    fn wire_bytes(&self, staging: &Staging) -> u64 {
        let Some(Smaller { slots, objects, .. }) = &self.packed else {
            return self.missing_bytes(staging);
        };
        let archive = staging.join("archive");
        let files = self.files.iter().zip(objects).map(|(file, objects)| {
            let all: u64 = objects.iter().map(|Packed(_, bytes)| bytes).sum();
            let missing = fetch::missing_bytes(&archive, std::slice::from_ref(file));
            (u128::from(all) * u128::from(missing) / u128::from(file.bytes.max(1))) as u64
        });
        let slots = fetch::missing_bytes(&staging.path, std::slice::from_ref(slots));
        files.sum::<u64>() + slots
    }

    /// Every object that a download fetches after the manifests.
    fn objects(&self) -> Vec<&str> {
        match &self.packed {
            None => {
                let chunks = self.files.iter().flat_map(|file| &file.chunks);
                chunks.map(String::as_str).collect()
            }
            Some(Smaller { slots, objects, .. }) => {
                let objects = objects.iter().flatten().map(|Packed(id, _)| id);
                let all = slots.chunks.iter().chain(objects);
                all.map(String::as_str).collect()
            }
        }
    }
}

/// Read the manifests and return what the archive holds, or fail on anything out of bounds.
fn manifests(
    source: &dyn Source,
    chosen: &Candidate,
    target: &Target<'_>,
    max_size: u64,
) -> Result<Contents> {
    let fetch = |id: &str| -> Result<Vec<u8>, FetchError> {
        fetch::get_hashed(source, id, MAX_MANIFEST, None, &AtomicBool::new(false))
    };
    let bundle: Bundle = parse_json(&fetch(&chosen.manifest)?, "directory manifest")?;
    requires::check(&bundle.requires)?;
    let anchor = bundle::Anchor::new(
        target.genesis.config.chain_id,
        target.genesis.get_block().hash(),
        target.header,
        target.hash,
    );
    ensure!(
        bundle.has_known_version() && bundle.anchor == anchor,
        "the manifest is for another block, chain or format"
    );
    object(Path::new(""), &bundle.state_manifest)?;
    let state: Manifest = parse_json(&fetch(&bundle.state_manifest)?, "state manifest")?;
    ensure!(
        state.version == 1
            && state.checkpoint == anchor.checkpoint
            && state.bytes >= 2 * PAGE_SIZE as u64
            && state.bytes.is_multiple_of(PAGE_SIZE as u64),
        "invalid state manifest"
    );
    ensure!(bundle.files.len() < MAX_FILES, "too many files");
    let packing: Option<Packing> = match &bundle.packing {
        None => None,
        Some(id) => {
            object(Path::new(""), id)?;
            let packing = bundle::parse_packing(&fetch(id)?, state.bytes, &bundle.files);
            Some(packing.map_err(|err| anyhow!("invalid packing: {}", printable(err)))?)
        }
    };
    let mut packed = packing.as_ref().map(|packing| Smaller {
        slots: packing.slots_file(),
        objects: vec![packing.state().to_vec()],
        hashes: packing.state_hashes().to_vec(),
    });
    let mut files = vec![Sidecar {
        name: ETHREXDB_STATE_FILENAME.into(),
        bytes: state.bytes,
        chunks: state.chunks,
    }];
    let (mut names, mut total) = (BTreeSet::new(), 0u64);
    for (index, file) in bundle.files.into_iter().enumerate() {
        ensure!(
            bundle::allowed(&file.name) && names.insert(file.name.clone()),
            "invalid or duplicate file name"
        );
        // The new datadir gets its own record.
        if file.name == STORAGE_META_FILENAME {
            continue;
        }
        files.push(file);
        if let (Some(packed), Some(packing)) = (&mut packed, &packing) {
            packed.objects.push(packing.files()[index].clone());
        }
    }
    for file in &files {
        file.check_length()?;
        for id in &file.chunks {
            object(Path::new(""), id)?;
        }
        total = total
            .checked_add(file.bytes)
            .filter(|total| *total <= max_size)
            .context("the snapshot is larger than --max-size-gb allows")?;
    }
    check_logs(&files)?;
    if let Some(packed) = &packed {
        let objects = packed.objects.iter().flatten();
        let wire = objects.map(|Packed(_, bytes)| bytes).sum::<u64>() + packed.slots.bytes;
        let hashes: u64 = packed.hashes.iter().map(|Packed(_, bytes)| bytes).sum();
        let gb = |bytes| bytes as f64 / 1e9;
        eprintln!(
            "clone: {:.1} GB to fetch, and up to {:.1} GB of hashes that can be computed",
            gb(wire),
            gb(hashes)
        );
    }
    Ok(Contents { files, packed })
}

/// Check bodies and receipts from `header` down. Return the first block with valid body and
/// receipts, or some block below `enough` if they are good that far.
pub(crate) fn check_history(datadir: &Path, header: &BlockHeader, enough: u64) -> Result<u64> {
    check_history_unless(datadir, header, enough, &AtomicBool::new(false))
}

/// [`check_history`], which ends with an error soon after `stop` is set.
fn check_history_unless(
    datadir: &Path,
    header: &BlockHeader,
    enough: u64,
    stop: &AtomicBool,
) -> Result<u64> {
    let history = HistoryArchive::open(datadir)?;
    let mut first = header.number + 1;
    'range: while first > enough.max(1) {
        ensure!(
            !stop.load(std::sync::atomic::Ordering::Relaxed),
            "the check was stopped"
        );
        let low = first.saturating_sub(64).max(1);
        let checked = history
            .canonical_headers(low..=first - 1)?
            .into_par_iter()
            .rev()
            .map(|header| history.block_data(&header).map(|data| data.err()))
            .collect::<Result<Vec<_>, _>>()?;
        for problem in checked {
            if let Some(why) = problem {
                let why = printable(why);
                eprintln!("clone: history starts above block {}: {why}", first - 1);
                break 'range;
            }
            first -= 1;
        }
    }
    ensure!(
        first <= header.number,
        "clients need the body and receipts of block {}",
        header.number
    );
    // Genesis needs neither.
    if first == 1 {
        first = 0;
    }
    eprintln!("clone: bodies and receipts are good from block {first}");
    Ok(first)
}

/// Publisher side: list a checked snapshot in `index.json`.
pub(crate) fn add_to_index(
    objects: &Path,
    manifest: &str,
    header: &BlockHeader,
    keep: usize,
) -> Result<()> {
    ensure!(
        (1..=MAX_ENTRIES).contains(&keep),
        "keep between 1 and {MAX_ENTRIES} snapshots"
    );
    let read = |id: &str| crate::read_object(objects, id, MAX_MANIFEST);
    let bundle: Bundle = serde_json::from_slice(&read(manifest)?)?;
    let state: Manifest = serde_json::from_slice(&read(&bundle.state_manifest)?)?;
    let path = objects.join(INDEX);
    let mut index = match fs::read(&path) {
        Ok(raw) => serde_json::from_slice(&raw).context("malformed index.json")?,
        Err(err) if err.kind() == ErrorKind::NotFound => Index {
            version: INDEX_VERSION,
            ..Default::default()
        },
        Err(err) => return Err(err.into()),
    };
    ensure!(index.version == INDEX_VERSION, "unsupported index.json");
    // A block that was packed again replaces the older snapshot of it.
    let mut entries = Vec::new();
    for entry in index.snapshots {
        if entry.parse()?.header.number != header.number {
            entries.push(entry);
        }
    }
    index.snapshots = entries;
    index.snapshots.push(Entry {
        manifest: manifest.to_owned(),
        header: format!("0x{}", hex::encode(header.encode_to_vec())),
        bytes: state.bytes + bundle.files.iter().map(|file| file.bytes).sum::<u64>(),
    });
    let mut numbered = index
        .snapshots
        .into_iter()
        .map(|entry| Ok((entry.parse()?.header.number, entry)))
        .collect::<Result<Vec<_>>>()?;
    numbered.sort_by_key(|(number, _)| std::cmp::Reverse(*number));
    numbered.truncate(keep);
    index.snapshots = numbered.into_iter().map(|(_, entry)| entry).collect();
    let mut file = tempfile::NamedTempFile::new_in(objects)?;
    file.write_all(&serde_json::to_vec_pretty(&index)?)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(File::open(objects)?.sync_all()?)
}
