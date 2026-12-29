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
};
use ethrex_storage::{
    ETHREXDB_CODE_FILENAME, EngineType, Store, StoreConfig,
    offline_import::{HeaderRecord, HistoryArchive},
    store::BackfilledBlock,
};
use ethrexdb::AlignedPage;
use rayon::prelude::*;
use std::{
    collections::BTreeSet,
    fs, io,
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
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

fn save(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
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
    for entry in bytes.chunks_exact(ENTRY) {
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
    fn leaf(&self, boot: &Boot, i: usize) -> Result<&Leaf> {
        ensure!(i < self.count(), "out of range");
        let group = i / GROUP;
        let id = &self.layout.groups[group];
        let slot = &self.maps[group];
        if slot.get().is_none() {
            let path = boot.dir.join(id);
            let len = (self.count() - group * GROUP).min(GROUP);
            let local = match File::open(&path) {
                Ok(f) => {
                    let mut b = Vec::new();
                    f.take((len * ENTRY + 1) as u64).read_to_end(&mut b)?;
                    decode_map(&b, id, len).ok()
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            let map = if let Some(local) = local {
                local
            } else {
                let bytes = boot.remote.get(id, None, len * ENTRY)?;
                let map = decode_map(&bytes, id, len)?;
                save(&boot.dir, id, &bytes)?;
                map
            };
            let _ = slot.set(map);
        }
        slot.get()
            .and_then(|m| m.get(i % GROUP))
            .context("missing leaf")
    }
    fn chunk(&self, boot: &Boot, i: usize) -> Result<Vec<u8>> {
        let leaf = self.leaf(boot, i)?;
        let _guard = self.locks[i % self.locks.len()]
            .lock()
            .map_err(|_| io::Error::other("chunk lock"))?;
        let offset = i as u64 * SIZE as u64;
        let n = (self.layout.bytes - offset).min(SIZE as u64) as usize;
        let mut buf = vec![0; n];
        let mask = 1 << (i % 8);
        let bit = || {
            self.bits
                .lock()
                .map_err(|_| io::Error::other("bitmap lock"))
        };
        // Recover on-demand writes that raced a crash before bitmap sync.
        if bit()?[i / 8] & mask != 0 || self.file.metadata()?.len() >= offset + n as u64 {
            match self.file.read_exact_at(&mut buf, offset) {
                Ok(()) if *blake3::hash(&buf).as_bytes() == leaf.raw => {
                    bit()?[i / 8] |= mask;
                    return Ok(buf);
                }
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => (),
                Err(e) => return Err(e.into()),
            }
        }
        bit()?[i / 8] &= !mask;
        let wire = boot.remote.get(
            &format!("{}.pack", self.layout.groups[i / GROUP]),
            Some(leaf.offset),
            leaf.size,
        )?;
        ensure!(
            *blake3::hash(&wire).as_bytes() == leaf.wire,
            "bad compressed page hash"
        );
        ensure!(
            snap::raw::decompress_len(&wire)? == n
                && snap::raw::Decoder::new().decompress(&wire, &mut buf)? == n
                && *blake3::hash(&buf).as_bytes() == leaf.raw,
            "invalid snapshot page"
        );
        self.file.write_all_at(&buf, offset)?;
        bit()?[i / 8] |= mask;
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
    let mut offset = 64;
    let mut records = Vec::new();
    let len = slab.metadata()?.len();
    while offset < len {
        let mut record = [0; RECORD];
        slab.read_exact_at(&mut record[..36], offset)?;
        let size = u32::from_le_bytes(record[32..36].try_into()?);
        ensure!(
            (1..=16 * 1024 * 1024).contains(&size),
            "invalid slab record"
        );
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

#[derive(Clone, Copy, Serialize, Debug)]
enum Phase {
    Hydrating,
    Verifying,
    Verified,
}

struct Boot {
    dir: PathBuf,
    _lock: File,
    scratch: tempfile::TempDir,
    suffix: PathBuf,
    remote: Source,
    files: Vec<Cached>,
    prefixes: Vec<u64>,
    anchor: Anchor,
    statement: Statement,
    phase: Mutex<Phase>,
    downloaded: AtomicU64,
    checked: AtomicU64,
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
            let chunk = self.chunk(boot, pos / SIZE)?;
            let start = pos % SIZE;
            let take = (chunk.len() - start).min(len - out.len());
            out.extend_from_slice(&chunk[start..start + take]);
            pos += take;
        }
        Ok(out)
    }
}

impl Boot {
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
        for record in index.chunks_exact(RECORD) {
            if &record[..32] == key {
                let size = u32::from_le_bytes(record[32..36].try_into()?) as usize;
                ensure!(
                    (1..=16 * 1024 * 1024).contains(&size),
                    "invalid code length"
                );
                let offset = u64::from_le_bytes(record[36..44].try_into()?);
                let code = self
                    .file(ETHREXDB_CODE_FILENAME)?
                    .range(self, offset, size)?;
                ensure!(&keccak_hash(&code) == key, "code hash mismatch");
                return Ok(Some(code));
            }
        }
        Ok(None)
    }
    fn set_phase(&self, next: Phase) -> Result<()> {
        save(&self.dir, "phase", &serde_json::to_vec(&next)?)?;
        *self
            .phase
            .lock()
            .map_err(|_| io::Error::other("phase lock"))? = next;
        eprintln!("Instant Boot {next:?}");
        Ok(())
    }
    fn hydrate(self: &Arc<Self>) -> Result<()> {
        let mut completed = 0;
        for f in &self.files {
            for start in (0..f.count()).step_by(GROUP) {
                let end = f.count().min(start + GROUP);
                if Arc::strong_count(self) == 1 {
                    anyhow::bail!("follower stopped")
                }
                completed += (end - start) as u64;
                if completed <= self.checked.load(Ordering::Relaxed) {
                    continue;
                }
                let result = (start..end)
                    .into_par_iter()
                    .try_for_each(|i| f.chunk(self, i).map(drop));
                f.persist(&self.dir)?;
                result?;
                self.checked.store(completed, Ordering::Relaxed);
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

    fn publish(&self) -> Result<()> {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        let ready = self.dir.join("verified");
        let stage = private_dir(&self.dir, ".audit-")?;
        let root = &stage.path().join(&self.suffix);
        fs::create_dir_all(root)?;
        fs::create_dir(root.join(CHAIN_HISTORY_SUBDIR))?;
        File::create_new(root.join(DATADIR_LOCK_FILENAME))?.sync_all()?;
        for f in &self.files {
            let name = &f.layout.name;
            if matches!(name.as_str(), INDEX | BOOTSTRAP) {
                continue;
            }
            // No native state filename until the local root and partition pass.
            let dest = root.join(if name == ETHREXDB_STATE_FILENAME {
                "state.pending"
            } else {
                name
            });
            let out = File::create_new(&dest)?;
            for i in 0..f.count() {
                let bytes = f.chunk(self, i)?;
                out.write_all_at(&bytes, (i * SIZE) as u64)?;
            }
            out.sync_all()?;
        }
        File::open(root.join(CHAIN_HISTORY_SUBDIR))?.sync_all()?;
        let pending = root.join("state.pending");
        verify(&pending, &self.anchor.checkpoint)?;
        ethrex_storage::verify_pure_rust_history_readonly(root)?;
        let archive = HistoryArchive::open(root)?;
        let n = self.anchor.checkpoint.block_number;
        let headers = archive.canonical_headers(n..=n)?;
        let head = headers.first().context("missing checkpoint")?;
        ensure!(
            format!("{:#x}", head.compute_block_hash(&NativeCrypto))
                == self.anchor.checkpoint.block_hash
                && format!("{:#x}", head.state_root) == self.anchor.checkpoint.state_root,
            "wrong history head"
        );
        drop(archive);
        ensure!(
            crate::download::check_history(
                root,
                head,
                self.statement.history_from.saturating_sub(1)
            )? <= self.statement.history_from,
            "incomplete history"
        );
        fs::rename(pending, root.join(ETHREXDB_STATE_FILENAME))?;
        File::open(root)?.sync_all()?;
        let (guard, anchor, tip) = bundle::mount(root)?;
        ensure!(
            anchor == self.anchor
                && guard.get_chain_config() == self.statement.chain_config
                && bundle::check_node_record(root, &anchor)? == self.statement.data_epoch,
            "wrong chain or epoch"
        );
        drop(guard);
        // Discard a publisher's unanchored replay tail, never the cache.
        if tip.number > n {
            bundle::rewind_staging(root)?;
            let (guard, anchor, tip) = bundle::mount(root)?;
            ensure!(
                anchor == self.anchor
                    && tip.number == n
                    && tip.hash == self.anchor.checkpoint.block_hash,
                "rewind failed"
            );
            drop(guard);
            verify(&root.join(ETHREXDB_STATE_FILENAME), &anchor.checkpoint)?;
            File::open(root.join(CHAIN_HISTORY_SUBDIR))?.sync_all()?;
            File::open(root)?.sync_all()?;
        }
        File::open(stage.path())?.sync_all()?;
        renameat_with(CWD, stage.path(), CWD, &ready, RenameFlags::NOREPLACE)?;
        File::open(&self.dir)?.sync_all()?;
        Ok(())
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
        let bytes = self
            .pool
            .install(|| self.files[0].range(self, id * PAGE_SIZE as u64, PAGE_SIZE))
            .map_err(io::Error::other)?;
        let mut page = AlignedPage([0; PAGE_SIZE]);
        page.0.copy_from_slice(&bytes);
        Ok(Arc::new(page))
    }
    fn code(&self, key: &[u8; 32]) -> io::Result<Option<Vec<u8>>> {
        self.pool
            .install(|| self.code_bytes(key))
            .map_err(io::Error::other)
    }
    fn status(&self) -> serde_json::Value {
        serde_json::json!({"phase":*self.phase.lock().unwrap_or_else(|e|e.into_inner()),"checkpoint":self.anchor.checkpoint.block_number,
        "checkedChunks":self.checked.load(Ordering::Relaxed),"totalChunks":self.files.iter().map(Cached::count).sum::<usize>(),
        "downloadedBytes":self.downloaded.load(Ordering::Relaxed),"failures":self.failures.load(Ordering::Relaxed),"productionAllowed":false})
    }
}

fn authenticate(
    s: &Settings,
    genesis: &Genesis,
    epoch: Option<&str>,
    remote: &Source,
) -> Result<(Image, Statement)> {
    object(Path::new("."), &s.manifest)?;
    let key: TrustedKey = s.trusted_key.parse().map_err(anyhow::Error::msg)?;
    let sig = remote.get(&crate::sign::object_name(&s.manifest), None, 1024 * 1024)?;
    let statement = key
        .check(&s.manifest, &sig)
        .context("invalid publisher signature")?;
    ensure!(
        statement.chain_config == genesis.config
            && statement.data_epoch.as_deref() == epoch
            && statement.history_from <= s.history_from
            && s.history_from <= s.anchor.checkpoint.block_number,
        "unexpected chain config, epoch or history"
    );
    let bytes = remote.get(&s.manifest, None, MAX_MANIFEST as usize)?;
    ensure!(hash(&bytes) == s.manifest, "bad manifest hash");
    let image: Image = serde_json::from_slice(&bytes)?;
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
    Ok((image, statement))
}

impl Boot {
    fn open(
        s: Settings,
        genesis: &Genesis,
        epoch: Option<&str>,
        suffix: &Path,
    ) -> Result<Arc<Self>> {
        let remote = Source::new(s.source.clone())?;
        let (image, statement) = authenticate(&s, genesis, epoch, &remote)?;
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
        lock.try_lock().context("Instant Boot cache busy")?;
        ensure!(
            !dir.join("verified").try_exists()?,
            "verified directory already exists. Start from it without --instant-boot"
        );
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
            remote,
            files,
            dir,
            prefixes: image.prefixes,
            anchor: image.anchor,
            statement,
            phase: Mutex::new(Phase::Hydrating),
            checked: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            downloaded: AtomicU64::new(0),
            pool: rayon::ThreadPoolBuilder::new().num_threads(24).build()?,
        });
        // Never trust a persisted phase, even Verified. Only the atomic
        // publication of a completely audited directory can enable a builder.
        boot.set_phase(Phase::Hydrating)?;
        Ok(boot)
    }

    fn bootstrap(self: &Arc<Self>, dir: &Path, genesis: Genesis) -> Result<()> {
        let f = self.file(BOOTSTRAP)?;
        let raw = f.range(self, 0, f.layout.bytes.try_into()?)?;
        let (headers, body, receipts): (Vec<u8>, Vec<u8>, Vec<u8>) = serde_json::from_slice(&raw)?;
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
            Ok(())
        })
    }
}

/// Run on a blocking worker before normal L1 initialization.
pub fn prepare(
    settings: &Path,
    genesis: Genesis,
    epoch: Option<String>,
    suffix: &Path,
) -> Result<(PathBuf, Follower)> {
    ensure!(
        suffix
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_))),
        "invalid network suffix"
    );
    let s: Settings = serde_json::from_reader(File::open(settings)?)?;
    let boot = Boot::open(s, &genesis, epoch.as_deref(), suffix)?;
    let base = boot.scratch.path().to_owned();
    boot.bootstrap(&base.join(suffix), genesis)?;
    for file in &boot.files {
        if file.number == 0 || file.layout.name == BOOTSTRAP {
            file.persist(&boot.dir)?;
        }
    }
    let weak = Arc::downgrade(&boot);
    std::thread::Builder::new()
        .name("instant-boot".into())
        .spawn(move || {
            let result = rayon::ThreadPoolBuilder::new().num_threads(8).build();
            let Ok(pool) = result else {
                eprintln!("Instant Boot worker initialization failed");
                return;
            };
            while let Some(boot) = weak.upgrade() {
                match pool.install(|| boot.hydrate()) {
                    Ok(()) => {
                        eprintln!(
                            "Verified snapshot in {}",
                            boot.dir.join("verified").display()
                        );
                        break;
                    }
                    Err(e) => {
                        boot.failures.fetch_add(1, Ordering::Relaxed);
                        eprintln!("Instant Boot paused: {e:#}");
                        if !matches!(
                            *boot.phase.lock().unwrap_or_else(|e| e.into_inner()),
                            Phase::Hydrating
                        ) {
                            break;
                        }
                    }
                }
                drop(boot);
                std::thread::sleep(Duration::from_secs(5));
            }
        })?;
    Ok((base, Follower(boot)))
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
        })?;
        let manifest = hash(&data);
        save(dir, &manifest, &data)?;
        signer.sign(
            dir,
            &Statement {
                manifest: manifest.clone(),
                history_from: 0,
                chain_config: genesis.config.clone(),
                data_epoch: Some("one".into()),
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
        // A stale Verified marker and a forged all-present map grant no trust.
        fs::write(root.join("phase"), b"\"Verified\"")?;
        fs::write(root.join("0.bits"), [255])?;
        fs::remove_file(&wire)?;
        let boot = open()?;
        assert_eq!(boot.status()["phase"], "Hydrating");
        assert_eq!(boot.read(16)?.0, [23; PAGE_SIZE]);
        assert!(boot.read(0).is_err());
        boot.files[0].file.write_all_at(&[0], SIZE as u64)?;
        assert!(boot.read(16).is_err());
        fs::write(&wire, &bytes)?;
        let hold = boot.clone();
        assert!(boot.hydrate().is_err());
        assert_eq!(hold.status()["phase"], "Verifying");
        assert!(!root.join("verified").exists());
        Ok(())
    }

    #[test]
    fn wrong_epoch_chain_root_key_and_manifest() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (mut s, g) = fixture(dir.path())?;
        let source = Source::new(s.source.clone())?;
        let check = |s: &Settings, g: &Genesis| authenticate(s, g, Some("one"), &source);
        check(&s, &g)?;
        assert!(authenticate(&s, &g, Some("two"), &source).is_err());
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
