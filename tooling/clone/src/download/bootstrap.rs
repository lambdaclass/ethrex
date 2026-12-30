//! Start a fresh node from a signed snapshot, if that is possible and clearly faster than snap
//! sync. Used by `--syncmode auto`. See `docs/l1/architecture/sync_auto.md`.
//!
//! The datadir changes in one step, when everything has been checked. Until then all work happens
//! in the staging directory next to it. Whatever goes wrong, the datadir is as it was and the node
//! can use snap sync.
use super::{
    Download, HttpSource, Node, Ready, Staging, TEMPORARY, Trust, complete, parent, prepare,
    printable,
};
use crate::{bundle, packing::SLOTS_FILENAME};
use anyhow::{Context, Result, anyhow, ensure};
use ethrex_common::types::Genesis;
use ethrex_storage::{
    CHAIN_HISTORY_SUBDIR, DATADIR_LOCK_FILENAME, HISTORY_TAINT_FILENAME,
    is_ethrexdb_artifact_filename, is_pure_rust_history_snapshot_file,
    verification::{VERIFICATION_FILENAME, VERIFICATION_TEMPORARY_FILENAME},
};
use rustix::fs::{AtFlags, CWD, RenameFlags, StatxAttributes, StatxFlags, renameat_with, statx};
use std::{
    fs::{self, DirEntry, File, FileType},
    io::ErrorKind,
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Marks a staging directory as made here, and not by `ethrex clone download` or anyone else.
pub(super) const AUTO: &str = "auto";
const AUTO_TEXT: &str = "Made by ethrex --syncmode auto, version 1. It deletes this directory.\n";
const JOBS: usize = 16;

/// Time to find a snapshot, with all requests to the source and to beacon nodes.
const PREFLIGHT: Duration = Duration::from_secs(10);
/// The probe measures for this long, without the part in which connections speed up.
const PROBE: Duration = Duration::from_secs(4);
const WARM_UP: Duration = Duration::from_secs(1);

// Measured on Mainnet, with a snapshot of 191.2 GB on a machine with 32 threads and NVMe disks.
/// Snap sync before it downloads state.
const SNAP_START_SECONDS: f64 = 91.0;
/// The rest of a snap sync of 1,844 s, by snapshot size. It was limited by a 1 Gbit/s link.
const SNAP_SECONDS_PER_GB: f64 = (1_844.0 - SNAP_START_SECONDS) / 191.2;
/// From the last chunk to a running node, with 128 blocks to replay: 31 s to open the files, 34 s to sync
/// them, and 13 s for the start. The checks go on behind the gate, as they do after a snap sync.
const START_SECONDS_PER_GB: f64 = 78.0 / 191.2;
/// Executing a missing block.
const SECONDS_PER_BLOCK: f64 = 0.064;
const SECONDS_PER_SLOT: f64 = 12.0;
/// A clone has to need at most this part of the time of a snap sync.
const CLEARLY_FASTER: f64 = 0.8;

/// Where snapshots come from, and what is asked of them.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Address that holds index.json and the snapshot objects.
    pub url: String,
    /// The publisher's Ed25519 public key in hexadecimal.
    pub key: String,
    /// Beacon nodes that have to confirm the block. Without any, the publisher's word counts.
    pub beacon_urls: Vec<String>,
    pub max_age_hours: u64,
    /// Expected duration of a snap sync, instead of the built-in estimate.
    pub snap_sync_seconds: Option<u64>,
}

/// The node that starts. Its `datadir` exists, is locked by the caller, and holds no database.
pub struct Fresh<'a> {
    pub datadir: &'a Path,
    pub genesis: &'a Genesis,
    /// The data epoch that a new datadir would get.
    pub data_epoch: Option<String>,
    /// Whether the user's settings ask for that epoch.
    pub epoch_requested: bool,
    /// Held while the datadir is replaced. Whoever keeps it prevents that.
    pub exchange: &'a Mutex<()>,
}

/// What the decision between cloning and snap sync was based on.
#[derive(Clone, Debug, PartialEq)]
pub struct Estimate {
    pub block_number: u64,
    pub age_seconds: u64,
    /// Bytes still to download.
    pub wire_bytes: u64,
    pub bytes_per_second: f64,
    /// Opening, starting and catching up.
    pub work_seconds: f64,
    pub clone_seconds: f64,
    pub snap_sync_seconds: f64,
}

impl Estimate {
    fn new(
        block_number: u64,
        age_seconds: u64,
        (total_bytes, wire_bytes): (u64, u64),
        bytes_per_second: f64,
        snap_sync_seconds: Option<u64>,
    ) -> Self {
        let gigabytes = total_bytes as f64 / 1e9;
        let missed_blocks = age_seconds as f64 / SECONDS_PER_SLOT;
        let work_seconds = gigabytes * START_SECONDS_PER_GB + missed_blocks * SECONDS_PER_BLOCK;
        Self {
            block_number,
            age_seconds,
            wire_bytes,
            bytes_per_second,
            work_seconds,
            // Without a measured speed this is infinite, or undefined if nothing is missing.
            clone_seconds: if wire_bytes == 0 {
                work_seconds
            } else {
                wire_bytes as f64 / bytes_per_second.max(0.0) + work_seconds
            },
            snap_sync_seconds: snap_sync_seconds.map_or(
                SNAP_START_SECONDS + gigabytes * SNAP_SECONDS_PER_GB,
                |seconds| seconds as f64,
            ),
        }
    }

    pub fn clone_is_faster(&self) -> bool {
        self.clone_seconds <= self.snap_sync_seconds * CLEARLY_FASTER
    }

    /// Fetching for longer than this makes the whole slower than a snap sync would have been.
    fn fetch_limit(&self) -> Duration {
        Duration::from_secs_f64((self.snap_sync_seconds - self.work_seconds).max(1.0))
    }
}

#[derive(Debug)]
pub enum Outcome {
    /// The datadir now holds the snapshot. It is another directory than before, with the same lock
    /// file.
    Cloned(serde_json::Value),
    /// The datadir is unchanged, and nothing is left next to it.
    SnapSync(String),
}

/// Clone if everything speaks for it. `starting` hears about the decision before the download.
/// Interrupting the process at any time is safe. The next start continues the download.
pub fn run(
    settings: &Settings,
    fresh: &Fresh<'_>,
    starting: &(dyn Fn(&Estimate) + Sync),
) -> Outcome {
    // The blocking HTTP client cannot be used inside an async runtime.
    let result = std::thread::scope(|scope| {
        let work = scope.spawn(|| in_staging(settings, fresh, starting));
        work.join()
            .unwrap_or_else(|_| Err(anyhow!("the clone crashed")))
    });
    result.unwrap_or_else(|err| Outcome::SnapSync(printable(format!("{err:#}"))))
}

/// Delete what an interrupted clone at startup has left, if there is anything. For starts that will
/// not continue it.
pub fn clean_up(datadir: &Path) -> Result<bool> {
    let path = Staging::path_for(datadir)?;
    let is_dir = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
    let Some(staging) = is_dir.then(|| open_own(path)).transpose()?.flatten() else {
        return Ok(false);
    };
    delete(&staging, datadir)?;
    Ok(true)
}

/// Open the staging directory of automatic clones, and mark it if it is new. Nothing if it is someone
/// else's, and then nothing in it changes.
fn open_own(path: PathBuf) -> Result<Option<Staging>> {
    let is_marked = || fs::symlink_metadata(path.join(AUTO)).is_ok();
    let is_dir = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
    if is_dir && !is_marked() && !is_bare(&path)? {
        return Ok(None);
    }
    let staging = Staging::open(path.clone())?;
    // Someone else's download may have held the lock until now, and have got further.
    if !is_marked() {
        if !is_bare(&path)? {
            return Ok(None);
        }
        staging.write(AUTO, AUTO_TEXT)?;
    }
    Ok(Some(staging))
}

/// Whether a staging directory holds nothing but its lock: it is new, or its deletion was interrupted at the
/// very end. An interruption while the mark was written has left a temporary file with a part of it,
/// and the lock from before. To be asked before [`Staging::open`] too, as that makes a lock.
fn is_bare(staging: &Path) -> Result<bool> {
    let has_lock = fs::symlink_metadata(staging.join("lock")).is_ok();
    for (path, name, kind) in entries(staging)? {
        let is_part_of_mark = || -> Result<bool> {
            Ok(has_lock
                && is_temporary(&name)
                && fs::symlink_metadata(&path)?.len() <= AUTO_TEXT.len() as u64
                && AUTO_TEXT.as_bytes().starts_with(&fs::read(&path)?))
        };
        if !kind.is_file() || name != "lock" && !is_part_of_mark()? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether [`Staging::write`] can have given a file this name. `tempfile` adds six letters or digits.
fn is_temporary(name: &str) -> bool {
    name.strip_prefix(TEMPORARY)
        .is_some_and(|end| end.len() == 6 && end.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Delete a staging directory, but nothing that someone else has put there.
fn delete(staging: &Staging, datadir: &Path) -> Result<()> {
    remove_all(contents(staging, datadir)?)?;
    Ok(fs::remove_dir(&staging.path)?)
}

/// Delete an archive on the same terms.
pub(super) fn delete_archive(archive: &Path) -> Result<()> {
    remove_all(archive_contents(archive, &|_, _, _| Ok(false))?)?;
    Ok(fs::remove_dir(archive)?)
}

fn remove_all(paths: Vec<PathBuf>) -> Result<()> {
    for path in paths {
        if fs::symlink_metadata(&path)?.is_dir() {
            fs::remove_dir(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// All that is in a locked staging directory: directories after what they hold, and the mark and the
/// lock last. Fails if anything in it was not made here.
fn contents(staging: &Staging, datadir: &Path) -> Result<Vec<PathBuf>> {
    let mark = staging.join(AUTO);
    ensure!(
        fs::symlink_metadata(&mark).is_ok_and(|meta| meta.is_file())
            && staging.read(AUTO)?.as_deref() == Some(AUTO_TEXT),
        foreign(&staging.path)
    );
    let mut found = Vec::new();
    for (path, name, kind) in entries(&staging.path)? {
        match name.as_str() {
            AUTO | "lock" => continue,
            "manifest" | "rejected" | "publishing" | SLOTS_FILENAME if kind.is_file() => {}
            name if is_temporary(name) && kind.is_file() => {}
            "exchange-1" | "exchange-2" if kind.is_dir() => {
                if let Some((path, ..)) = entries(&path)?.first() {
                    return Err(foreign(path));
                }
            }
            "archive" if kind.is_dir() => {
                // After the exchange, this is the former datadir. Its files were copied.
                found.extend(archive_contents(&path, &|path, name, kind| {
                    Ok(kind.is_socket() || is_same(path, &datadir.join(name))?)
                })?);
            }
            _ => return Err(foreign(&path)),
        }
        found.push(path);
    }
    found.extend([mark, staging.join("lock")]);
    Ok(found)
}

pub(super) fn foreign(path: &Path) -> anyhow::Error {
    let path = path.display();
    anyhow!("{path} is in the way, and --syncmode auto did not make it")
}

/// All that is in an archive directory, with the same rules. `known` can accept more files.
fn archive_contents(
    archive: &Path,
    known: &dyn Fn(&Path, &str, FileType) -> Result<bool>,
) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for (path, name, kind) in entries(archive)? {
        if name == CHAIN_HISTORY_SUBDIR && kind.is_dir() {
            for (path, name, kind) in entries(&path)? {
                ensure!(kind.is_file() && is_history(&name), foreign(&path));
                found.push(path);
            }
        } else {
            ensure!(
                kind.is_file() && is_database(&name) || known(&path, &name, kind)?,
                foreign(&path)
            );
        }
        found.push(path);
    }
    Ok(found)
}

/// Fail if there is anything but a snapshot and what the database adds to it.
pub(super) fn check_contents(archive: &Path) -> Result<()> {
    archive_contents(archive, &|_, _, _| Ok(false)).map(drop)
}

fn entries(dir: &Path) -> Result<Vec<(PathBuf, String, FileType)>> {
    let entry = |entry: std::io::Result<DirEntry>| {
        let entry = entry?;
        // No name used here changes by this.
        let name = entry.file_name().to_string_lossy().into_owned();
        Ok((entry.path(), name, entry.file_type()?))
    };
    fs::read_dir(dir)?.map(entry).collect()
}

/// Files directly in the datadir that hold a snapshot, or that opening the database makes.
fn is_database(name: &str) -> bool {
    matches!(
        name,
        DATADIR_LOCK_FILENAME | VERIFICATION_FILENAME | VERIFICATION_TEMPORARY_FILENAME
    ) || bundle::allowed(name)
        || is_ethrexdb_artifact_filename(name)
}

fn is_history(name: &str) -> bool {
    is_pure_rust_history_snapshot_file(name)
        || matches!(
            name,
            "manifest.bin.tmp" | "durable.bin.tmp" | HISTORY_TAINT_FILENAME
        )
}

/// Whether both are plain files with the same contents.
fn is_same(one: &Path, two: &Path) -> Result<bool> {
    let size = |path| fs::symlink_metadata(path).map(|meta| meta.is_file().then_some(meta.len()));
    match (size(one)?, size(two)) {
        (Some(one_size), Ok(Some(two_size))) if one_size == two_size => {
            Ok(fs::read(one)? == fs::read(two)?)
        }
        _ => Ok(false),
    }
}

fn in_staging(
    settings: &Settings,
    fresh: &Fresh<'_>,
    starting: &(dyn Fn(&Estimate) + Sync),
) -> Result<Outcome> {
    let path = Staging::path_for(fresh.datadir)?;
    let staging = open_own(path.clone())?.ok_or_else(|| foreign(&path))?;
    // A process that ended just before the exchange has put the files of the datadir there.
    let archive = staging.join("archive");
    remove_all(
        contents(&staging, fresh.datadir)?
            .into_iter()
            .filter(|path| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                path.parent() == Some(&archive)
                    && name != CHAIN_HISTORY_SUBDIR
                    && (name == DATADIR_LOCK_FILENAME || !is_database(&name))
            })
            .collect(),
    )?;
    let result = attempt(settings, fresh, starting, &staging);
    // Snap sync needs the space, and the old datadir is in there after a success.
    if let Err(err) = delete(&staging, fresh.datadir) {
        eprintln!(
            "clone: could not delete {}: {err:#}",
            staging.path.display()
        );
    }
    result
}

fn attempt(
    settings: &Settings,
    fresh: &Fresh<'_>,
    starting: &(dyn Fn(&Estimate) + Sync),
    staging: &Staging,
) -> Result<Outcome> {
    check_replaceable(fresh.datadir, staging)?;
    let args = Download {
        source: settings.url.clone(),
        destination: fresh.datadir.to_owned(),
        network: String::new(),
        beacon_urls: settings.beacon_urls.clone(),
        block_hash: None,
        allow_insecure_beacon: false,
        trusted_key: Some(settings.key.parse().map_err(anyhow::Error::msg)?),
        deep_verify: false,
        manifest: None,
        require_history_from: None,
        max_age_days: 0,
        max_age_hours: Some(settings.max_age_hours.max(1)),
        max_size_gb: 1_024,
        jobs: JOBS,
        discard_partial: false,
    };
    let until = Instant::now() + PREFLIGHT;
    let mut trust = if settings.beacon_urls.is_empty() {
        Trust::Publisher
    } else {
        Trust::new(&args)?
    };
    if let Trust::Beacon(nodes) = &mut trust {
        for node in nodes {
            node.set_deadline(until);
        }
    }
    let source = HttpSource::new(&settings.url)?;
    let node = Node {
        genesis: fresh.genesis,
        data_epoch: fresh.data_epoch.clone(),
        requested_epoch: fresh.data_epoch.clone().filter(|_| fresh.epoch_requested),
    };
    let quick = source.until(until);
    let mut ready = prepare(&args, &trust, &quick, &node, staging);
    if ready.is_err() && staging.read("manifest")?.is_some() {
        // The unfinished snapshot may be too old by now. Start over with the newest.
        staging.discard()?;
        ready = prepare(&args, &trust, &quick, &node, staging);
    }
    let ready = ready.context("no usable snapshot")?;

    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let estimate = Estimate::new(
        ready.chosen.header.number,
        now.saturating_sub(ready.chosen.header.timestamp),
        (
            ready.contents.files.iter().map(|file| file.bytes).sum(),
            ready.wire_bytes,
        ),
        measure_speed(&source, &ready),
        settings.snap_sync_seconds,
    );
    if !estimate.clone_is_faster() {
        return Ok(Outcome::SnapSync(format!(
            "cloning is not clearly faster: {estimate:?}"
        )));
    }
    starting(&estimate);
    let limit = estimate.fetch_limit();
    let source = source.until(Instant::now() + limit);
    let limit = Some(limit);
    let publish = |build: &Path, datadir: &Path| {
        let _turn = fresh.exchange.lock().unwrap_or_else(|err| err.into_inner());
        replace(build, datadir)
    };
    complete(
        &args, &source, &node, staging, &ready, limit, &publish, true,
    )
    .map(Outcome::Cloned)
}

/// Bytes per second that the source delivers to as many connections as the download uses.
fn measure_speed(source: &HttpSource, ready: &Ready) -> f64 {
    let ids = ready.contents.objects();
    // Spread over the snapshot, so that a cache in front of the source helps no more than usual.
    let ids: Vec<_> = ids.iter().step_by((ids.len() / 251).max(1)).collect();
    let next = AtomicUsize::new(0);
    // Bytes, and the time of the last ones.
    let arrivals = Mutex::new((0u64, Duration::ZERO));
    let read = || *arrivals.lock().unwrap_or_else(|err| err.into_inner());
    let start = Instant::now();
    let until = start + PROBE;
    let source = source.until(until);
    let arrived = |bytes| {
        let mut arrivals = arrivals.lock().unwrap_or_else(|err| err.into_inner());
        *arrivals = (arrivals.0 + bytes, start.elapsed());
    };
    let warm = std::thread::scope(|scope| {
        for _ in 0..JOBS {
            scope.spawn(|| {
                while Instant::now() < until {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(id) = ids.get(index) else { break };
                    if let Err(err) = source.probe(id, &arrived) {
                        eprintln!("clone: probe: {}", printable(err));
                        break;
                    }
                }
            });
        }
        std::thread::sleep(WARM_UP);
        read().0
    });
    let (total, last) = read();
    // A small snapshot has arrived before the period is over.
    let all_asked = next.load(Ordering::Relaxed) > ids.len();
    let end = if all_asked { last } else { PROBE };
    speed(total, warm, end)
}

fn speed(total: u64, warm: u64, end: Duration) -> f64 {
    let (bytes, time) = if end >= WARM_UP * 2 {
        (total - warm, end - WARM_UP)
    } else {
        (total, end)
    };
    bytes as f64 / time.as_secs_f64().max(1e-3)
}

/// Fail before the download rather than after it if the datadir cannot be replaced.
fn check_replaceable(datadir: &Path, staging: &Staging) -> Result<()> {
    let stat = statx(
        CWD,
        datadir,
        AtFlags::SYMLINK_NOFOLLOW,
        StatxFlags::BASIC_STATS,
    )?;
    ensure!(
        !stat.stx_attributes.contains(StatxAttributes::MOUNT_ROOT),
        "{} is a mount point",
        datadir.display()
    );
    for entry in fs::read_dir(datadir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        ensure!(
            kind.is_file() || kind.is_socket(),
            "{} is in the way",
            entry.path().display()
        );
    }
    let (one, two) = (staging.join("exchange-1"), staging.join("exchange-2"));
    for dir in [&one, &two] {
        fs::create_dir_all(dir)?;
    }
    renameat_with(CWD, &one, CWD, &two, RenameFlags::EXCHANGE)
        .context("the file system cannot exchange directories")?;
    for dir in [&one, &two] {
        fs::remove_dir(dir)?;
    }
    Ok(())
}

/// Put `build` in the place of a datadir without a database, and that one where `build` was. The
/// node's key and other small files are copied first, and sockets, which are open, follow.
fn replace(build: &Path, datadir: &Path) -> Result<()> {
    let mut sockets: Vec<PathBuf> = Vec::new();
    for entry in fs::read_dir(datadir)? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_socket() {
            sockets.push(name.into());
        } else if name != DATADIR_LOCK_FILENAME {
            let (from, to) = (entry.path(), build.join(&name));
            // Complete or not there at all, so that an interrupted start leaves nothing unknown.
            let mut copy = tempfile::Builder::new()
                .prefix(TEMPORARY)
                .tempfile_in(parent(build))?;
            std::io::copy(&mut File::open(&from)?, &mut copy)?;
            copy.as_file()
                .set_permissions(entry.metadata()?.permissions())?;
            copy.as_file().sync_all()?;
            if let Err(err) = copy.persist_noclobber(&to) {
                // An interrupted start may have copied it already.
                ensure!(is_same(&from, &to)?, "keep {}: {err}", from.display());
                fs::set_permissions(&to, entry.metadata()?.permissions())?;
            }
        }
    }
    // The caller keeps its lock, and so does everyone who has the file open: it stays the same file.
    fs::remove_file(build.join(DATADIR_LOCK_FILENAME))?;
    fs::hard_link(
        datadir.join(DATADIR_LOCK_FILENAME),
        build.join(DATADIR_LOCK_FILENAME),
    )?;
    File::open(build)?.sync_all()?;
    renameat_with(CWD, build, CWD, datadir, RenameFlags::EXCHANGE)
        .context("publish the datadir")?;
    for name in sockets {
        match fs::rename(build.join(&name), datadir.join(&name)) {
            Err(err) if err.kind() != ErrorKind::NotFound => {
                eprintln!("clone: could not keep the socket {}: {err}", name.display());
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;

    const HOUR: u64 = 3_600;
    const MAINNET: u64 = 191_200_000_000;

    fn mainnet(age: u64, missing: u64, speed: f64) -> Estimate {
        Estimate::new(1, age, (MAINNET, missing), speed, None)
    }

    #[test]
    fn an_interrupted_first_write_is_not_in_the_way() {
        let dir = tempfile::tempdir().unwrap();
        let datadir = dir.path().join("node");
        let path = Staging::path_for(&datadir).unwrap();
        let temporary = path.join(format!("{TEMPORARY}aB3xYz"));
        for part in ["", &AUTO_TEXT[..9], AUTO_TEXT] {
            drop(Staging::open(path.clone()).unwrap());
            fs::write(&temporary, part).unwrap();
            assert!(clean_up(&datadir).unwrap());
            assert!(!path.exists() && !clean_up(&datadir).unwrap());
        }
        // Without a lock it is not from here, as that comes first.
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        fs::write(&temporary, &AUTO_TEXT[..4]).unwrap();
        // Neither a clone nor the cleaning up of a later start changes that.
        assert!(open_own(path.clone()).unwrap().is_none());
        assert!(!clean_up(&datadir).unwrap());
        assert!(temporary.exists() && !path.join("lock").exists());
        fs::remove_dir_all(&path).unwrap();
        // Anything else there may be someone's, such as the first file of a download by hand.
        drop(Staging::open(path.clone()).unwrap());
        let notes = path.join(format!("{TEMPORARY}notes.txt"));
        for (name, text) in [(&temporary, "{"), (&notes, ""), (&path.join("notes"), "")] {
            fs::write(name, text).unwrap();
            assert!(!is_bare(&path).unwrap() && !clean_up(&datadir).unwrap());
            assert_eq!(fs::read_dir(&path).unwrap().count(), 2);
            fs::remove_file(name).unwrap();
        }
    }

    #[test]
    fn a_clone_has_to_be_clearly_faster() {
        // 1 Gbit/s, where both take about half an hour, and 10 Gbit/s. Not compressed.
        let slow = mainnet(HOUR, MAINNET, 121e6);
        assert!((1_670.0..1_685.0).contains(&slow.clone_seconds), "{slow:?}");
        assert!((1_840.0..1_850.0).contains(&slow.snap_sync_seconds));
        assert!(!slow.clone_is_faster());
        let fast = mainnet(HOUR, MAINNET, 1_210e6);
        assert!((250.0..260.0).contains(&fast.clone_seconds), "{fast:?}");
        assert!(fast.clone_is_faster());
        // Most of it is here already.
        assert!(mainnet(HOUR, MAINNET / 4, 121e6).clone_is_faster());
        // Every missed block costs time.
        let (new, old) = (mainnet(0, 0, 1.0), mainnet(24 * HOUR, 0, 1.0));
        assert_eq!(
            new.clone_seconds + 7_200.0 * SECONDS_PER_BLOCK,
            old.clone_seconds
        );
        // A source that sends nothing.
        for speed in [0.0, -1.0] {
            assert!(!mainnet(HOUR, MAINNET, speed).clone_is_faster());
        }
        assert!(mainnet(HOUR, 0, 0.0).clone_is_faster());
        // The operator knows better.
        let known = |seconds| Estimate::new(1, HOUR, (MAINNET, MAINNET), 1_210e6, Some(seconds));
        assert!(!known(300).clone_is_faster());
        assert!(known(400).clone_is_faster());
        // Compressed, over 1 Gbit/s.
        let packed = Estimate::new(1, 0, (MAINNET, 107_730_000_000), 121e6, None);
        assert!((960.0..975.0).contains(&packed.clone_seconds), "{packed:?}");
        assert!(packed.clone_is_faster());
    }

    #[test]
    fn the_first_second_only_counts_if_there_is_little_more() {
        let seconds = Duration::from_secs;
        assert_eq!(speed(700, 100, seconds(4)), 200.0);
        assert_eq!(speed(700, 100, seconds(1)), 700.0);
        assert_eq!(speed(700, 700, Duration::from_millis(500)), 1_400.0);
        assert_eq!(speed(0, 0, Duration::ZERO), 0.0);
        // It stopped after a good start.
        assert_eq!(speed(700, 700, seconds(4)), 0.0);
    }

    #[test]
    fn fetching_ends_when_snap_sync_would_have_won() {
        let fast = mainnet(HOUR, MAINNET, 1_210e6);
        let limit = fast.fetch_limit().as_secs_f64();
        assert!((limit + fast.work_seconds - fast.snap_sync_seconds).abs() < 1.0);
        assert!(limit > MAINNET as f64 / fast.bytes_per_second);
        assert_eq!(
            Estimate::new(1, 0, (MAINNET, 0), 1.0, Some(1)).fetch_limit(),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn only_its_own_leftovers_are_deleted() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let datadir = tmp.path().join("node");
        let path = Staging::path_for(&datadir)?;
        assert!(!clean_up(&datadir)?);
        // Killed before the mark was there, or after it was deleted.
        drop(Staging::open(path.clone())?);
        assert!(clean_up(&datadir)? && !path.exists());
        // Someone's file by the name of the lock, without the mark and with it.
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        for text in [None, Some(AUTO_TEXT)] {
            if let Some(text) = text {
                fs::write(path.join(AUTO), text)?;
            }
            fs::write(path.join("lock"), "mine")?;
            let err = clean_up(&datadir).unwrap_err().to_string();
            assert!(err.contains("not the one of a download"), "{err}");
            assert_eq!(fs::read(path.join("lock"))?, b"mine");
        }
        fs::remove_dir_all(&path)?;
        let make = |name: &str, text: &str| -> Result<()> {
            let staging = Staging::open(path.clone())?;
            staging.write(name, text)
        };
        // Whatever is not surely ours stays, with or without a file of that name.
        make("precious", "mine")?;
        assert!(!clean_up(&datadir)?);
        make(AUTO, "mine too")?;
        assert!(clean_up(&datadir).is_err());
        make(AUTO, AUTO_TEXT)?;
        assert!(clean_up(&datadir).is_err());
        assert_eq!(fs::read(path.join("precious"))?, b"mine");
        fs::remove_file(path.join("precious"))?;
        std::os::unix::fs::symlink(tmp.path(), path.join("archive"))?;
        assert!(clean_up(&datadir).is_err());
        fs::remove_file(path.join("archive"))?;
        fs::create_dir_all(path.join("archive/chain_history"))?;
        fs::create_dir(path.join("exchange-1"))?;
        // At any depth, and also if the name looks almost right.
        for name in [
            "archive/important.txt",
            "archive/ethrexdb.dat.backup",
            "archive/chain_history/notes",
            "archive/chain_history/manifest.bin/notes",
            "archive/other/ethrexdb.dat",
            "exchange-1/notes",
            "build/ethrexdb.dat",
            ".tmp-mine",
            ".ethrex-clone-tmp-notes.txt",
        ] {
            let file = path.join(name);
            let made = !parent(&file).exists();
            fs::create_dir_all(parent(&file))?;
            fs::write(&file, "mine")?;
            let err = clean_up(&datadir).unwrap_err().to_string();
            assert!(err.contains("did not make it"), "{err}");
            assert_eq!(fs::read(&file)?, b"mine");
            assert!(path.join(AUTO).exists());
            fs::remove_file(&file)?;
            if made {
                fs::remove_dir(parent(&file))?;
            }
        }
        for name in [
            "manifest",
            ".ethrex-clone-tmp-123456",
            "archive/ethrexdb.dat",
            "archive/ethrexdb.code",
            "archive/metadata.json",
            "archive/verification.json",
            "archive/verification.json.tmp",
            "archive/chain_history/manifest.bin",
            "archive/chain_history/seg-000000.dat",
        ] {
            fs::write(path.join(name), "")?;
        }
        // The former datadir after the exchange. What it holds is not lost.
        fs::create_dir(&datadir)?;
        fs::write(path.join("archive/node.key"), "old")?;
        assert!(clean_up(&datadir).is_err());
        fs::write(datadir.join("node.key"), "new")?;
        assert!(clean_up(&datadir).is_err());
        fs::write(datadir.join("node.key"), "old")?;
        assert!(clean_up(&datadir)?);
        assert!(!path.exists());
        assert_eq!(fs::read(datadir.join("node.key"))?, b"old");
        Ok(())
    }

    #[test]
    fn a_pipe_in_the_place_of_the_lock_does_not_block() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let datadir = tmp.path().join("node");
        let path = Staging::path_for(&datadir)?;
        drop(Staging::open(path.clone())?);
        fs::write(path.join(AUTO), "mine")?;
        fs::remove_file(path.join("lock"))?;
        // Not with a command: until it runs, a new process holds the locks of the other tests.
        rustix::fs::mknodat(
            rustix::fs::CWD,
            path.join("lock"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )?;
        assert!(clean_up(&datadir).is_err());
        // Also with someone at the other end.
        let _reader = File::options()
            .read(true)
            .write(true)
            .open(path.join("lock"))?;
        let err = clean_up(&datadir).unwrap_err().to_string();
        assert!(err.contains("is not a file"), "{err}");
        Ok(())
    }

    #[test]
    fn a_datadir_is_replaced_with_its_small_files() -> Result<()> {
        use std::os::unix::{
            fs::PermissionsExt,
            net::{UnixListener, UnixStream},
        };
        let tmp = tempfile::tempdir()?;
        let (datadir, build) = (tmp.path().join("node"), tmp.path().join("build"));
        fs::create_dir(&datadir)?;
        fs::create_dir(&build)?;
        fs::write(build.join("ethrexdb.dat"), "new")?;
        fs::write(build.join(DATADIR_LOCK_FILENAME), "new")?;
        fs::write(datadir.join(DATADIR_LOCK_FILENAME), "old")?;
        let lock = File::open(datadir.join(DATADIR_LOCK_FILENAME))?;
        lock.lock()?;
        fs::write(datadir.join("node.key"), "secret")?;
        fs::set_permissions(datadir.join("node.key"), fs::Permissions::from_mode(0o600))?;
        let _listener = UnixListener::bind(datadir.join("node.sock"))?;
        // An earlier start came this far.
        fs::write(build.join("node.key"), "secret")?;
        replace(&build, &datadir)?;
        assert_eq!(fs::read(datadir.join("ethrexdb.dat"))?, b"new");
        // Still locked.
        assert_eq!(fs::read(datadir.join(DATADIR_LOCK_FILENAME))?, b"old");
        let again = File::open(datadir.join(DATADIR_LOCK_FILENAME))?;
        assert!(again.try_lock().is_err());
        assert_eq!(fs::read(datadir.join("node.key"))?, b"secret");
        let mode = fs::metadata(datadir.join("node.key"))?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        UnixStream::connect(datadir.join("node.sock"))?;
        // Never over something of the snapshot.
        let other = tmp.path().join("other");
        fs::create_dir(&other)?;
        fs::write(other.join("ethrexdb.dat"), "old")?;
        assert!(replace(&datadir, &other).is_err());
        assert_eq!(fs::read(other.join("ethrexdb.dat"))?, b"old");
        Ok(())
    }
}
