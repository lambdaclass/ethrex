//! Offline pure EthrexDB bundle. Only the state file is committed by the execution
//! root. The caller must also pin the manifest to authenticate history and configuration.
use super::*;
use crate::{
    download::state::ArchiveState,
    packing::{Format, Packed, Packer, Packing, Unpacker},
    sign::{Signer, Statement},
};
use ethrex_common::H256;
use ethrex_storage::{
    CHAIN_HISTORY_SUBDIR, DATADIR_LOCK_FILENAME, ETHREXDB_CODE_FILENAME, ETHREXDB_STATE_FILENAME,
    ETHREXDB_STORE_SCHEMA_VERSION, HISTORY_TAINT_FILENAME, STORAGE_META_FILENAME,
    STORE_METADATA_FILENAME, Store, StoreConfig, configured_external_code_slab_paths,
    is_pure_rust_history_snapshot_file, store::read_store_schema_version,
    validate_pure_rust_history_dir_readonly, verify_pure_rust_history_readonly,
};
use ethrexdb::code_slab::Encoding;
use rayon::prelude::*;
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::{
    collections::{BTreeSet, HashSet},
    fs,
    os::unix::fs::OpenOptionsExt,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Args, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Anchor {
    #[arg(long)]
    pub(crate) chain_id: u64,
    #[arg(long)]
    pub(crate) genesis_hash: String,
    #[command(flatten)]
    pub(crate) checkpoint: Checkpoint,
}

impl Anchor {
    pub(crate) fn is_same_chain(&self, other: &Self) -> bool {
        self.chain_id == other.chain_id && self.genesis_hash == other.genesis_hash
    }

    pub(crate) fn new(
        chain_id: u64,
        genesis: ethrex_common::H256,
        header: &ethrex_common::types::BlockHeader,
        hash: ethrex_common::H256,
    ) -> Self {
        Self {
            chain_id,
            genesis_hash: format!("{genesis:#x}"),
            checkpoint: Checkpoint {
                block_number: header.number,
                block_hash: format!("{hash:#x}"),
                state_root: format!("{:#x}", header.state_root),
            },
        }
    }
}

#[derive(Args, Debug)]
pub(super) struct Trust {
    #[command(flatten)]
    anchor: Anchor,
    /// Independently trusted genesis JSON, including the full fork schedule.
    #[arg(long)]
    genesis_file: PathBuf,
    /// Preserve a replay tail only when this independently trusted tip matches.
    #[arg(long)]
    replay_tip_hash: Option<String>,
}

impl Trust {
    fn check_identity(&self, store: &Store, anchor: &Anchor) -> Result<()> {
        ensure!(anchor == &self.anchor, "directory checkpoint mismatch");
        let genesis = ethrex_common::types::Genesis::try_from(self.genesis_file.as_path())?;
        ensure!(
            genesis.config == store.get_chain_config()
                && format!("{:#x}", genesis.get_block().hash()) == anchor.genesis_hash,
            "trusted genesis or chain configuration mismatch"
        );
        Ok(())
    }

    fn check(&self, store: &Store, anchor: &Anchor, tip: &HistoryTip) -> Result<()> {
        self.check_identity(store, anchor)?;
        if tip.number > anchor.checkpoint.block_number || self.replay_tip_hash.is_some() {
            ensure!(
                self.replay_tip_hash.as_ref() == Some(&tip.hash),
                "replay tail requires an independently trusted --replay-tip-hash"
            );
        }
        Ok(())
    }
}

#[derive(Serialize)]
pub(crate) struct HistoryTip {
    pub(crate) number: u64,
    pub(crate) hash: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Bundle {
    pub(crate) version: u8,
    pub(crate) anchor: Anchor,
    pub(crate) state_manifest: String,
    pub(crate) files: Vec<Sidecar>,
    /// ID of the [`Packing`], if the chunks are not stored as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) packing: Option<String>,
    /// Version of the bytecode file, unless it is the first one. A client that does not know this field
    /// or the version refuses the manifest, and not only the database after the download.
    #[serde(default = "first", skip_serializing_if = "is_first")]
    pub(crate) code_version: u32,
}

pub(crate) fn first() -> u32 {
    1
}

#[allow(clippy::trivially_copy_pass_by_ref)]
pub(crate) fn is_first(version: &u32) -> bool {
    *version == first()
}

impl Bundle {
    pub(crate) fn has_known_version(&self) -> bool {
        self.version
            == match self.packing {
                None => BUNDLE_VERSION,
                Some(_) => PACKED_BUNDLE_VERSION,
            }
            && Encoding::from_version(self.code_version).is_some()
    }
}

/// The version of the bytecode file in `dir`. Without one, all bytecode is in the history.
pub(crate) fn code_version(dir: &Path) -> Result<u32> {
    let mut file = match File::open(dir.join(ETHREXDB_CODE_FILENAME)) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(first()),
        file => file?,
    };
    let mut header = [0; 12];
    file.read_exact(&mut header)?;
    let version = u32::from_le_bytes(header[8..].try_into()?);
    ensure!(
        Encoding::from_version(version).is_some(),
        "unsupported version {version} of the bytecode file"
    );
    Ok(version)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sidecar {
    pub(crate) name: String,
    pub(crate) bytes: u64,
    pub(crate) chunks: Vec<String>,
}

impl Sidecar {
    pub(crate) fn check_length(&self) -> Result<()> {
        ensure!(
            self.bytes.div_ceil(CHUNK as u64) == self.chunks.len() as u64,
            "invalid sidecar length"
        );
        Ok(())
    }
}

// Version 2 contained flat RocksDB files. Never interpret them as native history.
pub(crate) const BUNDLE_VERSION: u8 = 3;
/// Version 3 with packed chunks.
pub(crate) const PACKED_BUNDLE_VERSION: u8 = 4;

pub(crate) fn allowed(name: &str) -> bool {
    matches!(
        name,
        STORE_METADATA_FILENAME | STORAGE_META_FILENAME | ETHREXDB_CODE_FILENAME
    ) || name.split_once('/').is_some_and(|(dir, file)| {
        dir == CHAIN_HISTORY_SUBDIR && is_pure_rust_history_snapshot_file(file)
    })
}

/// The node's own record of a datadir. Its `full` sync mode bars automatic resets. Its data epoch
/// lets an operator's explicit setting be compared, so a copy must keep both. The types are the
/// node's: it refuses to start on a record that it cannot decode.
#[derive(Deserialize)]
struct NodeRecord {
    backend: String,
    data_epoch: Option<String>,
    sync_mode: Option<String>,
    chain_id: Option<u64>,
    genesis_hash: Option<String>,
}

/// Return the data epoch in the record. Stores written without the node have no record. Never
/// invent one for them.
pub(crate) fn check_node_record(dir: &Path, anchor: &Anchor) -> Result<Option<String>> {
    let Some(raw) = ethrex_storage::read_datadir_regular_file_safe(dir, STORAGE_META_FILENAME)?
    else {
        return Ok(None);
    };
    let record: NodeRecord =
        serde_json::from_slice(&raw).with_context(|| format!("invalid {STORAGE_META_FILENAME}"))?;
    ensure!(
        record.backend.trim().eq_ignore_ascii_case("ethrexdb-pure")
            && record
                .sync_mode
                .is_none_or(|mode| matches!(mode.as_str(), "snap" | "full" | "dev"))
            && record.chain_id.is_none_or(|id| id == anchor.chain_id)
            && record
                .genesis_hash
                .is_none_or(|hash| hash.trim().eq_ignore_ascii_case(&anchor.genesis_hash)),
        "{STORAGE_META_FILENAME} disagrees with the database or is not an L1 record"
    );
    Ok(record.data_epoch)
}

// Create the target with owner-only access. Copying the mode of a write-protected
// source would leave a clone that its own writer cannot open.
fn copy_file(source: &Path, target: &Path) -> Result<()> {
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)?;
    std::io::copy(&mut File::open(source)?, &mut out)?;
    out.sync_all()?;
    Ok(())
}

// Startup moves an old base datadir into its network directory file by file. Until that ends,
// either side can hold the database without the node's record, or the reverse.
const MIGRATION_MARKER: &str = ".ethrex_migration_in_progress";

pub(crate) fn check_layout(dir: &Path) -> Result<()> {
    let resolved = dir.canonicalize()?;
    if let Some(base) = resolved.parent() {
        match base.join(MIGRATION_MARKER).symlink_metadata() {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
            Ok(_) => anyhow::bail!(
                "unfinished datadir migration in {}; restart the node to complete it",
                base.display()
            ),
        }
    }
    for name in [
        "CURRENT",
        // A sequencer journal can hold blocks newer than the history tip.
        "ethrexdb.journal",
        ".ethrex_transition_in_progress",
        MIGRATION_MARKER,
        "ethrexdb.pivot_manifest",
        "ethrexdb.dat.prev",
    ] {
        match dir.join(name).symlink_metadata() {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
            Ok(_) => anyhow::bail!("unsupported or unfinished storage layout: {name}"),
        }
    }
    for name in [
        DATADIR_LOCK_FILENAME,
        ETHREXDB_STATE_FILENAME,
        STORE_METADATA_FILENAME,
    ] {
        ensure!(
            dir.join(name)
                .symlink_metadata()
                .with_context(|| format!("required file {name}"))?
                .is_file(),
            "not a regular file: {name}"
        );
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let bytes = name.as_encoded_bytes();
        ensure!(
            !bytes.starts_with(b"rollup_store") && !bytes.starts_with(b"checkpoint_batch_"),
            "unsupported L2 artifact: {name:?}"
        );
        if name.to_str().is_some_and(allowed) {
            ensure!(
                entry.file_type()?.is_file(),
                "invalid database sidecar {:?}",
                entry.file_name()
            );
        }
    }
    validate_pure_rust_history_dir_readonly(dir, CHAIN_HISTORY_SUBDIR)?;
    ensure!(
        !dir.join(CHAIN_HISTORY_SUBDIR)
            .join(HISTORY_TAINT_FILENAME)
            .try_exists()?,
        "the history lost writes after a disk error ({HISTORY_TAINT_FILENAME}), see the node's log"
    );
    ensure!(
        read_store_schema_version(dir)? == Some(ETHREXDB_STORE_SCHEMA_VERSION),
        "incompatible database schema"
    );
    ensure!(
        configured_external_code_slab_paths(dir)?.is_empty(),
        "external code slab is not portable"
    );
    Ok(())
}

/// Open a stopped datadir read-only, unless the node left something unfinished in it. This takes
/// the same shared datadir lock as the RPC replica.
pub(crate) fn attach(dir: &Path) -> Result<Store> {
    check_layout(dir)?;
    let (store, backend) =
        Store::open_read_only_strict_with_config(dir, StoreConfig::default(), None)?;
    ensure!(backend == "ethrexdb-pure", "expected pure EthrexDB");
    check_layout(dir)?;
    // Rollup and chain state may disagree until the node finishes this at startup.
    ensure!(
        store.pending_l2_rewind()?.is_none(),
        "unfinished L2 rewind; restart the node to complete it"
    );
    // The rows it names may be above the head and not canonical.
    ensure!(
        !store.has_pending_canonical_staging()?,
        "unfinished sync publication; let the node finish syncing, then stop it cleanly"
    );
    store.verify_v2_genesis_compatibility()?;
    Ok(store)
}

// Keep this guard alive throughout capture. It checks canonical history against the DB.
pub(crate) fn mount(dir: &Path) -> Result<(Store, Anchor, HistoryTip)> {
    let store = attach(dir)?;
    timed("checked history files", || {
        Ok(verify_pure_rust_history_readonly(dir)?)
    })?;
    let (number, hash) = timed("checked canonical headers and bodies", || {
        Ok(store.verify_snapshot_history()?)
    })?;
    let tip = HistoryTip {
        number,
        hash: format!("{hash:#x}"),
    };
    let anchor = anchor(dir, &store)?;
    timed("checked code slab", || {
        Ok(store.verify_snapshot_code_slab()?)
    })?;
    let codes = timed("listed accounts", || {
        let path = dir.join(ETHREXDB_STATE_FILENAME);
        let pages = Arc::new(PosixFileStore::open_read_only_shared_lock(&path)?);
        Ok(ArchiveState::all_codes(&open(&path)?, pages)?)
    })?;
    check_codes(&store, &codes, &Default::default())?;
    Ok((store, anchor, tip))
}

/// [`mount`] without the long checks.
pub(crate) fn mount_unchecked(dir: &Path) -> Result<(Store, Anchor)> {
    let store = attach(dir)?;
    let anchor = anchor(dir, &store)?;
    Ok((store, anchor))
}

fn anchor(dir: &Path, store: &Store) -> Result<Anchor> {
    let header = store.try_get_latest_block_header()?;
    let genesis = store
        .get_canonical_block_hash_sync(0)?
        .context("missing canonical genesis")?;
    let genesis_header = store
        .get_block_header(0)?
        .context("missing genesis header")?;
    ensure!(
        genesis_header.number == 0 && genesis_header.hash() == genesis,
        "invalid canonical genesis header"
    );
    let chain_id = store.get_chain_config().chain_id;
    let anchor = Anchor::new(chain_id, genesis, &header, header.hash());
    check_node_record(dir, &anchor)?;
    Ok(anchor)
}

pub(crate) fn check_codes(store: &Store, codes: &HashSet<H256>, stop: &AtomicBool) -> Result<()> {
    timed("checked account bytecode", || {
        codes.par_iter().try_for_each(|hash| {
            ensure!(!stop.load(Ordering::Relaxed), "the check was stopped");
            ensure!(
                store.verify_account_code_integrity(*hash)?,
                "missing or invalid bytecode {hash:#x}"
            );
            Ok(())
        })
    })
}

/// Whether the node was told that this block is final before it stopped.
pub(crate) fn is_final(store: &Store, header: &ethrex_common::types::BlockHeader) -> Result<bool> {
    let known = store.get_finalized_block_number_sync()?;
    Ok(known.is_some_and(|number| number >= header.number))
}

pub(super) fn inspect(dir: &Path) -> Result<()> {
    let (_guard, anchor, tip) = mount(dir)?;
    print_identity(&anchor, &tip)
}

fn print_identity(anchor: &Anchor, tip: &HistoryTip) -> Result<()> {
    let mut value = serde_json::to_value(anchor)?;
    value["history_tip"] = serde_json::to_value(tip)?;
    println!("{value}");
    Ok(())
}

fn compare_chunks(path: &Path, bytes: u64, chunks: &[String]) -> Result<()> {
    let mut file = File::open(path)?;
    ensure!(
        file.metadata()?.len() == bytes && bytes.div_ceil(CHUNK as u64) == chunks.len() as u64,
        "manifest length mismatch: {}",
        path.display()
    );
    let mut buf = vec![0; CHUNK];
    let mut remaining = bytes;
    for id in chunks {
        let n = remaining.min(CHUNK as u64) as usize;
        file.read_exact(&mut buf[..n])?;
        ensure!(
            digest(&buf[..n]) == *id,
            "manifest digest mismatch: {}",
            path.display()
        );
        remaining -= n as u64;
    }
    Ok(())
}

pub(super) fn verify_dir(
    dir: &Path,
    expected: &Trust,
    pinned: Option<(&Path, &str)>,
) -> Result<()> {
    let (guard, anchor, tip) = mount(dir)?;
    expected.check(&guard, &anchor, &tip)?;
    verify(
        &dir.join(ETHREXDB_STATE_FILENAME),
        &expected.anchor.checkpoint,
    )?;
    if let Some((objects, id)) = pinned {
        let bundle = read_bundle(objects, id, expected)?;
        let state: Manifest =
            serde_json::from_slice(&read_object(objects, &bundle.state_manifest, MAX_MANIFEST)?)?;
        ensure!(
            state.version == 1 && state.checkpoint == anchor.checkpoint,
            "state manifest mismatch"
        );
        compare_chunks(
            &dir.join(ETHREXDB_STATE_FILENAME),
            state.bytes,
            &state.chunks,
        )?;
        ensure!(
            sidecars(dir)?
                .iter()
                .eq(bundle.files.iter().map(|f| &f.name)),
            "manifest file set mismatch"
        );
        for file in bundle.files {
            compare_chunks(&dir.join(file.name), file.bytes, &file.chunks)?;
        }
    }
    print_identity(&anchor, &tip)
}

pub(crate) fn outside_source(source: &Path, target: &Path) -> Result<()> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let resolved = if target.try_exists()? {
        target.canonicalize()?
    } else {
        parent.canonicalize()?
    };
    ensure!(
        !resolved.starts_with(source.canonicalize()?),
        "keep output outside the source datadir"
    );
    Ok(())
}

pub(crate) fn sidecars(dir: &Path) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if allowed(&name) {
            ensure!(entry.file_type()?.is_file(), "invalid sidecar {name}");
            names.push(name);
        }
    }
    for entry in fs::read_dir(dir.join(CHAIN_HISTORY_SUBDIR))? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid history filename"))?;
        if matches!(name.as_str(), "manifest.bin.tmp" | "durable.bin.tmp") {
            continue;
        }
        ensure!(
            entry.file_type()?.is_file() && is_pure_rust_history_snapshot_file(&name),
            "invalid history file {name}"
        );
        names.push(format!("{CHAIN_HISTORY_SUBDIR}/{name}"));
    }
    names.sort();
    Ok(names)
}

fn file_digest(path: &Path) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    std::io::copy(&mut File::open(path)?, &mut hash)?;
    Ok(hash.finalize().into())
}

pub(super) fn local(source: &Path, destination: &Path, expected: &Trust) -> Result<()> {
    outside_source(source, destination)?;
    let (guard, anchor, tip) = mount(source)?;
    if expected.replay_tip_hash.is_some() {
        expected.check(&guard, &anchor, &tip)?;
    } else {
        expected.check_identity(&guard, &anchor)?;
    }
    stage(destination, expected, |dir| {
        let snapshot = dir.join(ETHREXDB_STATE_FILENAME);
        timed("captured state", || {
            Ok(open(&source.join(ETHREXDB_STATE_FILENAME))?.snapshot_to_file(&snapshot)?)
        })?;
        timed("copied and compared sidecars", || {
            for name in sidecars(source)? {
                let target = dir.join(&name);
                let path = source.join(name);
                copy_file(&path, &target)?;
                ensure!(
                    file_digest(&path)? == file_digest(&target)?,
                    "sidecar copy mismatch: {}",
                    path.display()
                );
            }
            Ok(())
        })
    })
}

/// Pack a stopped datadir. With `index`, also list the snapshot in `index.json` for downloads and
/// keep that many of the newest entries. With `signing_key`, sign it.
pub(super) fn pack_dir(
    source: &Path,
    objects: &Path,
    index: Option<usize>,
    signing_key: Option<&Path>,
    format: Format,
) -> Result<String> {
    outside_source(source, objects)?;
    let signer = signing_key.map(Signer::read).transpose()?;
    let (guard, anchor, _) = mount(source)?;
    let data_epoch = check_node_record(source, &anchor)?;
    let state = capture(&source.join(ETHREXDB_STATE_FILENAME), objects)?;
    ensure!(
        state.checkpoint == anchor.checkpoint,
        "snapshot and history disagree"
    );
    let (state_manifest, files, packing) = match format {
        Format::Raw => pack_raw(source, objects, state)?,
        _ => pack_smaller(source, objects, state, format)?,
    };
    let data = serde_json::to_vec(&Bundle {
        version: match packing {
            None => BUNDLE_VERSION,
            Some(_) => PACKED_BUNDLE_VERSION,
        },
        anchor,
        state_manifest,
        files,
        packing,
        code_version: code_version(source)?,
    })?;
    ensure!(
        data.len() as u64 <= MAX_MANIFEST,
        "directory manifest too large"
    );
    let dir = File::open(objects)?;
    dir.sync_all()?;
    let id = publish(objects, &data)?;
    dir.sync_all()?;
    if signer.is_none() && index.is_none() {
        return Ok(id);
    }
    // Nothing may be signed or listed before this passed.
    let header = guard.try_get_latest_block_header()?;
    crate::download::check_logs(&read_bundle_files(objects, &id)?)?;
    let first = timed("checked recent history", || {
        crate::download::check_history(source, &header, 0)
    })?;
    if let Some(signer) = signer {
        signer.sign(
            objects,
            &Statement {
                manifest: id.clone(),
                history_from: first,
                chain_config: guard.get_chain_config(),
                data_epoch,
                finalized: is_final(&guard, &header)?,
            },
        )?;
        eprintln!("clone: signed for --trusted-key {}", signer.public_key());
    }
    if let Some(keep) = index {
        crate::download::add_to_index(objects, &id, &header, keep)?;
    }
    Ok(id)
}

/// IDs of the state manifest and the packing, and the other files.
type Stored = (String, Vec<Sidecar>, Option<String>);

/// Store every chunk as it is.
fn pack_raw(source: &Path, objects: &Path, state: Capture) -> Result<Stored> {
    let id = store_state(objects, state)?;
    let files = timed("packed sidecars", || {
        let pack = |name: String| {
            let mut file = File::open(source.join(&name))?;
            let bytes = file.metadata()?.len();
            let chunks = publish_chunks(objects, &mut file, bytes)?;
            Ok(Sidecar {
                name,
                bytes,
                chunks,
            })
        };
        sidecars(source)?.into_iter().map(pack).collect()
    })?;
    Ok((id, files, None))
}

/// Store every chunk in a smaller form.
fn pack_smaller(source: &Path, objects: &Path, state: Capture, format: Format) -> Result<Stored> {
    let file = File::open(&state.path)?;
    let bytes = file.metadata()?.len();
    let packer = timed("looked for common slots", || {
        Packer::new(objects, format, &file)
    })?;
    let (chunks, packed) = timed("packed state", || {
        packer.file(ETHREXDB_STATE_FILENAME, &file)
    })?;
    // Free the space before the other files need some.
    drop(file);
    let Capture {
        checkpoint,
        _staging: staging,
        ..
    } = state;
    staging.close()?;
    let state_manifest = publish_state_manifest(objects, checkpoint, bytes, chunks)?;
    let done: Vec<(Sidecar, Vec<Packed>)> = timed("packed sidecars", || {
        let pack = |name: String| {
            let file = File::open(source.join(&name))?;
            let bytes = file.metadata()?.len();
            let (chunks, packed) = packer.file(&name, &file)?;
            let file = Sidecar {
                name,
                bytes,
                chunks,
            };
            // The source is stopped, but nothing else has compared the length yet.
            file.check_length()?;
            Ok((file, packed))
        };
        sidecars(source)?.into_par_iter().map(pack).collect()
    })?;
    let (files, packed_files): (Vec<_>, Vec<_>) = done.into_iter().unzip();
    let packing = Packing::new(packer.finish()?, packed, packed_files);
    packing.check(bytes, &files)?;
    let raw: u64 = bytes + files.iter().map(|file| file.bytes).sum::<u64>();
    let small: u64 = packing.objects().map(|(_, bytes)| bytes).sum();
    eprintln!(
        "clone: {:.1} GB of files take {:.1} GB",
        raw as f64 / 1e9,
        small as f64 / 1e9
    );
    let packing = serde_json::to_vec(&packing)?;
    ensure!(packing.len() as u64 <= MAX_MANIFEST, "too many objects");
    Ok((state_manifest, files, Some(publish(objects, &packing)?)))
}

/// The packing of a bundle, checked against the lengths of the files.
pub(crate) fn parse_packing(raw: &[u8], state_bytes: u64, files: &[Sidecar]) -> Result<Packing> {
    let packing: Packing = serde_json::from_slice(raw)?;
    packing.check(state_bytes, files)?;
    Ok(packing)
}

fn read_bundle_files(objects: &Path, id: &str) -> Result<Vec<Sidecar>> {
    let bundle: Bundle = serde_json::from_slice(&read_object(objects, id, MAX_MANIFEST)?)?;
    Ok(bundle.files)
}

fn read_bundle(objects: &Path, id: &str, expected: &Trust) -> Result<Bundle> {
    let bundle: Bundle = serde_json::from_slice(&read_object(objects, id, MAX_MANIFEST)?)?;
    ensure!(
        bundle.has_known_version() && bundle.anchor == expected.anchor,
        "wrong bundle version or trusted checkpoint"
    );
    let mut names = BTreeSet::new();
    for f in &bundle.files {
        ensure!(
            allowed(&f.name) && names.insert(&f.name),
            "invalid or duplicate sidecar name"
        );
        f.check_length()?;
    }
    Ok(bundle)
}

pub(super) fn restore_dir(
    objects: &Path,
    id: &str,
    destination: &Path,
    expected: &Trust,
) -> Result<()> {
    let bundle = read_bundle(objects, id, expected)?;
    let packed = match &bundle.packing {
        None => None,
        Some(id) => {
            let state = read_object(objects, &bundle.state_manifest, MAX_MANIFEST)?;
            let state: Manifest = serde_json::from_slice(&state)?;
            let raw = read_object(objects, id, MAX_MANIFEST)?;
            let packing = parse_packing(&raw, state.bytes, &bundle.files)?;
            Some((Unpacker::new(objects, &packing)?, packing))
        }
    };
    // Reads chunks of the state file, or of another file.
    let read = |file: Option<usize>| {
        let packed = packed.as_ref().map(|(unpacker, packing)| {
            let list = file.map_or(packing.state(), |file| packing.files()[file].as_slice());
            (unpacker, list)
        });
        move |index: usize, id: &str, offset: u64, len: usize| match packed {
            None => read_object(objects, id, len as u64),
            Some((unpacker, list)) => unpacker.chunk(&list[index], id, offset, len),
        }
    };
    stage(destination, expected, |dir| {
        let mut state = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(ETHREXDB_STATE_FILENAME))?;
        assemble_state(
            objects,
            &bundle.state_manifest,
            &mut state,
            &expected.anchor.checkpoint,
            read(None),
        )?;
        drop(state);
        timed("restored sidecars", || {
            for (index, f) in bundle.files.iter().enumerate() {
                let mut file = File::create_new(dir.join(&f.name))?;
                assemble(&mut file, f.bytes, &f.chunks, read(Some(index)))?;
                file.sync_all()?;
            }
            Ok(())
        })
    })
}

// Reconcile only the validated private copy. Use a dedicated runtime because the
// synchronous CLI is invoked both inside the node runtime and as a standalone tool.
fn rewind_staging(dir: &Path) -> Result<()> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| -> Result<()> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(async {
                    let writer = Store::new(dir, ethrex_storage::EngineType::EthrexDbPureRust)?;
                    let outcome = writer.reconcile_v2_head_on_startup(true);
                    writer.shutdown().await?;
                    ensure!(
                        matches!(
                            outcome?,
                            ethrex_storage::V2StartupReconcileOutcome::Rewound { .. }
                        ),
                        "could not rewind snapshot to the durable checkpoint"
                    );
                    Ok(())
                })
            })
            .join()
            .map_err(|_| anyhow::anyhow!("snapshot rewind worker panicked"))?
    })
}

// Only the destination rename is observable. Staging stays on the same filesystem,
// and even a concurrent publication can never replace an existing directory.
fn stage(
    destination: &Path,
    expected: &Trust,
    populate: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    ensure!(!destination.try_exists()?, "destination already exists");
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let staging = private_dir(parent, ".ethrex-clone-restore-")?;
    let dir = staging.path();
    let history = dir.join(CHAIN_HISTORY_SUBDIR);
    fs::create_dir(&history)?;
    populate(dir)?;
    File::open(history)?.sync_all()?;
    File::create_new(dir.join(DATADIR_LOCK_FILENAME))?.sync_all()?;
    let (guard, anchor, tip) = mount(dir)?;
    if tip.number > anchor.checkpoint.block_number && expected.replay_tip_hash.is_none() {
        expected.check_identity(&guard, &anchor)?;
        drop(guard);
        timed("rewound replay tail", || rewind_staging(dir))?;
        let (guard, anchor, tip) = mount(dir)?;
        expected.check(&guard, &anchor, &tip)?;
        File::open(dir.join(CHAIN_HISTORY_SUBDIR))?.sync_all()?;
    } else {
        expected.check(&guard, &anchor, &tip)?;
        drop(guard);
    }
    // The only full audit, of exactly the bytes that get published.
    verify(
        &dir.join(ETHREXDB_STATE_FILENAME),
        &expected.anchor.checkpoint,
    )?;
    File::open(dir)?.sync_all()?;
    renameat_with(CWD, dir, CWD, destination, RenameFlags::NOREPLACE)?;
    let _ = staging.keep();
    File::open(parent)
        .and_then(|f| f.sync_all())
        .context("destination published, durability unknown")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn trust() -> Trust {
        Trust {
            anchor: anchor(),
            genesis_file: "unused".into(),
            replay_tip_hash: None,
        }
    }

    fn anchor() -> Anchor {
        Anchor {
            chain_id: 1,
            genesis_hash: "genesis".into(),
            checkpoint: Checkpoint {
                block_number: 3,
                block_hash: "block".into(),
                state_root: "root".into(),
            },
        }
    }

    #[test]
    fn sidecars_allow_only_canonical_history_and_managed_files() {
        for name in [
            "chain_history/format.id",
            "chain_history/manifest.bin",
            "chain_history/durable.bin",
            "chain_history/seg-000000.dat",
            "chain_history/idx-1234567.sst",
            "chain_history/wal-000001.log",
            "ethrexdb.code",
            "metadata.json",
            "ethrex_storage_meta.json",
        ] {
            assert!(allowed(name), "{name}");
        }
        for name in [
            "",
            ".",
            "CURRENT",
            "MANIFEST-000001",
            "000123.sst",
            "001234.log",
            "chain_history/../metadata.json",
            "chain_history//manifest.bin",
            "chain_history/manifest.bin.tmp",
            "chain_history/idx-01.sst",
            "chain_history/seg-4294967296.dat",
            "chain_history/wal-0000000.log",
            "node.key",
            "jwt.hex",
            "LOCK",
            "LOG",
            "OPTIONS-000001",
            "ethrexdb.dat",
            "ethrexdb.code.cidx",
            "ethrex_boot_failures.json",
            "../123.sst",
            "MANIFEST-../test",
            "/tmp/123.log",
            ".sst",
            "12a.blob",
        ] {
            assert!(!allowed(name), "{name}");
        }
    }

    #[test]
    fn node_record_must_match_the_database() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join(STORAGE_META_FILENAME);
        check_node_record(tmp.path(), &anchor())?;
        for good in [
            r#"{"backend":"ethrexdb-pure"}"#,
            r#"{"backend":"ethrexdb-pure","data_epoch":null}"#,
            r#"{"backend":"ethrexdb-pure","data_epoch":"e1","sync_mode":"full","chain_id":1,"genesis_hash":"genesis"}"#,
        ] {
            fs::write(&path, good)?;
            check_node_record(tmp.path(), &anchor())?;
        }
        for bad in [
            "",
            r#"{"sync_mode":"full"}"#,
            r#"{"backend":"rocksdb"}"#,
            r#"{"backend":"ethrexdb-pure","data_epoch":123}"#,
            r#"{"backend":"ethrexdb-pure","data_epoch":"a","data_epoch":"b"}"#,
            r#"{"backend":"ethrexdb-pure","sync_mode":"l2"}"#,
            r#"{"backend":"ethrexdb-pure","chain_id":2}"#,
            r#"{"backend":"ethrexdb-pure","genesis_hash":"other"}"#,
        ] {
            fs::write(&path, bad)?;
            assert!(check_node_record(tmp.path(), &anchor()).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn copies_of_protected_files_stay_writable() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let (source, target) = (tmp.path().join("source"), tmp.path().join("target"));
        fs::write(&source, b"data")?;
        fs::set_permissions(&source, fs::Permissions::from_mode(0o444))?;
        copy_file(&source, &target)?;
        assert_eq!(fs::read(&target)?, b"data");
        assert_eq!(target.metadata()?.permissions().mode() & 0o777, 0o600);
        assert!(copy_file(&source, &target).is_err());
        Ok(())
    }

    #[test]
    fn reject_sidecar_links_and_output_inside_source() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let src = tmp.path().join("src");
        fs::create_dir(&src)?;
        symlink(&src, tmp.path().join("alias"))?;
        assert!(outside_source(&src, &tmp.path().join("alias/objects")).is_err());
        assert!(!src.join("objects").exists());
        fs::create_dir(src.join(CHAIN_HISTORY_SUBDIR))?;
        symlink("../node.key", src.join("chain_history/seg-000001.dat"))?;
        assert!(sidecars(&src).is_err());
        Ok(())
    }

    #[test]
    fn capture_excludes_history_temps_and_rejects_foreign_entries() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let history = tmp.path().join(CHAIN_HISTORY_SUBDIR);
        fs::create_dir(&history)?;
        for name in [
            "manifest.bin.tmp",
            "durable.bin.tmp",
            "wal-000001.log",
            "idx-000002.sst",
        ] {
            fs::write(history.join(name), b"test")?;
        }
        assert_eq!(
            sidecars(tmp.path())?,
            [
                "chain_history/idx-000002.sst",
                "chain_history/wal-000001.log"
            ]
        );
        fs::write(history.join("node.key"), b"private")?;
        assert!(sidecars(tmp.path()).is_err());
        Ok(())
    }

    #[test]
    fn reject_legacy_directory_before_reading_state() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let target = tmp.path().join("restored");
        let legacy = Bundle {
            version: 2,
            anchor: anchor(),
            state_manifest: "missing".into(),
            files: vec![],
            packing: None,
            code_version: 1,
        };
        let id = publish(tmp.path(), &serde_json::to_vec(&legacy)?)?;
        let error = restore_dir(tmp.path(), &id, &target, &trust()).unwrap_err();
        assert!(error.to_string().contains("version"));
        assert!(!target.exists());
        Ok(())
    }

    #[test]
    fn a_manifest_names_the_version_of_the_bytecode() -> Result<()> {
        let mut bundle = Bundle {
            version: BUNDLE_VERSION,
            anchor: anchor(),
            state_manifest: String::new(),
            files: vec![],
            packing: None,
            code_version: 1,
        };
        let text = |bundle: &Bundle| serde_json::to_string(bundle);
        // As before there were others.
        assert!(!text(&bundle)?.contains("code_version"));
        assert!(serde_json::from_str::<Bundle>(&text(&bundle)?)?.has_known_version());
        for (version, known) in [(2, true), (3, false), (0, false)] {
            bundle.code_version = version;
            let read: Bundle = serde_json::from_str(&text(&bundle)?)?;
            assert_eq!(
                (read.code_version, read.has_known_version()),
                (version, known)
            );
        }

        let tmp = tempfile::tempdir()?;
        assert_eq!(code_version(tmp.path())?, 1);
        let slab = tmp.path().join(ETHREXDB_CODE_FILENAME);
        drop(ethrexdb::CodeSlab::open_or_create_compressed(
            &slab,
            1 << 20,
        )?);
        assert_eq!(code_version(tmp.path())?, 2);
        fs::write(&slab, [9; 64])?;
        assert!(code_version(tmp.path()).is_err());
        Ok(())
    }

    #[test]
    fn failed_staging_leaves_no_destination_or_temp_files() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let target = tmp.path().join("snapshot");
        let result = stage(&target, &trust(), |dir| {
            fs::write(dir.join("CURRENT"), b"partial")?;
            anyhow::bail!("interrupted")
        });
        assert!(result.is_err());
        assert_eq!(fs::read_dir(tmp.path())?.count(), 0);
        fs::create_dir(&target)?;
        assert!(stage(&target, &trust(), |_| panic!("existing destination")).is_err());
        assert!(target.is_dir());
        Ok(())
    }

    #[test]
    fn manifest_validation_precedes_materialization() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let target = tmp.path().join("snapshot");
        for (names, len) in [
            (vec!["../leak"], 0),
            (
                vec!["chain_history/format.id", "chain_history/format.id"],
                0,
            ),
            (vec!["chain_history/idx-000001.sst"], 1),
        ] {
            let bundle = Bundle {
                version: BUNDLE_VERSION,
                anchor: anchor(),
                state_manifest: "missing".into(),
                files: names
                    .into_iter()
                    .map(|name| Sidecar {
                        name: name.into(),
                        bytes: len,
                        chunks: vec![],
                    })
                    .collect(),
                packing: None,
                code_version: 1,
            };
            let id = publish(tmp.path(), &serde_json::to_vec(&bundle)?)?;
            let err = restore_dir(tmp.path(), &id, &target, &trust()).unwrap_err();
            assert!(err.to_string().contains("sidecar"), "{err}");
            assert!(!target.exists());
        }
        Ok(())
    }
}
