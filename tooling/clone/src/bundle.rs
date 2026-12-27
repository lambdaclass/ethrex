//! Offline hybrid EthrexDB bundle. Only the state file is committed by the execution
//! root. The caller must also pin the manifest to authenticate history and configuration.
use super::*;
use ethrex_storage::{
    DATADIR_LOCK_FILENAME, ETHREXDB_CODE_FILENAME, ETHREXDB_STATE_FILENAME,
    ETHREXDB_STORE_SCHEMA_VERSION, STORE_METADATA_FILENAME, Store, StoreConfig,
    configured_external_code_slab_paths, store::read_store_schema_version,
};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::{collections::BTreeSet, fs};

#[derive(Args, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Anchor {
    #[arg(long)]
    chain_id: u64,
    #[arg(long)]
    genesis_hash: String,
    #[command(flatten)]
    checkpoint: Checkpoint,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    version: u8,
    anchor: Anchor,
    state_manifest: String,
    files: Vec<Sidecar>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sidecar {
    name: String,
    bytes: u64,
    chunks: Vec<String>,
}

fn numbered(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())
}

// Never archive the whole directory. In particular, node keys, JWTs, options,
// diagnostics, volatile cache indexes and lock contents must stay on the source.
fn allowed(name: &str) -> bool {
    matches!(
        name,
        "CURRENT" | "IDENTITY" | STORE_METADATA_FILENAME | ETHREXDB_CODE_FILENAME
    ) || name.strip_prefix("MANIFEST-").is_some_and(numbered)
        || [".sst", ".log", ".blob"]
            .iter()
            .any(|ext| name.strip_suffix(ext).is_some_and(numbered))
}

fn check_layout(dir: &Path) -> Result<()> {
    for name in [
        "chain_history",
        ".ethrex_transition_in_progress",
        "ethrexdb.pivot_manifest",
        "ethrexdb.dat.prev",
    ] {
        ensure!(
            !dir.join(name).try_exists()?,
            "unsupported or unfinished storage layout: {name}"
        );
    }
    for name in [
        "CURRENT",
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
        if entry.file_name().to_str().is_some_and(allowed) {
            ensure!(
                entry.file_type()?.is_file(),
                "invalid database sidecar {:?}",
                entry.file_name()
            );
        }
    }
    let current = dir.join("CURRENT");
    ensure!(current.metadata()?.len() <= 128, "oversized CURRENT");
    let text = fs::read_to_string(current)?;
    let active = text.strip_suffix('\n').context("invalid CURRENT")?;
    ensure!(
        active.strip_prefix("MANIFEST-").is_some_and(numbered) && dir.join(active).is_file(),
        "invalid active RocksDB manifest"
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

// Keep this guard alive throughout capture. Strict mount takes the same shared
// datadir lock as the RPC replica and checks canonical history against the DB.
fn mount(dir: &Path) -> Result<(Store, Anchor)> {
    check_layout(dir)?;
    let (store, backend) =
        Store::open_read_only_strict_with_config(dir, StoreConfig::default(), None)?;
    ensure!(backend == "ethrexdb", "expected hybrid EthrexDB");
    check_layout(dir)?;
    let header = store.try_get_latest_block_header()?;
    let genesis = store
        .get_canonical_block_hash_sync(0)?
        .context("missing canonical genesis")?;
    let anchor = Anchor {
        chain_id: store.get_chain_config().chain_id,
        genesis_hash: format!("{genesis:#x}"),
        checkpoint: Checkpoint {
            block_number: header.number,
            block_hash: format!("{:#x}", header.hash()),
            state_root: format!("{:#x}", header.state_root),
        },
    };
    let code = dir.join(ETHREXDB_CODE_FILENAME);
    if code.try_exists()? {
        ethrexdb::CodeSlab::open_read_only(&code, 4 * 1024 * 1024)?.scrub_all()?;
    }
    Ok((store, anchor))
}

pub(super) fn verify_dir(dir: &Path, expected: &Anchor) -> Result<()> {
    let (_guard, anchor) = mount(dir)?;
    ensure!(anchor == *expected, "directory checkpoint mismatch");
    verify(&dir.join(ETHREXDB_STATE_FILENAME), &expected.checkpoint)
}

pub(super) fn pack_dir(source: &Path, objects: &Path) -> Result<String> {
    let (_guard, anchor) = mount(source)?;
    fs::create_dir_all(objects)?;
    ensure!(
        !objects.canonicalize()?.starts_with(source.canonicalize()?),
        "keep objects outside the source datadir"
    );
    let state_manifest = pack(&source.join(ETHREXDB_STATE_FILENAME), objects)?;
    let state: Manifest =
        serde_json::from_slice(&read_object(objects, &state_manifest, MAX_MANIFEST)?)?;
    ensure!(
        state.checkpoint == anchor.checkpoint,
        "snapshot and history disagree"
    );
    let mut files = Vec::new();
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !allowed(&name) {
            continue;
        }
        ensure!(entry.file_type()?.is_file(), "invalid sidecar {name}");
        let mut file = File::open(entry.path())?;
        let bytes = file.metadata()?.len();
        let chunks = publish_chunks(objects, &mut file, bytes)?;
        files.push(Sidecar {
            name,
            bytes,
            chunks,
        });
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    let data = serde_json::to_vec(&Bundle {
        version: 2,
        anchor,
        state_manifest,
        files,
    })?;
    ensure!(
        data.len() as u64 <= MAX_MANIFEST,
        "directory manifest too large"
    );
    let dir = File::open(objects)?;
    dir.sync_all()?;
    let id = publish(objects, &data)?;
    dir.sync_all()?;
    Ok(id)
}

pub(super) fn restore_dir(
    objects: &Path,
    id: &str,
    destination: &Path,
    expected: &Anchor,
) -> Result<()> {
    let bundle: Bundle = serde_json::from_slice(&read_object(objects, id, MAX_MANIFEST)?)?;
    ensure!(
        bundle.version == 2 && bundle.anchor == *expected,
        "wrong bundle version or trusted checkpoint"
    );
    let mut names = BTreeSet::new();
    for f in &bundle.files {
        ensure!(
            allowed(&f.name) && names.insert(&f.name),
            "invalid or duplicate sidecar name"
        );
        ensure!(
            f.bytes.div_ceil(CHUNK as u64) == f.chunks.len() as u64,
            "invalid sidecar length"
        );
    }
    ensure!(!destination.try_exists()?, "destination already exists");
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let staging = tempfile::tempdir_in(parent)?;
    let dir = staging.path();
    restore(
        objects,
        &bundle.state_manifest,
        &dir.join(ETHREXDB_STATE_FILENAME),
        &expected.checkpoint,
    )?;
    for f in bundle.files {
        let mut file = File::create_new(dir.join(f.name))?;
        assemble(objects, &mut file, f.bytes, f.chunks)?;
        file.sync_all()?;
    }
    File::create_new(dir.join(DATADIR_LOCK_FILENAME))?.sync_all()?;
    let (guard, anchor) = mount(dir)?;
    ensure!(
        anchor == *expected,
        "restored history disagrees with checkpoint"
    );
    drop(guard);
    File::open(dir)?.sync_all()?;
    renameat_with(CWD, dir, CWD, destination, RenameFlags::NOREPLACE)?;
    let _ = staging.keep();
    File::open(parent)?.sync_all()?;
    Ok(())
}
