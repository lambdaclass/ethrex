//! Signed immutable snapshot. Ed25519 -> BLAKE3 manifest -> group maps ->
//! independently compressed 64 KiB leaves. A group contains at most 64 MiB.
//! Only a locally configured digest, publisher key and checkpoint are accepted.
use super::*;
use crate::{
    bundle::{self, Anchor},
    sign::{Signer, Statement, TrustedKey},
};
use ethrex_common::types::{
    BlockBody, BlockHeader, Genesis, Receipt, compute_receipts_root_and_logs_bloom,
    validate_historical_block_body,
};
use ethrex_crypto::{NativeCrypto, keccak::keccak_hash};
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode};
use ethrex_storage::{
    CHAIN_HISTORY_SUBDIR, DATADIR_LOCK_FILENAME, ETHREXDB_STATE_FILENAME,
    instant::{Follower, Snapshot},
    verification::{Method, Verification},
};
use ethrex_storage::{
    ETHREXDB_CODE_FILENAME, EngineType, Store, StoreConfig,
    offline_import::{HeaderRecord, HistoryArchive},
    store::BackfilledBlock,
};
use ethrexdb::{AlignedPage, code_slab::Encoding};
use rayon::prelude::*;
use std::{
    collections::BTreeSet,
    fs, io,
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const SIZE: usize = 65536;
const GROUP: usize = 1024;
const ENTRY: usize = 68; // compressed length, compressed hash, uncompressed hash
const FORMAT: &str = "ethrex-instant-v1";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    format: String,
    anchor: Anchor,
    files: Vec<Layout>,
    prefixes: Vec<u64>,
    /// What the files need, see [`requires`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    requires: Vec<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Layout {
    name: String,
    bytes: u64,
    groups: Vec<String>,
}

fn hash(data: &[u8]) -> String {
    blake3::hash(data).to_hex().to_string()
}

pub(crate) fn save(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(dir.join(name))?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn pack_file(dir: &Path, source: &Path, name: String) -> Result<Layout> {
    let mut file = File::open(source.join(&name))?;
    let bytes = file.metadata()?.len();
    let mut remaining = bytes;
    let mut groups = Vec::new();
    let mut buf = vec![0; SIZE];
    let mut encoder = snap::raw::Encoder::new();
    while remaining > 0 {
        let mut data = NamedTempFile::new_in(dir)?;
        let mut index = Vec::new();
        for _ in 0..GROUP {
            if remaining == 0 {
                break;
            }
            let n = remaining.min(SIZE as u64) as usize;
            file.read_exact(&mut buf[..n])?;
            let compressed = encoder.compress_vec(&buf[..n])?;
            index.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            index.extend_from_slice(blake3::hash(&compressed).as_bytes());
            index.extend_from_slice(blake3::hash(&buf[..n]).as_bytes());
            data.write_all(&compressed)?;
            remaining -= n as u64;
        }
        let id = hash(&index);
        data.as_file().sync_all()?;
        data.persist(dir.join(format!("{id}.pack")))?;
        save(dir, &id, &index)?;
        groups.push(id);
    }
    Ok(Layout {
        name,
        bytes,
        groups,
    })
}

pub(super) fn pack(source: &Path, objects: &Path, key: &Path) -> Result<String> {
    bundle::outside_source(source, objects)?;
    let signer = Signer::read(key)?;
    let (guard, anchor, _) = bundle::mount(source)?;
    let header = guard.try_get_latest_block_header()?;
    let history_from = crate::download::check_history(source, &header, 0)?;
    let data_epoch = bundle::check_node_record(source, &anchor)?;
    prepare_objects(objects)?;
    let staging = private_dir(objects, ".pack-")?;
    let state = staging.path().join(ETHREXDB_STATE_FILENAME);
    open(&source.join(ETHREXDB_STATE_FILENAME))?.snapshot_to_file(&state)?;
    verify(&state, &anchor.checkpoint)?;
    let mut files = vec![pack_file(
        objects,
        staging.path(),
        ETHREXDB_STATE_FILENAME.into(),
    )?];
    for name in bundle::sidecars(source)? {
        files.push(pack_file(objects, source, name)?);
    }
    let prefixes = pack_bootstrap(source, staging.path(), &header)?;
    for name in [BOOTSTRAP, INDEX] {
        files.push(pack_file(objects, staging.path(), name.into())?);
    }
    let bytes = serde_json::to_vec(&Image {
        format: FORMAT.into(),
        anchor,
        files,
        prefixes,
        requires: requires::of_files(source)?,
    })?;
    ensure!(bytes.len() as u64 <= MAX_MANIFEST, "oversized manifest");
    let id = hash(&bytes);
    save(objects, &id, &bytes)?;
    signer.sign(
        objects,
        &Statement {
            manifest: id.clone(),
            history_from,
            chain_config: guard.get_chain_config(),
            data_epoch,
            finalized: bundle::is_final(&guard, &header)?,
        },
    )?;
    eprintln!("Instant Boot publisher {}", signer.public_key());
    Ok(id)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    source: String,
    work: PathBuf,
    manifest: String,
    trusted_key: String,
    anchor: Anchor,
    history_from: u64,
    max_bytes: u64,
}

struct Source {
    base: String,
    client: reqwest::blocking::Client,
}
impl Source {
    fn new(base: String) -> Result<Self> {
        ensure!(
            base.starts_with("https://") || Path::new(&base).is_absolute(),
            "use HTTPS or an absolute local directory"
        );
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(8))
            .build()?;
        Ok(Self { base, client })
    }
    fn get(&self, name: &str, offset: Option<u64>, limit: usize) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        if self.base.starts_with('/') {
            use io::{Seek, SeekFrom};
            let mut f = File::options()
                .read(true)
                .custom_flags(
                    (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
                )
                .open(Path::new(&self.base).join(name))?;
            ensure!(f.metadata()?.is_file(), "expected regular object");
            if let Some(offset) = offset {
                f.seek(SeekFrom::Start(offset))?;
            }
            f.take((limit + usize::from(offset.is_none())) as u64)
                .read_to_end(&mut buf)?;
        } else {
            let mut req = self
                .client
                .get(format!("{}/{name}", self.base.trim_end_matches('/')));
            if let Some(start) = offset {
                req = req.header(
                    "Range",
                    format!("bytes={start}-{}", start + limit as u64 - 1),
                );
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            let mut resp = req.send()?;
            ensure!(
                resp.status().as_u16() == if offset.is_some() { 206 } else { 200 },
                "unexpected object status {}",
                resp.status()
            );
            // A per-read timeout alone is insufficient for a trickling peer.
            let mut chunk = [0; 8192];
            loop {
                ensure!(
                    std::time::Instant::now() < deadline,
                    "page request deadline exceeded"
                );
                let n = resp.read(&mut chunk)?;
                if n == 0 {
                    break;
                }
                ensure!(buf.len() + n <= limit, "oversized page response");
                buf.extend_from_slice(&chunk[..n]);
            }
        }
        ensure!(
            buf.len() <= limit && (offset.is_none() || buf.len() == limit),
            "invalid object length"
        );
        Ok(buf)
    }
}

#[derive(Clone)]
struct Leaf {
    offset: u64,
    size: usize,
    wire: [u8; 32],
    raw: [u8; 32],
}
fn decode_map(bytes: &[u8], id: &str, count: usize) -> Result<Vec<Leaf>> {
    ensure!(
        bytes.len() == count * ENTRY && hash(bytes) == id,
        "invalid signed page map"
    );
    let mut offset = 0;
    let mut leaves = Vec::with_capacity(count);
    for entry in bytes.as_chunks::<ENTRY>().0 {
        let size = u32::from_le_bytes(entry[..4].try_into()?) as usize;
        ensure!(
            size > 0 && size <= snap::raw::max_compress_len(SIZE),
            "invalid compressed length"
        );
        leaves.push(Leaf {
            offset,
            size,
            wire: entry[4..36].try_into()?,
            raw: entry[36..].try_into()?,
        });
        offset += size as u64;
    }
    Ok(leaves)
}

struct Cached {
    layout: Layout,
    maps: Vec<OnceLock<Vec<Leaf>>>,
    file: File,
    // A bit is a hint only. Even a local hit must match the authenticated leaf.
    bits: Mutex<Vec<u8>>,
    locks: Vec<Mutex<()>>,
    number: usize,
}

fn cache_file(path: &Path) -> Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let m = file.metadata()?;
    ensure!(m.is_file() && m.nlink() == 1, "unsafe cache file");
    Ok(file)
}

impl Cached {
    fn count(&self) -> usize {
        self.layout.bytes.div_ceil(SIZE as u64) as usize
    }
    fn open(dir: &Path, number: usize, layout: Layout) -> Result<Self> {
        let file = cache_file(&dir.join(format!("{number}.part")))?;
        let mut bits = vec![0; layout.bytes.div_ceil(8 * SIZE as u64) as usize];
        let bitmap = cache_file(&dir.join(format!("{number}.bits")))?;
        if bitmap.metadata()?.len() == bits.len() as u64 {
            bitmap.read_exact_at(&mut bits, 0)?;
        }
        Ok(Self {
            maps: layout.groups.iter().map(|_| OnceLock::new()).collect(),
            file,
            bits: Mutex::new(bits),
            locks: (0..if number == 0 { 256 } else { 16 })
                .map(|_| Mutex::new(()))
                .collect(),
            layout,
            number,
        })
    }
    fn persist(&self, dir: &Path) -> Result<()> {
        let bits = self
            .bits
            .lock()
            .map_err(|_| io::Error::other("bitmap lock"))?
            .clone();
        self.file.sync_all()?;
        save(dir, &format!("{}.bits", self.number), &bits)
    }
    fn leaf(&self, boot: &Boot, i: usize, strict: bool) -> Result<Leaf> {
        ensure!(i < self.count(), "out of range");
        let group = i / GROUP;
        let id = &self.layout.groups[group];
        let slot = &self.maps[group];
        let idx = i % GROUP;
        if let Some(map) = slot.get() {
            return Ok(map[idx].clone());
        }
        let len = (self.count() - group * GROUP).min(GROUP);
        let map = if let Ok(local) = boot
            .local
            .get(id, None, len * ENTRY)
            .and_then(|bytes| decode_map(&bytes, id, len))
        {
            local
        } else {
            let bytes = boot.fetch(id, None, len * ENTRY, strict)?;
            ensure!(hash(&bytes) == *id, Unavailable);
            let map = decode_map(&bytes, id, len).map_err(crate::download::bad)?;
            if let Err(e) = save(&boot.dir, id, &bytes) {
                if strict {
                    return Err(e);
                }
                boot.cache_error(&e);
                return Ok(map[idx].clone());
            }
            map
        };
        let leaf = map[idx].clone();
        let _ = slot.set(map);
        Ok(leaf)
    }
    fn chunk(&self, boot: &Boot, i: usize, strict: bool) -> Result<Vec<u8>> {
        boot.check_running()?;
        let leaf = self.leaf(boot, i, strict)?;
        let offset = i as u64 * SIZE as u64;
        let n = (self.layout.bytes - offset).min(SIZE as u64) as usize;
        let mut buf = vec![0; n];
        let mask = 1 << (i % 8);
        let bit = || {
            self.bits
                .lock()
                .map_err(|_| io::Error::other("bitmap lock"))
        };
        // Even racing writes are safe to read after hashing. Do not queue
        // authenticated hits behind unrelated network requests.
        let hit = |buf: &mut [u8]| -> Result<bool> {
            if self.file.read_exact_at(buf, offset).is_ok()
                && *blake3::hash(buf).as_bytes() == leaf.raw
            {
                bit()?[i / 8] |= mask;
                return Ok(true);
            }
            Ok(false)
        };
        if hit(&mut buf)? {
            return Ok(buf);
        }
        let _guard = self.locks[i % self.locks.len()]
            .lock()
            .map_err(|_| io::Error::other("chunk lock"))?;
        if hit(&mut buf)? {
            return Ok(buf);
        }
        bit()?[i / 8] &= !mask;
        let wire = boot.fetch(
            &format!("{}.pack", self.layout.groups[i / GROUP]),
            Some(leaf.offset),
            leaf.size,
            strict,
        )?;
        ensure!(*blake3::hash(&wire).as_bytes() == leaf.wire, Unavailable);
        ensure!(
            snap::raw::decompress_len(&wire).map_err(crate::download::bad)? == n
                && snap::raw::Decoder::new()
                    .decompress(&wire, &mut buf)
                    .map_err(crate::download::bad)?
                    == n
                && *blake3::hash(&buf).as_bytes() == leaf.raw,
            crate::download::bad("invalid snapshot page")
        );
        match self.file.write_all_at(&buf, offset) {
            Ok(()) => bit()?[i / 8] |= mask,
            Err(e) if strict => return Err(e.into()),
            Err(e) => boot.cache_error(&e),
        }
        boot.downloaded
            .fetch_add(wire.len() as u64, Ordering::Relaxed);
        Ok(buf)
    }
}

// Only the checkpoint body and the BLOCKHASH window are needed for a fresh
// follower. Full history is hydrated independently, in its original format.
const BOOTSTRAP: &str = "bootstrap";
const INDEX: &str = "code-index";
const RECORD: usize = 44;
/// How the slab with this header stores bytecode. Its records say nothing about it.
fn encoding(header: &[u8]) -> Result<Encoding> {
    let version = header.get(8..12).context("short slab header")?;
    let version = u32::from_le_bytes(version.try_into()?);
    Encoding::from_version(version).with_context(|| format!("unsupported slab version {version}"))
}
fn bucket(hash: &[u8]) -> usize {
    usize::from(hash[0]) * 16 + usize::from(hash[1] >> 4)
}

fn pack_bootstrap(source: &Path, dir: &Path, head: &BlockHeader) -> Result<Vec<u64>> {
    let archive = HistoryArchive::open(source)?;
    let headers = archive.canonical_headers(head.number.saturating_sub(256)..=head.number)?;
    let (body, receipts) = archive.block_data(head)?.map_err(anyhow::Error::msg)?;
    let mut out = File::create_new(dir.join(BOOTSTRAP))?;
    serde_json::to_writer(
        &mut out,
        &(
            headers.encode_to_vec(),
            body.encode_to_vec(),
            receipts.encode_to_vec(),
        ),
    )?;
    let slab = File::open(source.join(ETHREXDB_CODE_FILENAME))?;
    let mut header = [0; 12];
    slab.read_exact_at(&mut header, 0)?;
    let max = encoding(&header)?.max_payload_len();
    let mut offset = 64;
    let mut records = Vec::new();
    let len = slab.metadata()?.len();
    while offset < len {
        let mut record = [0; RECORD];
        slab.read_exact_at(&mut record[..36], offset)?;
        let size = u32::from_le_bytes(record[32..36].try_into()?);
        ensure!((1..=max).contains(&(size as usize)), "invalid slab record");
        record[36..].copy_from_slice(&(offset + 40).to_le_bytes());
        records.push(record);
        offset += 40 + u64::from(size);
    }
    ensure!(offset == len, "invalid slab extent");
    records.sort_unstable();
    let mut starts = vec![0; 4097];
    let mut out = io::BufWriter::new(File::create_new(dir.join(INDEX))?);
    for record in records {
        starts[bucket(&record) + 1] += RECORD as u64;
        out.write_all(&record)?;
    }
    out.flush()?;
    for n in 1..starts.len() {
        starts[n] += starts[n - 1];
    }
    Ok(starts)
}

/// Download phase only. Verified never grants permission to produce.
#[derive(Clone, Copy, Serialize, Debug, PartialEq, Eq)]
pub enum Phase {
    Hydrating,
    Verifying,
    Verified,
    Failed,
}

/// Selected by auto after freshness, trust and network policy checks. The
/// checkpoint is pinned again to the signed image before any pages are read.
pub struct Candidate {
    pub source: String,
    pub work: PathBuf,
    pub manifest: String,
    pub trusted_key: String,
    pub header: BlockHeader,
    pub history_from: u64,
    pub max_bytes: u64,
    /// Set unless selection used independent finality evidence.
    pub require_publisher_finality: bool,
}

/// An unavailable source is not evidence against a signed snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Issue {
    SourceStalled,
    SlowVerification,
    LocalIo,
    /// Selection, trust or policy mismatch. This does not condemn cached data.
    Rejected,
    Corrupt,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub phase: Phase,
    /// A long Verifying phase without an issue is slow local work, not a stall.
    pub phase_since: Instant,
    pub checked_chunks: u64,
    pub total_chunks: u64,
    pub last_progress: Instant,
    pub issue: Option<Issue>,
    pub error: Option<String>,
    pub foreground_failures: u64,
    /// Retained across background progress so a fast streamer cannot hide
    /// repeated page faults from a slower supervisor.
    pub last_foreground_issue: Option<(Issue, Instant)>,
}

impl Status {
    /// The caller owns timeout policy. A slow verifier is never a reason to
    /// switch sources or trust unverified state.
    pub fn issue_after(&self, verification_budget: Duration) -> Option<Issue> {
        self.issue.or_else(|| {
            (self.phase == Phase::Verifying && self.phase_since.elapsed() >= verification_budget)
                .then_some(Issue::SlowVerification)
        })
    }

    fn new(total_chunks: u64) -> Self {
        let now = Instant::now();
        Self {
            phase: Phase::Hydrating,
            phase_since: now,
            checked_chunks: 0,
            total_chunks,
            last_progress: now,
            issue: None,
            error: None,
            foreground_failures: 0,
            last_foreground_issue: None,
        }
    }
}

#[derive(Debug)]
struct Unavailable;

#[derive(Debug)]
struct LocalFailure;

impl std::fmt::Display for LocalFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("local Instant Boot failure")
    }
}
impl std::error::Error for LocalFailure {}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("snapshot source unavailable")
    }
}
impl std::error::Error for Unavailable {}

/// Classify preparation errors and worker failures without parsing messages.
pub fn issue(error: &anyhow::Error) -> Issue {
    if error.is::<Unavailable>() {
        Issue::SourceStalled
    } else if error.is::<crate::download::BadSnapshot>() {
        Issue::Corrupt
    } else if error.chain().any(|e| {
        e.is::<io::Error>()
            || e.is::<rustix::io::Errno>()
            || e.is::<ethrex_storage::error::StoreError>()
    }) || error.is::<LocalFailure>()
    {
        Issue::LocalIo
    } else {
        Issue::Rejected
    }
}

struct Boot {
    dir: PathBuf,
    _lock: File,
    scratch: tempfile::TempDir,
    suffix: PathBuf,
    remote: Arc<Source>,
    local: Source,
    files: Vec<Cached>,
    prefixes: Vec<u64>,
    anchor: Anchor,
    statement: Statement,
    status_tx: tokio::sync::watch::Sender<Status>,
    cancelled: AtomicBool,
    // Serializes cancellation with the only rename visible outside scratch.
    publication: Mutex<()>,
    genesis: Genesis,
    published: std::sync::atomic::AtomicBool,
    downloaded: AtomicU64,
    failures: AtomicU64,
    pool: rayon::ThreadPool,
}

impl Cached {
    fn range(&self, boot: &Boot, offset: u64, len: usize) -> Result<Vec<u8>> {
        let end = offset.checked_add(len as u64).context("overflow")?;
        ensure!(
            end <= self.layout.bytes && len <= 64 * 1024 * 1024,
            "invalid range"
        );
        let mut out = Vec::with_capacity(len);
        let mut pos = offset as usize;
        while pos < end as usize {
            let chunk = self.chunk(boot, pos / SIZE, false)?;
            let start = pos % SIZE;
            let take = (chunk.len() - start).min(len - out.len());
            out.extend_from_slice(&chunk[start..start + take]);
            pos += take;
        }
        Ok(out)
    }
}

impl Boot {
    fn cache_error(&self, error: &dyn std::fmt::Display) {
        self.report(Issue::LocalIo, error.to_string(), true);
        eprintln!("Instant Boot cache write failed: {error}");
    }

    fn fetch(
        &self,
        name: &str,
        offset: Option<u64>,
        limit: usize,
        strict: bool,
    ) -> Result<Vec<u8>> {
        self.check_running()?;
        if strict {
            return self.remote.get(name, offset, limit).context(Unavailable);
        }
        // install() can yield to another Rayon job on the caller's pool
        // while we hold a chunk lock. Block without re-entering that pool.
        let source = self.remote.clone();
        let name = name.to_owned();
        let (send, recv) = std::sync::mpsc::sync_channel(1);
        self.pool.spawn(move || {
            let _ = send.send(source.get(&name, offset, limit));
        });
        recv.recv()?.context(Unavailable)
    }

    fn foreground<T>(&self, result: Result<T>) -> io::Result<T> {
        result.map_err(|error| {
            if !self.cancelled.load(Ordering::Acquire) {
                self.report(issue(&error), format!("{error:#}"), true);
            }
            io::Error::other(error)
        })
    }

    fn file(&self, name: &str) -> Result<&Cached> {
        self.files
            .iter()
            .find(|f| f.layout.name == name)
            .context("missing snapshot file")
    }
    fn code_bytes(&self, key: &[u8; 32]) -> Result<Option<Vec<u8>>> {
        let b = bucket(key);
        let lo = self.prefixes[b];
        let len = self.prefixes[b + 1] - lo;
        let index = self.file(INDEX)?.range(self, lo, len as usize)?;
        for record in index.as_chunks::<RECORD>().0 {
            if &record[..32] == key {
                let size = u32::from_le_bytes(record[32..36].try_into()?) as usize;
                let offset = u64::from_le_bytes(record[36..44].try_into()?);
                let slab = self.file(ETHREXDB_CODE_FILENAME)?;
                let encoding = encoding(&slab.range(self, 0, 12)?)?;
                ensure!(
                    (1..=encoding.max_payload_len()).contains(&size),
                    "invalid code length"
                );
                let payload = slab.range(self, offset, size)?;
                let code = encoding.decode(&payload).context("invalid slab record")?;
                ensure!(&keccak_hash(&code) == key, "code hash mismatch");
                return Ok(Some(code.into_owned()));
            }
        }
        Ok(None)
    }
    fn set_phase(&self, next: Phase) -> Result<()> {
        save(&self.dir, "phase", &serde_json::to_vec(&next)?)?;
        self.status_tx.send_modify(|status| {
            if status.phase != next {
                status.phase = next;
                status.phase_since = Instant::now();
            }
            if next != Phase::Failed {
                status.issue = None;
                status.error = None;
            }
        });
        eprintln!("Instant Boot {next:?}");
        Ok(())
    }

    fn report(&self, cause: Issue, message: String, foreground: bool) {
        self.failures.fetch_add(1, Ordering::Relaxed);
        self.status_tx.send_modify(|status| {
            // A live follower can fault even after the native image is ready.
            if foreground {
                status.foreground_failures += 1;
                status.last_foreground_issue = Some((cause, Instant::now()));
            }
            if matches!(status.phase, Phase::Verified | Phase::Failed)
                || status.issue == Some(Issue::Corrupt)
            {
                return;
            }
            status.error = Some(message);
            status.issue = Some(cause);
        });
    }

    fn record_failure(&self, error: &anyhow::Error) -> bool {
        let cause = issue(error);
        eprintln!("Instant Boot: {error:#}");
        self.report(cause, format!("{error:#}"), false);
        if cause == Issue::Corrupt {
            if let Err(e) = self.set_phase(Phase::Failed) {
                self.status_tx.send_modify(|status| {
                    status.phase = Phase::Failed;
                    status.phase_since = Instant::now();
                });
                eprintln!("Cannot persist audit failure: {e}");
            }
            return true;
        }
        false
    }

    fn check_running(&self) -> Result<()> {
        ensure!(
            !self.cancelled.load(Ordering::Acquire),
            "Instant Boot cancelled"
        );
        Ok(())
    }

    fn hydrate(self: &Arc<Self>) -> Result<()> {
        // After rename, retry only the parent sync and final phase write.
        if self.published.load(Ordering::Acquire) {
            self.publish()?;
            return self.set_phase(Phase::Verified);
        }
        let mut completed = 0;
        let checked = self.status_tx.borrow().checked_chunks;
        for f in &self.files {
            for start in (0..f.count()).step_by(GROUP) {
                let end = f.count().min(start + GROUP);
                if Arc::strong_count(self) == 1 {
                    anyhow::bail!("follower stopped")
                }
                completed += (end - start) as u64;
                if completed <= checked {
                    continue;
                }
                let result = (start..end)
                    .into_par_iter()
                    .try_for_each(|i| f.chunk(self, i, true).map(drop));
                f.persist(&self.dir)?;
                result?;
                self.status_tx.send_modify(|status| {
                    status.checked_chunks = completed;
                    status.last_progress = Instant::now();
                    status.issue = None;
                    status.error = None;
                });
            }
            ensure!(
                f.file.metadata()?.len() == f.layout.bytes,
                "wrong cached length"
            );
            f.file.sync_all()?;
        }
        // Recheck the signed bytes as we construct the private audit copy.
        self.set_phase(Phase::Verifying)?;
        self.publish()?;
        self.set_phase(Phase::Verified)
    }

    fn check_space(&self, before_hydration: bool) -> Result<()> {
        let mut needed = 0u64;
        let mut total = 0u64;
        for f in &self.files {
            let bytes = f.layout.bytes;
            total = total.saturating_add(bytes);
            // Budget a complete rebuild, a temporary copy of all sidecars,
            // and the cache still to allocate (sparse file length can lie).
            needed = needed.saturating_add(bytes);
            if f.number != 0 {
                needed = needed.saturating_add(bytes);
            }
            if before_hydration {
                let allocated = f.file.metadata()?.blocks().saturating_mul(512);
                needed = needed.saturating_add(bytes.saturating_sub(allocated));
            }
        }
        let reserve = total / 20 + 1_000_000_000;
        crate::download::require_space(&self.dir, needed.saturating_add(reserve))
            .context(LocalFailure)
    }

    fn publish(&self) -> Result<()> {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        let ready = self.dir.join("verified");
        if self.published.load(Ordering::Acquire) {
            File::open(&self.dir)?.sync_all()?;
            return Ok(());
        }
        self.check_space(false)?;
        let stage = private_dir(&self.dir, ".audit-")?;
        let root = &stage.path().join("archive");
        fs::create_dir(root)?;
        fs::create_dir(root.join(CHAIN_HISTORY_SUBDIR))?;
        File::create_new(root.join(DATADIR_LOCK_FILENAME))?.sync_all()?;
        for f in &self.files {
            let name = &f.layout.name;
            let out = if name == ETHREXDB_CODE_FILENAME
                || name.starts_with(&format!("{CHAIN_HISTORY_SUBDIR}/"))
            {
                Some(File::create_new(root.join(name))?)
            } else {
                None
            };
            for i in 0..f.count() {
                let bytes = f.chunk(self, i, true)?;
                if let Some(out) = &out {
                    out.write_all_at(&bytes, (i * SIZE) as u64)?;
                }
            }
            f.persist(&self.dir)?;
            if let Some(out) = out {
                out.sync_all()?;
            }
        }
        let publish = stage.path().join("ready");
        self.check_running()?;
        let record = self.audit(root, &publish).map_err(audit_error)?;
        // A failed record write is local and retryable. Never publish without it.
        record.write(&publish.join(&self.suffix))?;
        let _publish = self
            .publication
            .lock()
            .map_err(|_| io::Error::other("publication poisoned"))?;
        self.check_running()?;
        File::open(&publish)?.sync_all()?;
        renameat_with(CWD, &publish, CWD, &ready, RenameFlags::NOREPLACE)?;
        self.published.store(true, Ordering::Release);
        File::open(&self.dir)?.sync_all()?;
        Ok(())
    }

    fn audit(&self, root: &Path, publish: &Path) -> Result<Verification> {
        let pending = self.dir.join("0.part");
        verify(&pending, &self.anchor.checkpoint)?;
        ethrex_storage::verify_pure_rust_history_readonly(root)?;
        let archive = HistoryArchive::open(root)?;
        let n = self.anchor.checkpoint.block_number;
        let headers = archive.canonical_headers(n..=n)?;
        let head = headers.first().context("missing checkpoint")?;
        let hash = head.compute_block_hash(&NativeCrypto);
        ensure!(
            format!("{hash:#x}") == self.anchor.checkpoint.block_hash
                && format!("{:#x}", head.state_root) == self.anchor.checkpoint.state_root,
            crate::download::bad("wrong history head")
        );
        drop(archive);
        // Rebuild native indexes and Merkle nodes from canonical records.
        // No publisher metadata or replay tail enters the published store.
        let build = publish.join(&self.suffix);
        fs::create_dir_all(&build)?;
        crate::download::rebuild_instant(
            root,
            &pending,
            &build,
            &self.genesis,
            head,
            &self.statement,
        )?;
        let (guard, anchor, tip) = bundle::mount(&build)?;
        ensure!(
            anchor == self.anchor
                && tip.number == n
                && tip.hash == self.anchor.checkpoint.block_hash
                && guard.get_chain_config() == self.statement.chain_config
                && bundle::check_node_record(&build, &anchor)? == self.statement.data_epoch,
            crate::download::bad("wrong rebuilt chain or epoch")
        );
        drop(guard);
        // The rebuild does not run audit_merkle on the native database.
        // Start every check afresh, including State, on the restarted node.
        Ok(Verification::new(Method::InstantBoot, head, hash))
    }
}

// Local failures must remain retryable even when wrapped in the importer's
// BadSnapshot context. The history backend still flattens some OS errors
// into StoreError::Custom strings, so retain those for retry as well.
fn audit_error(error: anyhow::Error) -> anyhow::Error {
    use ethrex_storage::error::StoreError;
    // A file that the snapshot lacks, or that ends early, will not come back.
    let passes = |err: &io::Error| {
        !matches!(
            err.kind(),
            io::ErrorKind::NotFound
                | io::ErrorKind::NotADirectory
                | io::ErrorKind::IsADirectory
                | io::ErrorKind::InvalidData
                | io::ErrorKind::InvalidInput
                | io::ErrorKind::UnexpectedEof
        )
    };
    let transient = error.chain().any(|cause| {
        cause.downcast_ref::<io::Error>().is_some_and(passes)
            || cause
                .downcast_ref::<rustix::io::Errno>()
                .is_some_and(|errno| passes(&(*errno).into()))
            || matches!(
                cause.downcast_ref::<StoreError>(),
                Some(StoreError::ReadError | StoreError::LockError)
            )
            || matches!(
                cause.downcast_ref::<ethrexdb::IoError>(),
                Some(
                    ethrexdb::IoError::FileLocked
                        | ethrexdb::IoError::NoSpace
                        | ethrexdb::IoError::ShortWrite { .. }
                )
            )
            || matches!(cause.downcast_ref::<ethrexdb::IoError>(), Some(ethrexdb::IoError::Os(err)) if passes(err))
            || ethrex_storage::mentions_local_failure(&cause.to_string())
    });
    if transient {
        // Strip any BadSnapshot marker so record_failure keeps retrying.
        anyhow::anyhow!("local audit error: {error:#}").context(LocalFailure)
    } else {
        crate::download::bad(error)
    }
}

impl Snapshot for Boot {
    fn overlay(&self) -> io::Result<File> {
        tempfile::tempfile_in(self.scratch.path())
    }
    fn matches(&self, number: u64, hash: [u8; 32], root: [u8; 32]) -> bool {
        let cp = &self.anchor.checkpoint;
        number == cp.block_number
            && format!("0x{}", hex::encode(hash)) == cp.block_hash
            && format!("0x{}", hex::encode(root)) == cp.state_root
    }
    fn pages(&self) -> u64 {
        self.files[0].layout.bytes / PAGE_SIZE as u64
    }
    fn read(&self, id: u64) -> io::Result<Arc<AlignedPage>> {
        if id >= self.pages() {
            return Err(io::Error::other("out of range"));
        }
        let bytes = self.foreground(self.files[0].range(self, id * PAGE_SIZE as u64, PAGE_SIZE))?;
        let mut page = AlignedPage([0; PAGE_SIZE]);
        page.0.copy_from_slice(&bytes);
        Ok(Arc::new(page))
    }
    fn code(&self, key: &[u8; 32]) -> io::Result<Option<Vec<u8>>> {
        self.foreground(self.code_bytes(key))
    }
    fn status(&self) -> serde_json::Value {
        let status = self.status_tx.borrow();
        serde_json::json!({
            "phase": status.phase,
            "checkpoint": self.anchor.checkpoint.block_number,
            "checkedChunks": status.checked_chunks,
            "totalChunks": status.total_chunks,
            "downloadedBytes": self.downloaded.load(Ordering::Relaxed),
            "failures": self.failures.load(Ordering::Relaxed),
            "productionAllowed": false,
            "error": status.error,
        })
    }
}

fn authenticate(
    s: &Settings,
    genesis: &Genesis,
    epoch: Option<&str>,
    remote: &Source,
    require_finality: bool,
) -> Result<(Image, Statement)> {
    object(Path::new("."), &s.manifest)?;
    let key: TrustedKey = s.trusted_key.parse().map_err(anyhow::Error::msg)?;
    let sig = remote
        .get(&crate::sign::object_name(&s.manifest), None, 1024 * 1024)
        .context(Unavailable)?;
    let statement = key
        .check(&s.manifest, &sig)
        .context("invalid publisher signature")?;
    ensure!(
        statement.data_epoch.as_deref() == epoch,
        "snapshot data epoch {:?} differs from configured data epoch {epoch:?}",
        statement.data_epoch
    );
    ensure!(
        statement.chain_config == genesis.config,
        "unexpected chain config"
    );
    ensure!(
        statement.history_from <= s.history_from
            && s.history_from <= s.anchor.checkpoint.block_number,
        "unexpected history range"
    );
    ensure!(
        !require_finality || statement.finalized,
        "publisher did not confirm finality"
    );
    let bytes = remote
        .get(&s.manifest, None, MAX_MANIFEST as usize)
        .context(Unavailable)?;
    ensure!(hash(&bytes) == s.manifest, "bad manifest hash");
    let image: Image = serde_json::from_slice(&bytes)?;
    requires::check(&image.requires)?;
    ensure!(
        image.format == FORMAT
            && image.anchor == s.anchor
            && image.anchor.chain_id == genesis.config.chain_id
            && image.anchor.genesis_hash == format!("{:#x}", genesis.get_block().hash()),
        "wrong checkpoint"
    );
    ensure!(
        image
            .files
            .first()
            .is_some_and(|f| f.name == ETHREXDB_STATE_FILENAME
                && f.bytes >= 8192
                && f.bytes.is_multiple_of(PAGE_SIZE as u64)),
        "invalid state layout"
    );
    ensure!(image.files.len() <= 16384, "too many snapshot files");
    let mut names = BTreeSet::new();
    let mut total = 0u64;
    for f in &image.files {
        let name = f.name.as_str();
        ensure!(
            names.insert(name)
                && (matches!(name, ETHREXDB_STATE_FILENAME | BOOTSTRAP | INDEX)
                    || bundle::allowed(name)),
            "bad file name"
        );
        total = total.checked_add(f.bytes).context("snapshot overflow")?;
        ensure!(
            total <= s.max_bytes
                && f.bytes.div_ceil((SIZE * GROUP) as u64) == f.groups.len() as u64,
            "invalid snapshot extent"
        );
        for id in &f.groups {
            object(Path::new("."), id)?;
        }
    }
    let p = &image.prefixes;
    ensure!(
        names.contains(ETHREXDB_CODE_FILENAME)
            && names.contains(BOOTSTRAP)
            && p.len() == 4097
            && p[0] == 0
            && p.windows(2)
                .all(|w| w[0] <= w[1] && w[1] % RECORD as u64 == 0)
            && image
                .files
                .iter()
                .any(|f| f.name == INDEX && f.bytes == p[4096]),
        "bad code index"
    );
    let cache = s.work.join(&s.manifest);
    if cache.is_dir() && Path::new(&remote.base) != cache.canonicalize()? {
        save(&cache, &s.manifest, &bytes)?;
        save(&cache, &crate::sign::object_name(&s.manifest), &sig)?;
    }
    Ok((image, statement))
}

impl Boot {
    fn open(
        s: Settings,
        genesis: &Genesis,
        epoch: Option<&str>,
        suffix: &Path,
        require_finality: bool,
    ) -> Result<Arc<Self>> {
        let remote = Source::new(s.source.clone())?;
        object(Path::new("."), &s.manifest)?;
        let dir = s.work.join(&s.manifest);
        ethrex_storage::verify_dir_path_no_symlink(&s.work)?;
        fs::create_dir_all(&s.work)?;
        match fs::DirBuilder::new().create(&dir) {
            Ok(()) => File::open(&s.work)?.sync_all()?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        ethrex_storage::verify_dir_path_no_symlink(&dir)?;
        let lock = cache_file(&dir.join("lock"))?;
        lock.try_lock()
            .context("Instant Boot cache busy")
            .context(LocalFailure)?;
        ensure!(
            !dir.join("verified").try_exists()?,
            "verified directory already exists. Start from it without --instant-boot"
        );
        // Both scratch trees live under the manifest lock. Never follow
        // symlinks or sweep anything outside our reserved private names.
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if [".audit-", ".follower-"].iter().any(|prefix| {
                name.strip_prefix(prefix).is_some_and(|tail| {
                    tail.len() == 6 && tail.bytes().all(|c| c.is_ascii_alphanumeric())
                })
            }) && entry.file_type()?.is_dir()
            {
                let meta = entry.metadata()?;
                if meta.uid() == lock.metadata()?.uid() && meta.mode() & 0o077 == 0 {
                    fs::remove_dir_all(entry.path())?;
                }
            }
        }
        File::open(&dir)?.sync_all()?;
        let local = Source::new(dir.canonicalize()?.display().to_string())?;
        let (image, statement) = authenticate(&s, genesis, epoch, &local, require_finality)
            .or_else(|cached| {
                authenticate(&s, genesis, epoch, &remote, require_finality).map_err(|remote| {
                    if issue(&remote) == Issue::SourceStalled && issue(&cached) == Issue::Rejected {
                        cached
                    } else {
                        remote
                    }
                })
            })?;
        let files = image
            .files
            .into_iter()
            .enumerate()
            .map(|(i, f)| Cached::open(&dir, i, f))
            .collect::<Result<Vec<_>>>()?;
        let scratch = private_dir(&dir, ".follower-")?;
        let boot = Arc::new(Self {
            _lock: lock,
            suffix: suffix.to_owned(),
            scratch,
            remote: Arc::new(remote),
            local,
            status_tx: tokio::sync::watch::channel(Status::new(
                files.iter().map(|f| f.count() as u64).sum(),
            ))
            .0,
            files,
            dir,
            prefixes: image.prefixes,
            anchor: image.anchor,
            statement,
            cancelled: AtomicBool::new(false),
            publication: Mutex::new(()),
            genesis: genesis.clone(),
            published: std::sync::atomic::AtomicBool::new(false),
            failures: AtomicU64::new(0),
            downloaded: AtomicU64::new(0),
            pool: rayon::ThreadPoolBuilder::new().num_threads(24).build()?,
        });
        // Never trust a persisted phase, even Verified. Only the atomic
        // publication of a completely audited directory can enable a builder.
        boot.set_phase(Phase::Hydrating)?;
        boot.check_space(true)?;
        Ok(boot)
    }

    fn bootstrap(self: &Arc<Self>, dir: &Path, genesis: Genesis) -> Result<()> {
        let f = self.file(BOOTSTRAP)?;
        let raw = f.range(self, 0, f.layout.bytes.try_into()?)?;
        let (headers, body, receipts) =
            self.decode_bootstrap(&raw).map_err(crate::download::bad)?;
        let head = headers.last().context("missing checkpoint header")?;
        self.mount_bootstrap(dir, genesis, &headers, head, body, receipts)
    }

    fn decode_bootstrap(&self, raw: &[u8]) -> Result<(Vec<BlockHeader>, BlockBody, Vec<Receipt>)> {
        let (headers, body, receipts): (Vec<u8>, Vec<u8>, Vec<u8>) = serde_json::from_slice(raw)?;
        let headers = Vec::<BlockHeader>::decode(&headers)?;
        let body = BlockBody::decode(&body)?;
        let receipts = Vec::<Receipt>::decode(&receipts)?;
        let head = headers.last().context("missing checkpoint header")?;
        let cp = &self.anchor.checkpoint;
        ensure!(
            head.number == cp.block_number
                && format!("{:#x}", head.compute_block_hash(&NativeCrypto)) == cp.block_hash
                && format!("{:#x}", head.state_root) == cp.state_root,
            "checkpoint header mismatch"
        );
        ensure!(
            headers.len() == head.number.min(256) as usize + 1
                && headers
                    .windows(2)
                    .all(|h| h[0].number.checked_add(1) == Some(h[1].number)
                        && h[0].compute_block_hash(&NativeCrypto) == h[1].parent_hash),
            "invalid ancestor window"
        );
        validate_historical_block_body(head, &body, &NativeCrypto)
            .map_err(|e| anyhow::anyhow!("bad checkpoint body: {e}"))?;
        ensure!(
            receipts.len() == body.transactions.len()
                && compute_receipts_root_and_logs_bloom(&receipts, &NativeCrypto)
                    == (head.receipts_root, head.logs_bloom),
            "invalid checkpoint receipts"
        );
        Ok((headers, body, receipts))
    }

    fn mount_bootstrap(
        self: &Arc<Self>,
        dir: &Path,
        genesis: Genesis,
        headers: &[BlockHeader],
        head: &BlockHeader,
        body: BlockBody,
        receipts: Vec<Receipt>,
    ) -> Result<()> {
        fs::create_dir_all(dir)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let engine = EngineType::EthrexDbPureRust;
            {
                let mut store = Store::new(dir, engine)?;
                store.add_initial_state(genesis).await?;
                store.shutdown().await?;
            }
            // Discard only our private scratch genesis. From here onward no
            // version without the page reader can open this as a live DB.
            let placeholder = File::options()
                .write(true)
                .truncate(true)
                .open(dir.join(ETHREXDB_STATE_FILENAME))?;
            placeholder.sync_all()?;
            let mut config = StoreConfig::default();
            config.ethrexdb.follower = Some(Follower(self.clone()));
            config.ethrexdb.cache_bytes = Some(16 * 1024 * 1024);
            let store = Store::new_with_config(dir, EngineType::EthrexDbPureRust, config)?;
            store.import_canonical_headers(
                &headers.iter().map(HeaderRecord::new).collect::<Vec<_>>(),
            )?;
            store
                .add_backfilled_blocks(
                    vec![BackfilledBlock {
                        header: head.clone(),
                        body,
                        receipts,
                        index_transactions: true,
                    }],
                    head.number,
                )
                .await?;
            store.finish_offline_import(head)?;
            store.shutdown().await?;
            // The next L1 open checks identity before mounting the follower.
            // Only use the authenticated statement and pinned chain here.
            let record = serde_json::json!({
                "backend": "ethrexdb-pure",
                "data_epoch": self.statement.data_epoch,
                "sync_mode": "full",
                "chain_id": self.anchor.chain_id,
                "genesis_hash": self.anchor.genesis_hash,
            });
            save(
                dir,
                ethrex_storage::STORAGE_META_FILENAME,
                &serde_json::to_vec(&record)?,
            )
        })
    }
}

/// A verified directory still needs the node's independent verification gate.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Verified(PathBuf),
    Corrupt,
    Cancelled,
}

/// Supervised by auto. Stop the node generation and release all follower
/// handles before joining on a blocking thread. Dropping requests cancellation
/// but does not drain the worker. Only a successful join permits a handoff.
#[must_use]
pub struct Session {
    boot: Arc<Boot>,
    worker: Option<std::thread::JoinHandle<Result<Outcome>>>,
}

impl Session {
    pub fn directory(&self) -> &Path {
        self.boot.scratch.path()
    }

    pub fn follower(&self) -> Follower {
        Follower(self.boot.clone())
    }

    /// Observe the latest state, including the time verification began.
    /// Copy snapshots before waiting or calling into the session.
    pub fn status(&self) -> tokio::sync::watch::Receiver<Status> {
        self.boot.status_tx.subscribe()
    }

    /// Interrupt retry sleeps and stop scheduling page requests. An audit
    /// already inside the database has to return before join can complete.
    pub fn cancel(&self) {
        let _guard = self
            .boot
            .publication
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.boot.cancelled.store(true, Ordering::Release);
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }

    pub fn join(mut self) -> Result<Outcome> {
        let result = self
            .worker
            .take()
            .context("missing hydration worker")?
            .join()
            .map_err(|_| anyhow::anyhow!("hydration worker panicked"))??;
        ensure!(
            Arc::strong_count(&self.boot) == 1,
            "follower still in use, cannot hand off"
        );
        // Covers cancellation both inside hydrate and during retry backoff.
        ensure!(
            matches!(result, Outcome::Verified(_)) || !self.boot.published.load(Ordering::Acquire),
            "publication interrupted after rename, inspect verified directory"
        );
        Ok(result)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.cancel();
        }
    }
}

/// For auto. The epoch must be the exact one selected under local policy.
/// The selected header is checked against the signed manifest, never accepted
/// as consensus evidence. Run on a blocking thread.
pub fn prepare_candidate(
    candidate: Candidate,
    genesis: Genesis,
    epoch: Option<String>,
    suffix: &Path,
) -> Result<Session> {
    let anchor = Anchor::new(
        genesis.config.chain_id,
        genesis.get_block().hash(),
        &candidate.header,
        candidate.header.compute_block_hash(&NativeCrypto),
    );
    let settings = Settings {
        anchor,
        source: candidate.source,
        work: candidate.work,
        manifest: candidate.manifest,
        trusted_key: candidate.trusted_key,
        history_from: candidate.history_from,
        max_bytes: candidate.max_bytes,
    };
    start(
        settings,
        genesis,
        epoch,
        suffix,
        candidate.require_publisher_finality,
    )
}

/// JSON wrapper for explicit --instant-boot. The node owns the follower
/// directly and the detached worker stops when the last reader disappears.
pub fn prepare(
    settings: &Path,
    genesis: Genesis,
    epoch: Option<String>,
    suffix: &Path,
) -> Result<(PathBuf, Follower)> {
    let settings = serde_json::from_reader(File::open(settings)?)?;
    let mut session = start(settings, genesis, epoch, suffix, false)?;
    drop(session.worker.take());
    Ok((session.directory().to_owned(), session.follower()))
}

fn start(
    s: Settings,
    genesis: Genesis,
    epoch: Option<String>,
    suffix: &Path,
    require_finality: bool,
) -> Result<Session> {
    ensure!(
        suffix
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_))),
        "invalid network suffix"
    );
    let boot = Boot::open(s, &genesis, epoch.as_deref(), suffix, require_finality)?;
    if let Err(error) = boot.bootstrap(&boot.scratch.path().join(suffix), genesis) {
        // The DB may have converted a foreground page fault to a string.
        return Err(match boot.status_tx.borrow().issue {
            Some(Issue::SourceStalled) => error.context(Unavailable),
            Some(Issue::Corrupt) => crate::download::bad(error),
            _ => error,
        });
    }
    for file in &boot.files {
        if file.number == 0 || file.layout.name == BOOTSTRAP {
            file.persist(&boot.dir)?;
        }
    }
    supervise(boot)
}

fn supervise(boot: Arc<Boot>) -> Result<Session> {
    let pool = rayon::ThreadPoolBuilder::new().num_threads(8).build()?;
    let weak = Arc::downgrade(&boot);
    let worker = std::thread::Builder::new()
        .name("instant-boot".into())
        .spawn(move || {
            let mut retry = 1;
            while let Some(boot) = weak.upgrade() {
                if boot.cancelled.load(Ordering::Acquire) || Arc::strong_count(&boot) == 1 {
                    break;
                }
                match pool.install(|| boot.hydrate()) {
                    Ok(()) => {
                        let path = boot.dir.join("verified");
                        eprintln!("Verified snapshot in {}", path.display());
                        return Ok(Outcome::Verified(path));
                    }
                    Err(e) => {
                        if boot.cancelled.load(Ordering::Acquire) && issue(&e) != Issue::Corrupt {
                            break;
                        }
                        if boot.record_failure(&e) {
                            return Ok(Outcome::Corrupt);
                        }
                    }
                }
                drop(boot);
                std::thread::park_timeout(Duration::from_secs(retry));
                retry = (2 * retry).min(60);
            }
            Ok(Outcome::Cancelled)
        })?;
    Ok(Session {
        boot,
        worker: Some(worker),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    // Validly signed bytes need not describe a valid database.
    fn fixture(dir: &Path) -> Result<(Settings, Genesis)> {
        let key = dir.join("test.pem");
        fs::write(
            &key,
            "-----BEGIN PRIVATE KEY-----\nMC4CAQAwBQYDK2VwBCIEINTuctv5E1hK1bbY8fdp+K06/nwoy/HU++CXqI9EdVhC\n-----END PRIVATE KEY-----\n",
        )?;
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
        let signer = Signer::read(&key)?;
        let genesis = Genesis::default();
        let block = genesis.get_block();
        let anchor = Anchor::new(
            genesis.config.chain_id,
            block.hash(),
            &block.header,
            block.hash(),
        );
        let mut files = Vec::new();
        for (name, n) in [
            (ETHREXDB_STATE_FILENAME, SIZE + PAGE_SIZE),
            (ETHREXDB_CODE_FILENAME, 64),
            (BOOTSTRAP, 128),
            (INDEX, 0),
        ] {
            fs::write(dir.join(name), vec![23; n])?;
            files.push(pack_file(dir, dir, name.into())?);
        }
        let data = serde_json::to_vec(&Image {
            format: FORMAT.into(),
            anchor,
            files,
            prefixes: vec![0; 4097],
            requires: vec![],
        })?;
        let manifest = hash(&data);
        save(dir, &manifest, &data)?;
        signer.sign(
            dir,
            &Statement {
                manifest: manifest.clone(),
                history_from: 0,
                chain_config: genesis.config,
                data_epoch: Some("one".into()),
                finalized: true,
            },
        )?;
        Ok((
            Settings {
                source: dir.display().to_string(),
                work: dir.join("cache"),
                manifest,
                trusted_key: signer.public_key(),
                anchor: Anchor::new(
                    genesis.config.chain_id,
                    block.hash(),
                    &block.header,
                    block.hash(),
                ),
                history_from: 0,
                max_bytes: 1 << 20,
            },
            genesis,
        ))
    }

    #[test]
    fn classify_audit_failures() {
        use crate::download::BadSnapshot;
        for error in [
            anyhow::Error::new(io::Error::from_raw_os_error(24))
                .context(BadSnapshot("open".into())),
            ethrexdb::IoError::FileLocked.into(),
            ethrexdb::IoError::NoSpace.into(),
            ethrex_storage::error::StoreError::Custom("failed to read history (os error 5)".into())
                .into(),
        ] {
            assert!(!audit_error(error).is::<BadSnapshot>());
        }
        for message in [
            "ethrexdb: I/O error: no space left on device (ENOSPC)",
            "file is already exclusively locked by another process",
            "short write on page 1",
            "not enough memory for the chain's hashes",
            "poisoned lock",
            "durable writer tainted after failed commit",
            "Task panicked: writer",
        ] {
            let error = ethrex_storage::error::StoreError::Custom(message.into());
            let wrapped = anyhow::Error::new(error).context(BadSnapshot("import".into()));
            assert!(!audit_error(wrapped).is::<BadSnapshot>(), "{message}");
        }
        for message in [
            "missing checkpoint",
            "bad database root in /tmp/poisoned/state",
            "ethrexdb: I/O error: page validation error: checksum mismatch",
        ] {
            assert!(audit_error(anyhow::anyhow!(message)).is::<BadSnapshot>());
        }
        // A signed snapshot without a file that it needs stays without it.
        let missing = io::Error::from_raw_os_error(2);
        assert!(audit_error(anyhow::anyhow!("format.id: {missing}")).is::<BadSnapshot>());
        assert!(audit_error(missing.into()).is::<BadSnapshot>());
    }

    #[test]
    fn unknown_needs_are_refused_before_any_page() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut s, g) = fixture(dir.path())?;
        let mut image: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join(&s.manifest))?)?;
        image["requires"] = serde_json::json!(["code-slab-2", "state-7"]);
        let data = image.to_string();
        s.manifest = hash(data.as_bytes());
        save(dir.path(), &s.manifest, data.as_bytes())?;
        Signer::read(&dir.path().join("test.pem"))?.sign(
            dir.path(),
            &Statement {
                manifest: s.manifest.clone(),
                history_from: 0,
                chain_config: g.config,
                data_epoch: Some("one".into()),
                finalized: true,
            },
        )?;
        // Nothing can be read but the manifest and its signature.
        for entry in fs::read_dir(dir.path())? {
            let path = entry?.path();
            if path.extension().is_some_and(|kind| kind == "pack") {
                fs::remove_file(path)?;
            }
        }
        let err = Boot::open(s, &g, Some("one"), Path::new("net"), false)
            .err()
            .context("unknown needs accepted")?;
        assert_eq!(issue(&err), Issue::Rejected);
        assert!(format!("{err:#}").contains("state-7"), "{err:#}");
        Ok(())
    }

    #[test]
    fn session_distinguishes_stalls_from_audit_and_drains_on_cancel() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (s, g) = fixture(dir.path())?;
        let boot = Boot::open(s, &g, Some("one"), Path::new("net"), false)?;
        let root = boot.dir.clone();
        let pack = dir
            .path()
            .join(format!("{}.pack", boot.files[0].layout.groups[0]));
        fs::remove_file(pack)?;
        let session = supervise(boot)?;
        let status = session.status();
        let deadline = Instant::now() + Duration::from_secs(5);
        while status.borrow().issue.is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(status.borrow().issue, Some(Issue::SourceStalled));
        let reader = session.follower();
        assert!(reader.0.read(0).is_err());
        assert_eq!(status.borrow().foreground_failures, 1);
        drop(reader);
        session.cancel();
        assert_eq!(session.join()?, Outcome::Cancelled);
        assert!(!root.join("verified").exists());
        cache_file(&root.join("lock"))?.try_lock()?;
        Ok(())
    }

    #[test]
    fn cancel_during_post_rename_retry_refuses_handoff() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (s, g) = fixture(dir.path())?;
        let boot = Boot::open(s, &g, Some("one"), Path::new("net"), false)?;
        let ready = boot.dir.join("verified");
        fs::create_dir(&ready)?;
        boot.published.store(true, Ordering::Release);
        // Make the final phase replacement fail after publication.
        let phase = boot.dir.join("phase");
        fs::remove_file(&phase)?;
        fs::create_dir(phase)?;
        let session = supervise(boot)?;
        let status = session.status();
        let deadline = Instant::now() + Duration::from_secs(5);
        while status.borrow().issue.is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        session.cancel();
        assert!(
            session
                .join()
                .unwrap_err()
                .to_string()
                .contains("after rename")
        );
        assert!(ready.is_dir());
        Ok(())
    }

    #[test]
    fn verified_follower_still_reports_foreground_faults() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (s, g) = fixture(dir.path())?;
        let boot = Boot::open(s, &g, Some("one"), Path::new("net"), false)?;
        boot.set_phase(Phase::Verified)?;
        fs::remove_file(
            dir.path()
                .join(format!("{}.pack", boot.files[0].layout.groups[0])),
        )?;
        assert!(boot.read(0).is_err());
        let status = boot.status_tx.borrow();
        assert_eq!(status.phase, Phase::Verified);
        assert_eq!(status.foreground_failures, 1);
        assert_eq!(
            status.last_foreground_issue.map(|v| v.0),
            Some(Issue::SourceStalled)
        );
        Ok(())
    }

    #[test]
    fn required_finality_refreshes_a_cached_statement() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (s, g) = fixture(dir.path())?;
        let cache = s.work.join(&s.manifest);
        fs::create_dir_all(&cache)?;
        fs::copy(dir.path().join(&s.manifest), cache.join(&s.manifest))?;
        Signer::read(&dir.path().join("test.pem"))?.sign(
            &cache,
            &Statement {
                manifest: s.manifest.clone(),
                history_from: 0,
                chain_config: g.config,
                data_epoch: Some("one".into()),
                finalized: false,
            },
        )?;
        let local = Source::new(cache.display().to_string())?;
        assert!(
            !authenticate(&s, &g, Some("one"), &local, false)?
                .1
                .finalized
        );
        assert!(authenticate(&s, &g, Some("one"), &local, true).is_err());
        let sig = crate::sign::object_name(&s.manifest);
        let boot = Boot::open(s, &g, Some("one"), Path::new("net"), true)?;
        assert!(boot.statement.finalized);
        assert_eq!(fs::read(cache.join(&sig))?, fs::read(dir.path().join(sig))?);
        Ok(())
    }

    #[test]
    fn cancelled_session_refuses_handoff_with_a_live_reader() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (s, g) = fixture(dir.path())?;
        let boot = Boot::open(s, &g, Some("one"), Path::new("net"), false)?;
        let root = boot.dir.clone();
        let session = supervise(boot)?;
        let reader = session.follower();
        session.cancel();
        assert!(reader.0.read(0).is_err());
        assert!(
            session
                .join()
                .unwrap_err()
                .to_string()
                .contains("still in use")
        );
        assert!(cache_file(&root.join("lock"))?.try_lock().is_err());
        drop(reader);
        cache_file(&root.join("lock"))?.try_lock()?;
        assert!(!root.join("verified").exists());
        Ok(())
    }

    #[test]
    fn session_reports_corruption_and_slow_verification_separately() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (s, g) = fixture(dir.path())?;
        let boot = Boot::open(s, &g, Some("one"), Path::new("net"), false)?;
        boot.set_phase(Phase::Verifying)?;
        assert_eq!(
            boot.status_tx.borrow().issue_after(Duration::ZERO),
            Some(Issue::SlowVerification)
        );
        boot.record_failure(&audit_error(ethrexdb::IoError::NoSpace.into()));
        assert_eq!(
            boot.status_tx.borrow().issue_after(Duration::ZERO),
            Some(Issue::LocalIo)
        );
        let session = supervise(boot)?;
        let status = session.status();
        assert_eq!(session.join()?, Outcome::Corrupt);
        assert_eq!(status.borrow().phase, Phase::Failed);
        assert_eq!(status.borrow().issue, Some(Issue::Corrupt));
        Ok(())
    }

    #[test]
    fn cache_errors_and_busy_pool_do_not_block_authenticated_hits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (s, g) = fixture(dir.path())?;
        let mut boot = Boot::open(s, &g, Some("one"), Path::new("net"), false)?;
        let path = boot.dir.join("0.part");
        let map = boot.dir.join(&boot.files[0].layout.groups[0]);
        fs::create_dir(&map)?;
        Arc::get_mut(&mut boot).unwrap().files[0].file = File::open(&path)?;
        assert_eq!(boot.read(0)?.0, [23; PAGE_SIZE]);
        assert!(boot.files[0].chunk(&boot, 0, true).is_err());
        fs::remove_dir(&map)?;
        assert!(boot.files[0].chunk(&boot, 0, true).is_err());
        assert_eq!(boot.files[0].bits.lock().unwrap()[0], 0);
        Arc::get_mut(&mut boot).unwrap().files[0].file = cache_file(&path)?;
        assert_eq!(boot.read(0)?.0, [23; PAGE_SIZE]);
        let started = Arc::new(std::sync::Barrier::new(25));
        let release = Arc::new(std::sync::Barrier::new(25));
        for _ in 0..24 {
            let (a, b) = (started.clone(), release.clone());
            boot.pool.spawn(move || {
                a.wait();
                b.wait();
            });
        }
        started.wait();
        let (send, recv) = std::sync::mpsc::channel();
        let reader = boot.clone();
        std::thread::spawn(move || {
            let _ = send.send(reader.read(0));
        });
        let result = recv.recv_timeout(Duration::from_secs(2));
        release.wait();
        assert_eq!(result??.0, [23; PAGE_SIZE]);
        Ok(())
    }

    #[test]
    fn hostile_map_pages_and_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (s, g) = fixture(dir.path())?;
        let root = s.work.join(&s.manifest);
        let data = serde_json::to_vec(
            &serde_json::json!({"source":s.source,"manifest":s.manifest,"trusted_key":s.trusted_key,"work":s.work,"anchor":s.anchor,"history_from":s.history_from,"max_bytes":s.max_bytes}),
        )?;
        let open = || {
            Boot::open(
                serde_json::from_slice(&data)?,
                &g,
                Some("one"),
                Path::new("net"),
                false,
            )
        };
        let boot = open()?;
        assert!(open().is_err());
        let map = dir.path().join(&boot.files[0].layout.groups[0]);
        let wire = map.with_extension("pack");
        let index = fs::read(&map)?;
        let bytes = fs::read(&wire)?;
        fs::write(&map, vec![0; index.len()])?;
        assert!(boot.read(0).is_err());
        fs::write(&map, index)?;
        fs::write(&wire, vec![0; bytes.len()])?;
        assert!(boot.read(0).is_err());
        assert_eq!(boot.files[0].file.metadata()?.len(), 0);
        fs::write(&wire, &bytes)?;
        assert_eq!(boot.read(16)?.0, [23; PAGE_SIZE]);
        assert!(boot.read(17).is_err());
        boot.files[0].persist(&root)?;
        drop(boot);
        let stale = private_dir(&root, ".audit-")?.keep();
        fs::write(stale.join("unfinished"), b"partial")?;
        let link = root.join(".audit-abcdef");
        std::os::unix::fs::symlink(dir.path(), &link)?;
        // A stale Verified marker and a forged all-present map grant no trust.
        fs::write(root.join("phase"), b"\"Verified\"")?;
        fs::write(root.join("0.bits"), [255])?;
        fs::remove_file(&wire)?;
        let boot = open()?;
        assert_eq!(boot.status()["phase"], "Hydrating");
        assert!(!stale.exists());
        assert!(link.is_symlink());
        assert_eq!(boot.read(16)?.0, [23; PAGE_SIZE]);
        assert!(boot.read(0).is_err());
        boot.files[0].file.write_all_at(&[0], SIZE as u64)?;
        assert!(boot.read(16).is_err());
        fs::write(&wire, &bytes)?;
        let hold = boot.clone();
        let error = boot.hydrate().unwrap_err();
        assert_eq!(hold.status()["phase"], "Verifying");
        assert!(!boot.record_failure(&audit_error(io::Error::other("transient").into())));
        let full = ethrex_storage::error::StoreError::Custom(format!(
            "ethrexdb: {}",
            ethrexdb::DbError::Io(ethrexdb::IoError::NoSpace)
        ));
        assert!(!boot.record_failure(&audit_error(full.into())));
        assert_eq!(hold.status()["phase"], "Verifying");
        assert!(boot.record_failure(&error), "{error:#}");
        assert_eq!(hold.status()["phase"], "Failed");
        assert!(hold.status()["error"].is_string());
        assert!(!root.join("verified").exists());
        Ok(())
    }

    #[test]
    fn offline_epoch_mismatch_preserves_the_policy_error() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (s, g) = fixture(dir.path())?;
        let manifest = s.manifest.clone();
        let work = s.work.clone();
        let trusted_key = s.trusted_key.clone();
        drop(Boot::open(s, &g, Some("one"), Path::new("net"), false)?);
        let candidate = Candidate {
            source: dir.path().join("offline").display().to_string(),
            work,
            manifest,
            trusted_key,
            header: g.get_block().header,
            history_from: 0,
            max_bytes: 1 << 20,
            require_publisher_finality: true,
        };
        let err = prepare_candidate(candidate, g, Some("two".into()), Path::new("net"))
            .err()
            .context("wrong epoch accepted")?;
        assert_eq!(issue(&err), Issue::Rejected);
        assert!(
            err.to_string().contains("one") && err.to_string().contains("two"),
            "{err}"
        );
        Ok(())
    }

    #[test]
    fn wrong_epoch_chain_root_key_and_manifest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut s, g) = fixture(dir.path())?;
        let source = Source::new(s.source.clone())?;
        let check = |s: &Settings, g: &Genesis| authenticate(s, g, Some("one"), &source, false);
        check(&s, &g)?;
        let err = authenticate(&s, &g, Some("two"), &source, false)
            .err()
            .context("accepted wrong epoch")?;
        assert!(
            err.to_string().contains("one") && err.to_string().contains("two"),
            "{err}"
        );
        let mut other = g.clone();
        other.config.chain_id += 1;
        assert!(check(&s, &other).is_err());
        let root = std::mem::take(&mut s.anchor.checkpoint.state_root);
        assert!(check(&s, &g).is_err());
        s.anchor.checkpoint.state_root = root;
        let key = std::mem::replace(&mut s.trusted_key, "00".repeat(32));
        assert!(check(&s, &g).is_err());
        s.trusted_key = key;
        fs::write(dir.path().join(&s.manifest), b"{}")?;
        assert!(check(&s, &g).is_err());
        Ok(())
    }

    #[test]
    fn stalled_and_oversized_range_responses_fail_closed() -> Result<()> {
        use std::net::TcpListener;
        for stall in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let remote = Source {
                base: format!("http://{}", listener.local_addr()?),
                client: reqwest::blocking::Client::builder()
                    .no_proxy()
                    .timeout(Duration::from_millis(200))
                    .build()?,
            };
            let server = std::thread::spawn(move || -> io::Result<()> {
                let (mut peer, _) = listener.accept()?;
                let mut request = [0; 1024];
                let _ = peer.read(&mut request)?;
                peer.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 20\r\n\r\nx")?;
                if stall {
                    std::thread::sleep(Duration::from_millis(500))
                } else {
                    peer.write_all(&[1; 19])?;
                }
                Ok(())
            });
            assert!(remote.get("test", Some(0), 10).is_err());
            server.join().expect("server")?;
        }
        Ok(())
    }
}
