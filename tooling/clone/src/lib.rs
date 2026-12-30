#![forbid(unsafe_code)]

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use ethrexdb::{Config, Database, PAGE_SIZE, PageStore, PosixFileStore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use tempfile::NamedTempFile;

const CHUNK: usize = 8 * 1024 * 1024;
const MAX_MANIFEST: u64 = 16 * 1024 * 1024;

#[derive(Parser)]
#[command(about = "Offline EthrexDB v6 snapshots")]
pub struct CloneCommand {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Publish signed Instant Boot pages from a stopped v6 node.
    #[cfg(all(feature = "datadir", target_os = "linux"))]
    PackInstant {
        source: PathBuf,
        objects: PathBuf,
        #[arg(long)]
        signing_key: PathBuf,
    },
    /// Clone a stopped pure EthrexDB datadir directly, without an intermediate object store.
    #[cfg(all(feature = "datadir", target_os = "linux"))]
    Local {
        source: PathBuf,
        destination: PathBuf,
        #[command(flatten)]
        anchor: bundle::Trust,
    },
    /// Print the durable checkpoint identity, without using it as a trust anchor.
    #[cfg(all(feature = "datadir", target_os = "linux"))]
    Inspect { directory: PathBuf },
    /// Snapshot a stopped pure EthrexDB datadir, including history and managed bytecode.
    #[cfg(all(feature = "datadir", target_os = "linux"))]
    PackDir {
        source: PathBuf,
        objects: PathBuf,
        /// List the snapshot in index.json, which `clone download` reads.
        #[arg(long)]
        index: bool,
        /// How many of the newest snapshots index.json lists.
        #[arg(long, default_value_t = 3, requires = "index")]
        keep: usize,
        /// Sign the snapshot with this Ed25519 key, a private PKCS#8 PEM file, so that clients
        /// that trust the key can use its files directly.
        #[arg(long)]
        signing_key: Option<PathBuf>,
        /// How to store the files. Clients recognize all of them.
        #[arg(long, value_enum, default_value_t)]
        format: packing::Format,
    },
    /// Build a new datadir from a snapshot on an untrusted web or S3 host.
    ///
    /// Only a finalized block hash is trusted, from your own synced beacon node or from
    /// --block-hash. Everything downloaded is checked against it. With --trusted-key the files of
    /// a snapshot signed by that publisher are used as they are, which is faster. Set
    /// ETHREX_CLONE_S3_ACCESS_KEY_ID and ETHREX_CLONE_S3_SECRET_ACCESS_KEY for a private bucket.
    #[cfg(all(feature = "datadir", target_os = "linux"))]
    Download(Box<download::Download>),
    /// Upload the newest packed snapshot to an S3 bucket, list it for clients, and delete objects
    /// that no snapshot has needed for a while.
    ///
    /// Set ETHREX_CLONE_S3_ACCESS_KEY_ID and ETHREX_CLONE_S3_SECRET_ACCESS_KEY to a token that may
    /// read, write, list and delete objects. Never run two publishers for one address.
    #[cfg(all(feature = "datadir", target_os = "linux"))]
    Publish(download::publish::Publish),
    /// Reassemble and verify a complete directory, publishing it without replacement.
    #[cfg(all(feature = "datadir", target_os = "linux"))]
    RestoreDir {
        objects: PathBuf,
        manifest: String,
        destination: PathBuf,
        #[command(flatten)]
        anchor: bundle::Trust,
    },
    /// Check a stopped datadir against a trusted execution checkpoint.
    #[cfg(all(feature = "datadir", target_os = "linux"))]
    VerifyDir {
        directory: PathBuf,
        /// Compare captured file bytes against this pinned directory manifest.
        #[arg(long, requires = "objects")]
        manifest: Option<String>,
        #[arg(long, requires = "manifest")]
        objects: Option<PathBuf>,
        #[command(flatten)]
        anchor: bundle::Trust,
    },
    /// Create a snapshot in a local object directory and print the manifest SHA-256.
    Pack { source: PathBuf, objects: PathBuf },
    /// Restore a pinned manifest to a new file only after verifying the checkpoint.
    Restore {
        objects: PathBuf,
        manifest: String,
        destination: PathBuf,
        #[command(flatten)]
        checkpoint: Checkpoint,
    },
    /// Audit an existing state file against an independently obtained execution header.
    Verify {
        state: PathBuf,
        #[command(flatten)]
        checkpoint: Checkpoint,
    },
}

#[derive(Args, Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    #[arg(long)]
    block_number: u64,
    #[arg(long)]
    block_hash: String,
    #[arg(long)]
    state_root: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    checkpoint: Checkpoint,
    bytes: u64,
    chunks: Vec<String>,
}

/// Report each long phase on stderr. Stdout carries only the machine-readable result.
fn timed<T>(phase: &str, work: impl FnOnce() -> Result<T>) -> Result<T> {
    let start = std::time::Instant::now();
    let result = work()?;
    eprintln!("clone: {phase} in {:.2?}", start.elapsed());
    Ok(result)
}

fn open(path: &Path) -> Result<Database> {
    open_pages(Arc::new(PosixFileStore::open_read_only_shared_lock(path)?))
}

fn open_pages(pages: Arc<dyn PageStore>) -> Result<Database> {
    let db = Database::open_read_only(
        pages,
        Config::default()
            .cache_bytes(16 * 1024 * 1024)
            .async_checkpoint(false),
    )?;
    ensure!(db.is_format_v6(), "expected EthrexDB format v6");
    Ok(db)
}

fn audit(path: &Path) -> Result<Checkpoint> {
    let db = open(path)?;
    // For format v6, which `open` requires, this includes the allocator audit and recomputes
    // the state root and every storage root from the accounts and slots on disk.
    timed("checked state pages and root", || Ok(db.scrub_all_pages()?))?;
    #[cfg(all(feature = "datadir", target_os = "linux"))]
    timed("compared stored hashes", || Ok(audit_hashes(path, &db)?))?;
    #[cfg(not(all(feature = "datadir", target_os = "linux")))]
    eprintln!(
        "clone: this build does not compare the hashes stored next to accounts and slots, `ethrex clone` on Linux does"
    );
    let head = db.durable_head().block;
    Ok(Checkpoint {
        block_number: head.number,
        block_hash: format!("0x{}", hex::encode(head.hash.0)),
        state_root: format!("0x{}", hex::encode(head.state_root.0)),
    })
}

/// Compare the hashes that the database keeps next to accounts and slots. They decide the roots of later
/// blocks, and [`Database::scrub_all_pages`] does not look at them.
#[cfg(all(feature = "datadir", target_os = "linux"))]
fn audit_hashes(
    path: &Path,
    db: &Database,
) -> std::result::Result<(), ethrex_storage::error::StoreError> {
    use ethrex_storage::{api::Placement, error::StoreError, merkle_audit::audit_durable};
    let pages = PosixFileStore::open_read_only(path)
        .map_err(|err| StoreError::Custom(format!("cannot read the state file: {err}")))?;
    audit_durable(db, &pages, Placement::Required).map(drop)
}

fn verify(path: &Path, expected: &Checkpoint) -> Result<()> {
    ensure!(
        audit(path)? == *expected,
        "state does not match trusted checkpoint"
    );
    Ok(())
}

fn digest(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn object(objects: &Path, id: &str) -> Result<PathBuf> {
    ensure!(
        id.len() == 64
            && id
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "expected a lowercase SHA-256 digest"
    );
    Ok(objects.join(id))
}

fn read_object(objects: &Path, id: &str, limit: u64) -> Result<Vec<u8>> {
    let path = object(objects, id)?;
    let meta = path
        .symlink_metadata()
        .with_context(|| format!("missing object {id}"))?;
    ensure!(meta.is_file() && meta.len() <= limit, "invalid object {id}");
    let mut data = Vec::with_capacity(meta.len() as usize);
    File::open(path)?.take(limit + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= limit && digest(&data) == id,
        "corrupt object {id}"
    );
    Ok(data)
}

fn publish(objects: &Path, data: &[u8]) -> Result<String> {
    let id = digest(data);
    let path = object(objects, &id)?;
    if path.try_exists()? {
        read_object(objects, &id, data.len() as u64)?;
    } else {
        let mut tmp = NamedTempFile::new_in(objects)?;
        tmp.write_all(data)?;
        tmp.as_file().sync_all()?;
        if let Err(err) = tmp.persist_noclobber(path) {
            if err.error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(err.into());
            }
            read_object(objects, &id, data.len() as u64)?;
        }
    }
    Ok(id)
}

fn publish_chunks(objects: &Path, file: &mut impl Read, bytes: u64) -> Result<Vec<String>> {
    let mut remaining = bytes;
    let mut chunks = Vec::new();
    let mut buf = vec![0; CHUNK];
    while remaining > 0 {
        let size = remaining.min(CHUNK as u64) as usize;
        file.read_exact(&mut buf[..size])?;
        chunks.push(publish(objects, &buf[..size])?);
        remaining -= size as u64;
    }
    Ok(chunks)
}

/// A temporary directory that only its owner can enter, whatever the umask. A rename keeps
/// the mode.
fn private_dir(parent: &Path, prefix: &str) -> Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt;
    Ok(tempfile::Builder::new()
        .prefix(prefix)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?)
}

/// Create the object directory and make its name durable before an object ID can reach the caller.
fn prepare_objects(objects: &Path) -> Result<()> {
    std::fs::create_dir_all(objects)?;
    sync_path(objects, &mut |dir| File::open(dir)?.sync_all())
}

/// Sync the directories that hold the entries of `path`. An existing directory says nothing about
/// that: an earlier run may have stopped between creating it and syncing its parent.
fn sync_path(path: &Path, sync: &mut dyn FnMut(&Path) -> std::io::Result<()>) -> Result<()> {
    let path = path.canonicalize()?;
    for (depth, parent) in path.ancestors().skip(1).enumerate() {
        match sync(parent) {
            // Directories further up can belong to others. This program did not create those.
            Err(err) if depth > 0 && err.kind() == std::io::ErrorKind::PermissionDenied => break,
            result => result.with_context(|| format!("sync {}", parent.display()))?,
        }
    }
    Ok(())
}

/// A checked private copy of a state file, deleted when dropped.
struct Capture {
    path: PathBuf,
    checkpoint: Checkpoint,
    _staging: tempfile::TempDir,
}

fn capture(source: &Path, objects: &Path) -> Result<Capture> {
    let db = open(source)?;
    prepare_objects(objects)?;
    let staging = private_dir(objects, ".ethrex-clone-pack-")?;
    let snapshot = staging.path().join("state.dat");
    timed("captured state", || Ok(db.snapshot_to_file(&snapshot)?))?;
    drop(db);
    let checkpoint = audit(&snapshot)?;
    ensure!(
        snapshot.metadata()?.len().div_ceil(CHUNK as u64) <= MAX_MANIFEST / 67,
        "snapshot exceeds manifest capacity"
    );
    Ok(Capture {
        path: snapshot,
        checkpoint,
        _staging: staging,
    })
}

fn pack(source: &Path, objects: &Path) -> Result<String> {
    store_state(objects, capture(source, objects)?)
}

/// Publish a captured state file as it is, and delete the capture.
fn store_state(objects: &Path, state: Capture) -> Result<String> {
    let mut file = File::open(&state.path)?;
    let bytes = file.metadata()?.len();
    let chunks = timed("packed state", || publish_chunks(objects, &mut file, bytes))?;
    publish_state_manifest(objects, state.checkpoint, bytes, chunks)
}

fn publish_state_manifest(
    objects: &Path,
    checkpoint: Checkpoint,
    bytes: u64,
    chunks: Vec<String>,
) -> Result<String> {
    let manifest = serde_json::to_vec(&Manifest {
        version: 1,
        checkpoint,
        bytes,
        chunks,
    })?;
    ensure!(manifest.len() as u64 <= MAX_MANIFEST, "manifest too large");
    let dir = File::open(objects)?;
    dir.sync_all()?;
    let id = publish(objects, &manifest)?;
    dir.sync_all()?;
    Ok(id)
}

fn restore(objects: &Path, id: &str, destination: &Path, expected: &Checkpoint) -> Result<()> {
    ensure!(!destination.try_exists()?, "destination already exists");
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut tmp = NamedTempFile::new_in(parent)?;
    let read = |_: usize, id: &str, _: u64, len: usize| read_object(objects, id, len as u64);
    assemble_state(objects, id, tmp.as_file_mut(), expected, read)?;
    verify(tmp.path(), expected)?;
    tmp.persist_noclobber(destination)?;
    File::open(parent)
        .and_then(|f| f.sync_all())
        .context("destination published, durability unknown")?;
    Ok(())
}

/// Write the state file of a manifest. Only the chunk hashes are checked, so the caller still has
/// to audit the result. For `read` see [`assemble`].
fn assemble_state(
    objects: &Path,
    id: &str,
    out: &mut File,
    expected: &Checkpoint,
    read: impl Fn(usize, &str, u64, usize) -> Result<Vec<u8>>,
) -> Result<()> {
    let manifest: Manifest = serde_json::from_slice(&read_object(objects, id, MAX_MANIFEST)?)?;
    ensure!(
        manifest.version == 1 && manifest.checkpoint == *expected,
        "wrong snapshot version or checkpoint"
    );
    ensure!(
        manifest.bytes >= 2 * PAGE_SIZE as u64
            && manifest.bytes.is_multiple_of(PAGE_SIZE as u64)
            && manifest.bytes.div_ceil(CHUNK as u64) == manifest.chunks.len() as u64,
        "invalid snapshot length"
    );
    timed("restored state", || {
        assemble(out, manifest.bytes, &manifest.chunks, read)?;
        Ok(out.sync_all()?)
    })
}

/// Write a file of `bytes` bytes. `read` gets a chunk by its number, hash, offset and length, and
/// checks the hash.
fn assemble(
    out: &mut impl Write,
    bytes: u64,
    chunks: &[String],
    read: impl Fn(usize, &str, u64, usize) -> Result<Vec<u8>>,
) -> Result<()> {
    ensure!(
        bytes.div_ceil(CHUNK as u64) == chunks.len() as u64,
        "invalid chunk count"
    );
    for (index, id) in chunks.iter().enumerate() {
        let offset = index as u64 * CHUNK as u64;
        let len = (bytes - offset).min(CHUNK as u64) as usize;
        let data = read(index, id, offset, len)?;
        ensure!(data.len() == len, "wrong chunk length");
        out.write_all(&data)?;
    }
    Ok(())
}

#[cfg(all(feature = "datadir", target_os = "linux"))]
mod bundle;
#[cfg(all(feature = "datadir", target_os = "linux"))]
mod download;
#[cfg(all(feature = "datadir", target_os = "linux"))]
mod hashes;
#[cfg(all(feature = "datadir", target_os = "linux"))]
pub mod instant;
#[cfg(all(feature = "datadir", target_os = "linux"))]
mod packing;
#[cfg(all(feature = "datadir", target_os = "linux"))]
mod requires;
#[cfg(all(feature = "datadir", target_os = "linux"))]
mod sign;
#[cfg(all(feature = "datadir", target_os = "linux"))]
pub use download::{Host, bootstrap};

/// The caller may be inside an async runtime, where neither the blocking HTTP client nor another
/// runtime can be used.
#[cfg(all(feature = "datadir", target_os = "linux"))]
fn on_own_thread(work: impl FnOnce() -> Result<()> + Send) -> Result<()> {
    std::thread::scope(|scope| {
        scope
            .spawn(work)
            .join()
            .map_err(|_| anyhow::anyhow!("the command crashed"))?
    })
}

impl CloneCommand {
    #[cfg(all(feature = "datadir", target_os = "linux"))]
    pub fn run(self) -> Result<()> {
        self.run_with(Host::default())
    }

    #[cfg(not(all(feature = "datadir", target_os = "linux")))]
    pub fn run(self) -> Result<()> {
        self.execute()
    }

    /// Run with the networks and settings of the surrounding program.
    #[cfg(all(feature = "datadir", target_os = "linux"))]
    pub fn run_with(self, host: Host) -> Result<()> {
        self.execute(host)
    }

    fn execute(
        self,
        #[cfg(all(feature = "datadir", target_os = "linux"))] host: Host,
    ) -> Result<()> {
        match self.command {
            #[cfg(all(feature = "datadir", target_os = "linux"))]
            Command::Local {
                source,
                destination,
                anchor,
            } => bundle::local(&source, &destination, &anchor)?,
            #[cfg(all(feature = "datadir", target_os = "linux"))]
            Command::PackInstant {
                source,
                objects,
                signing_key,
            } => println!("{}", instant::pack(&source, &objects, &signing_key)?),
            #[cfg(all(feature = "datadir", target_os = "linux"))]
            Command::Inspect { directory } => bundle::inspect(&directory)?,
            #[cfg(all(feature = "datadir", target_os = "linux"))]
            Command::PackDir {
                source,
                objects,
                index,
                keep,
                signing_key,
                format,
            } => println!(
                "{}",
                bundle::pack_dir(
                    &source,
                    &objects,
                    index.then_some(keep),
                    signing_key.as_deref(),
                    format,
                )?
            ),
            #[cfg(all(feature = "datadir", target_os = "linux"))]
            Command::Download(args) => on_own_thread(|| download::run(&args, &host))?,
            #[cfg(all(feature = "datadir", target_os = "linux"))]
            Command::Publish(args) => on_own_thread(|| download::publish::run(&args))?,
            #[cfg(all(feature = "datadir", target_os = "linux"))]
            Command::RestoreDir {
                objects,
                manifest,
                destination,
                anchor,
            } => bundle::restore_dir(&objects, &manifest, &destination, &anchor)?,
            #[cfg(all(feature = "datadir", target_os = "linux"))]
            Command::VerifyDir {
                directory,
                anchor,
                objects,
                manifest,
            } => bundle::verify_dir(
                &directory,
                &anchor,
                objects.as_deref().zip(manifest.as_deref()),
            )?,
            Command::Pack { source, objects } => println!("{}", pack(&source, &objects)?),
            Command::Verify { state, checkpoint } => verify(&state, &checkpoint)?,
            Command::Restore {
                objects,
                manifest,
                destination,
                checkpoint,
            } => restore(&objects, &manifest, &destination, &checkpoint)?,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrexdb::{
        AccountHash, AccountState, BlockId, EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH, FlatBlockUpdate,
        H256, SlotHash, U256,
    };
    use std::fs;

    fn fixture(path: &Path) -> Result<Checkpoint> {
        let genesis = BlockId {
            number: 0,
            hash: H256([1; 32]),
            state_root: EMPTY_TRIE_HASH,
        };
        let db = Database::create_v6(
            Arc::new(PosixFileStore::create_new(path)?),
            Config::default()
                .cache_bytes(16 * 1024 * 1024)
                .async_checkpoint(false),
            genesis,
        )?;
        let account = AccountHash(H256([3; 32]));
        let block = db
            .commit_flat_v2(FlatBlockUpdate {
                parent: genesis,
                block_number: 1,
                block_hash: H256([2; 32]),
                accounts: vec![(
                    account,
                    Some(AccountState {
                        nonce: 7,
                        balance: U256::from_u64(123),
                        storage_root: EMPTY_TRIE_HASH,
                        code_hash: EMPTY_KECCAK_HASH,
                    }),
                )],
                storage: vec![(
                    account,
                    vec![(SlotHash(H256([4; 32])), Some(U256::from_u64(42)))],
                )],
                wiped_storages: vec![],
            })?
            .visible
            .block;
        db.checkpoint_through(block.hash)?;
        assert_ne!(block.state_root, EMPTY_TRIE_HASH);
        Ok(Checkpoint {
            block_number: 1,
            block_hash: format!("0x{}", hex::encode(block.hash.0)),
            state_root: format!("0x{}", hex::encode(block.state_root.0)),
        })
    }

    #[test]
    fn staging_is_for_the_owner_only() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir()?;
        let staging = private_dir(tmp.path(), ".staging-")?;
        // The default is 0777 less the umask.
        assert_eq!(
            staging.path().metadata()?.permissions().mode() & 0o777,
            0o700
        );
        Ok(())
    }

    #[test]
    fn existing_object_directories_are_synced_too() -> Result<()> {
        use std::io::{Error, ErrorKind};
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let objects = root.join("a/b/objects");
        // As an interrupted run leaves it: created, but no parent synced.
        std::fs::create_dir_all(&objects)?;
        let mut synced = Vec::new();
        sync_path(&objects, &mut |dir| {
            synced.push(dir.to_owned());
            Ok(())
        })?;
        assert_eq!(
            synced[..3],
            [root.join("a/b"), root.join("a"), root.clone()]
        );
        assert_eq!(synced.last(), Some(&PathBuf::from("/")));

        // A failing sync must not be reported as success, except above what this program made.
        assert!(sync_path(&objects, &mut |_| Err(ErrorKind::PermissionDenied.into())).is_err());
        assert!(
            sync_path(&objects, &mut |dir| match dir == root {
                true => Err(Error::other("disk")),
                false => Ok(()),
            })
            .is_err()
        );
        sync_path(&objects, &mut |dir| match dir == root {
            true => Err(ErrorKind::PermissionDenied.into()),
            false => Ok(()),
        })?;
        prepare_objects(&objects)?;
        prepare_objects(&root.join("new/objects"))
    }

    #[test]
    fn snapshot_round_trip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("source");
        let checkpoint = fixture(&src)?;
        let original = fs::read(&src)?;
        let objects = dir.path().join("objects");
        let id = pack(&src, &objects)?;
        assert_eq!(id, pack(&src, &objects)?);
        assert_eq!(original, fs::read(&src)?);
        let dest = dir.path().join("restored");
        restore(&objects, &id, &dest, &checkpoint)?;
        verify(&dest, &checkpoint)?;
        assert!(restore(&objects, &id, &dest, &checkpoint).is_err());
        verify(&dest, &checkpoint)?;
        Ok(())
    }

    #[test]
    fn reject_corruption_and_forged_checkpoint() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("source");
        let checkpoint = fixture(&src)?;
        let objects = dir.path().join("objects");
        let id = pack(&src, &objects)?;
        let dest = dir.path().join("restored");
        let mut manifest: Manifest = serde_json::from_slice(&fs::read(objects.join(&id))?)?;
        manifest.checkpoint.state_root = format!("0x{}", hex::encode(EMPTY_TRIE_HASH.0));
        let forged = publish(&objects, &serde_json::to_vec(&manifest)?)?;
        assert!(restore(&objects, &forged, &dest, &manifest.checkpoint).is_err());
        assert!(!dest.exists());
        let chunk = objects.join(&manifest.chunks[0]);
        let mut data = fs::read(&chunk)?;
        data[0] ^= 1;
        fs::write(&chunk, data)?;
        assert!(restore(&objects, &id, &dest, &checkpoint).is_err());
        assert!(pack(&src, &objects).is_err());
        fs::remove_file(chunk)?;
        assert!(restore(&objects, &id, &dest, &checkpoint).is_err());
        assert!(!dest.exists());
        Ok(())
    }

    #[test]
    fn reject_invalid_identifiers_and_manifests() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(object(dir.path(), &"../".repeat(22)).is_err());
        let id = publish(dir.path(), b"{}")?;
        fs::write(dir.path().join(&id), b"[]")?;
        assert!(read_object(dir.path(), &id, MAX_MANIFEST).is_err());
        Ok(())
    }
    #[test]
    fn repeated_chunks_and_short_tail() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let bytes = (CHUNK * 2 + PAGE_SIZE) as u64;
        let ids = publish_chunks(dir.path(), &mut std::io::repeat(7), bytes)?;
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0], ids[1]);
        assert_ne!(ids[0], ids[2]);
        assert_eq!(fs::read_dir(dir.path())?.count(), 2);
        assert_eq!(
            read_object(dir.path(), &ids[2], PAGE_SIZE as u64)?,
            vec![7; PAGE_SIZE]
        );
        Ok(())
    }

    #[test]
    fn refuses_locked_source() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("source");
        fixture(&path)?;
        let _writer = PosixFileStore::open(&path)?;
        let objects = dir.path().join("objects");
        assert!(pack(&path, &objects).is_err());
        assert!(!objects.exists());
        Ok(())
    }
}
