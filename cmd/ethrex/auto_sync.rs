//! `--syncmode auto`: start a fresh node from a signed snapshot if that is possible and clearly
//! faster, and with snap sync otherwise. See `docs/l1/architecture/sync_auto.md`.
use clap::Args;

pub const DEFAULT_MAX_AGE_HOURS: u64 = 24;

/// Where `--syncmode auto` may take a snapshot from.
#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotOptions {
    /// Address of signed snapshots, as `ethrex clone publish` makes them. A fresh node with
    /// `--syncmode auto` starts from one if that is clearly faster than snap sync. Needs
    /// `--snapshot.key`.
    #[arg(
        id = "snapshot_url",
        long = "snapshot.url",
        help_heading = "Snapshot options",
        value_name = "URL",
        env = "ETHREX_SNAPSHOT_URL"
    )]
    pub url: Option<String>,
    /// Ed25519 public key of the snapshots' publisher, 64 hexadecimal digits. The publisher is
    /// trusted for what the node cannot check itself.
    #[arg(
        id = "snapshot_key",
        long = "snapshot.key",
        help_heading = "Snapshot options",
        value_name = "KEY",
        env = "ETHREX_SNAPSHOT_KEY"
    )]
    pub key: Option<String>,
    /// Synced beacon node that has to confirm the snapshot's block as final. Can be repeated.
    /// Without any, the publisher's signed word counts.
    #[arg(
        id = "snapshot_beacon_urls",
        long = "snapshot.beacon-url",
        help_heading = "Snapshot options",
        value_name = "URL",
        value_delimiter = ',',
        env = "ETHREX_SNAPSHOT_BEACON_URL"
    )]
    pub beacon_urls: Vec<String>,
    /// Oldest snapshot to use, in hours [default: 24].
    #[arg(
        id = "snapshot_max_age_hours", long = "snapshot.max-age", help_heading = "Snapshot options",
        value_name = "HOURS",
        value_parser = clap::value_parser!(u64).range(1..),
        env = "ETHREX_SNAPSHOT_MAX_AGE"
    )]
    pub max_age_hours: Option<u64>,
    /// Seconds that a snap sync takes on this machine and network, if you know it better than the
    /// built-in estimate.
    #[arg(
        id = "snapshot_snap_sync_seconds",
        long = "snapshot.snap-sync-seconds",
        help_heading = "Snapshot options",
        value_name = "SECONDS",
        env = "ETHREX_SNAPSHOT_SNAP_SYNC_SECONDS"
    )]
    pub snap_sync_seconds: Option<u64>,
    /// Never start from a snapshot.
    #[arg(
        id = "snapshot_trustless", long = "trustless", help_heading = "Snapshot options",
        env = "ETHREX_TRUSTLESS",
        num_args = 0..=1,
        default_missing_value = "true"
    )]
    pub trustless: Option<bool>,
}

#[cfg(all(feature = "ethrexdb", target_os = "linux"))]
pub(crate) use linux::bootstrap;

#[cfg(all(feature = "ethrexdb", target_os = "linux"))]
mod linux {
    use super::*;
    use crate::early_start::EarlyStart;
    use crate::{
        cli::Options,
        labs_self_heal::{
            DatadirLock, DatadirTransitionAssessment, TRANSITION_MARKER_FILENAME,
            detect_existing_datadir_state, is_protected_operator_filename,
            requested_data_epoch_from_env_or_config,
        },
    };
    use ethrex_clone::bootstrap::{self, Fresh, Outcome, Settings};
    use ethrex_common::types::{BlockNumber, Genesis};
    use ethrex_p2p::sync::SyncMode;
    use ethrex_storage::{
        DATADIR_LOCK_FILENAME, configured_external_code_slab_paths_without_datadir,
        is_code_slab_disabled,
    };
    use std::{
        os::unix::fs::{FileTypeExt, MetadataExt},
        path::Path,
        sync::{Arc, Mutex},
    };
    use tokio::signal::unix::{SignalKind, signal};
    use tracing::{info, warn};

    /// The trust gate and everything else that can be decided without looking at the disk or the
    /// network. The error says why the node uses snap sync.
    fn settings(opts: &Options) -> Result<Settings, String> {
        let snapshot = &opts.snapshot;
        if snapshot.trustless == Some(true) {
            return Err("--trustless is set".into());
        }
        let given = |value: &Option<String>| {
            let value = value.as_deref().map(str::trim).unwrap_or_default();
            (!value.is_empty()).then(|| value.to_owned())
        };
        let (url, key) = match (given(&snapshot.url), given(&snapshot.key)) {
            (Some(url), Some(key)) => (url, key),
            (None, None) => return Err("no trusted snapshot source is configured".into()),
            (Some(_), None) => return Err("--snapshot.url needs --snapshot.key".into()),
            (None, Some(_)) => return Err("--snapshot.key needs --snapshot.url".into()),
        };
        if opts.skip_genesis_validation {
            return Err("--skip-genesis-validation is set".into());
        }
        let no_slab =
            is_code_slab_disabled(&opts.ethrexdb_config).map_err(|err| err.to_string())?;
        let external = configured_external_code_slab_paths_without_datadir(&opts.ethrexdb_config);
        if no_slab || !external.map_err(|err| err.to_string())?.is_empty() {
            return Err("snapshots need the default storage of bytecode".into());
        }
        Ok(Settings {
            url,
            key,
            beacon_urls: snapshot.beacon_urls.clone(),
            max_age_hours: snapshot.max_age_hours.unwrap_or(DEFAULT_MAX_AGE_HOURS),
            snap_sync_seconds: snapshot.snap_sync_seconds,
        })
    }

    /// Whether there is nothing in the datadir but what an operator puts there, such as the node's
    /// key. Everything else can belong to a database, or to someone.
    fn is_fresh(datadir: &Path) -> eyre::Result<bool> {
        if detect_existing_datadir_state(datadir)? != (None, None, false) {
            return Ok(false);
        }
        for entry in std::fs::read_dir(datadir)? {
            let entry = entry?;
            let name = entry.file_name();
            let expected = name.to_str().is_some_and(|name| {
                name != TRANSITION_MARKER_FILENAME && is_protected_operator_filename(name)
            });
            let kind = entry.file_type()?;
            if !(kind.is_socket() || (kind.is_file() && expected)) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Fill a fresh datadir from a snapshot, if `auto` and everything speaks for it. Returns whether
    /// it may have changed. `assessment` is what the startup would do with it, and `lock` the
    /// lock on it, which stays valid. `prepare` begins with what else the start needs once it is clear that
    /// the snapshot of a block is used. What it made is returned if that worked.
    pub(crate) async fn bootstrap(
        auto: bool,
        opts: &Options,
        datadir: &Path,
        genesis: &Genesis,
        assessment: Option<&DatadirTransitionAssessment>,
        lock: Option<&DatadirLock>,
        prepare: impl AsyncFnOnce(BlockNumber) -> eyre::Result<EarlyStart>,
    ) -> eyre::Result<(bool, Option<EarlyStart>)> {
        // Only a datadir on disk has one.
        let Some(lock) = lock else {
            return Ok((false, None));
        };
        let reason = if !auto || opts.dev {
            None
        } else if assessment != Some(&DatadirTransitionAssessment::Ready) || !is_fresh(datadir)? {
            Some("the datadir holds a database already, or something else".to_owned())
        } else {
            match settings(opts) {
                Ok(settings) => {
                    return clone(settings, opts, datadir, genesis, lock, prepare).await;
                }
                Err(reason) => Some(reason),
            }
        };
        if let Some(reason) = reason {
            info!(decision = "snap sync", %reason, "--syncmode auto");
        }
        match bootstrap::clean_up(datadir) {
            Ok(true) => info!("Deleted what an interrupted snapshot download had left"),
            Ok(false) => {}
            Err(err) => warn!("Could not delete an interrupted snapshot download: {err:#}"),
        }
        Ok((false, None))
    }

    async fn clone(
        settings: Settings,
        opts: &Options,
        datadir: &Path,
        genesis: &Genesis,
        lock: &DatadirLock,
        prepare: impl AsyncFnOnce(BlockNumber) -> eyre::Result<EarlyStart>,
    ) -> eyre::Result<(bool, Option<EarlyStart>)> {
        let policy = crate::labs_self_heal::resolve_l1_storage_policy_with_config(
            datadir,
            false,
            opts.storage_backend
                .map(crate::cli::StorageBackendArg::as_str),
            &SyncMode::Snap,
            false,
            &opts.self_heal_config,
        )?;
        let epoch_requested =
            requested_data_epoch_from_env_or_config(&opts.self_heal_config)?.is_some();
        info!(
            source = %settings.url,
            max_age_hours = settings.max_age_hours,
            beacon_nodes = settings.beacon_urls.len(),
            "--syncmode auto: looking for a snapshot to start from"
        );
        let (send, mut done) = tokio::sync::oneshot::channel();
        // The download begins when the preparations have: these put files into the datadir, which are copied when
        // it is replaced.
        let (decide, mut decided) = tokio::sync::oneshot::channel();
        let decide = Mutex::new(Some(decide));
        let (begun, has_begun) = std::sync::mpsc::channel::<()>();
        let has_begun = Mutex::new(has_begun);
        let (target, genesis) = (datadir.to_owned(), genesis.clone());
        let exchange = Arc::new(Mutex::new(()));
        let turn = exchange.clone();
        // A plain thread, because the runtime waits for its own when the process should end.
        std::thread::Builder::new()
            .name("snapshot".into())
            .spawn(move || {
                let fresh = Fresh {
                    datadir: &target,
                    genesis: &genesis,
                    data_epoch: policy.data_epoch,
                    epoch_requested,
                    exchange: &turn,
                };
                let outcome = bootstrap::run(&settings, &fresh, &|estimate| {
                    info!(
                        decision = "clone",
                        block = estimate.block_number,
                        age_hours = estimate.age_seconds as f64 / 3_600.0,
                        gigabytes = estimate.wire_bytes as f64 / 1e9,
                        megabytes_per_second = estimate.bytes_per_second / 1e6,
                        clone_seconds = estimate.clone_seconds,
                        snap_sync_seconds = estimate.snap_sync_seconds,
                        "--syncmode auto: starting from a snapshot"
                    );
                    let decide = decide.lock().ok().and_then(|mut decide| decide.take());
                    if decide.is_some_and(|decide| decide.send(estimate.block_number).is_ok())
                        && let Ok(has_begun) = has_begun.lock()
                    {
                        // An error says that the other side is done with it.
                        let _ = has_begun.recv();
                    }
                });
                let _ = send.send(outcome);
            })?;
        let mut terminate = signal(SignalKind::terminate())?;
        // The thread runs until the process ends, but our lock on the datadir ends before that. So
        // the datadir must not be replaced any more: this waits for a running exchange and never
        // allows another. The thread then waits, and what it has downloaded stays.
        let stopped = || {
            std::mem::forget(exchange.lock());
            eyre::eyre!("stopped while starting from a snapshot")
        };
        let (mut early, mut waiting) = (None, Some((prepare, begun)));
        let outcome = loop {
            tokio::select! {
                biased;
                // Stopping is safe at any point, and the next start continues.
                _ = terminate.recv() => return Err(stopped()),
                _ = tokio::signal::ctrl_c() => return Err(stopped()),
                base = &mut decided, if waiting.is_some() => {
                    if let (Ok(base), Some((prepare, _begun))) = (base, waiting.take()) {
                        match prepare(base).await {
                            Ok(started) => early = Some(started),
                            Err(err) => warn!("Nothing is prepared during the download: {err:#}"),
                        }
                    }
                }
                outcome = &mut done => break outcome?,
            }
        };
        match outcome {
            Outcome::Cloned(result) => info!(%result, "--syncmode auto: started from a snapshot"),
            Outcome::SnapSync(reason) => {
                warn!(decision = "snap sync", %reason, "--syncmode auto");
                // A snap sync needs the consensus client and the peers itself.
                if let Some(mut early) = early.take() {
                    early.stop_network(datadir).await;
                    early.stop_engine().await;
                }
            }
        }
        if let Some(early) = &mut early {
            early.stop_network(datadir).await;
        }
        // Another directory may be in its place now, also after a late error.
        let (held, there) = (
            lock.lock_file().metadata()?,
            std::fs::metadata(datadir.join(DATADIR_LOCK_FILENAME))?,
        );
        eyre::ensure!(
            (held.dev(), held.ino()) == (there.dev(), there.ino()),
            "the lock of the datadir changed while starting from a snapshot"
        );
        Ok((true, early))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const KEY: &str = "19bf44096984cdfe8541bac167dc3b96c85086aa30b6b6cb0c5c38ad703166e1";

        fn options(change: impl FnOnce(&mut Options)) -> Options {
            let mut opts = Options::default();
            opts.snapshot.url = Some("https://snapshots.example".into());
            opts.snapshot.key = Some(KEY.into());
            change(&mut opts);
            opts
        }

        #[test]
        fn only_a_complete_trusted_source_is_used() {
            let found = settings(&options(|_| {})).unwrap();
            assert_eq!(found.max_age_hours, 24);
            assert_eq!(
                (found.url.as_str(), found.key.as_str()),
                ("https://snapshots.example", KEY)
            );
            for (reason, change) in [
                (
                    "--trustless",
                    (|opts| opts.snapshot.trustless = Some(true)) as fn(&mut Options),
                ),
                ("no trusted snapshot source", |opts| {
                    opts.snapshot = SnapshotOptions::default();
                }),
                ("needs --snapshot.key", |opts| opts.snapshot.key = None),
                ("needs --snapshot.key", |opts| {
                    opts.snapshot.key = Some(" ".into());
                }),
                ("needs --snapshot.url", |opts| opts.snapshot.url = None),
                ("--skip-genesis-validation", |opts| {
                    opts.skip_genesis_validation = true;
                }),
                ("bytecode", |opts| {
                    opts.ethrexdb_config.code_slab = Some(false);
                }),
                ("bytecode", |opts| {
                    opts.ethrexdb_config.code_slab_path = Some("/elsewhere/code".into());
                }),
            ] {
                let found = settings(&options(change)).unwrap_err();
                assert!(found.contains(reason), "{found}");
            }
            assert!(settings(&options(|opts| opts.snapshot.trustless = Some(false))).is_ok());
        }

        #[test]
        fn a_used_datadir_is_not_fresh() {
            let tmp = tempfile::tempdir().unwrap();
            assert!(is_fresh(tmp.path()).unwrap());
            std::fs::write(tmp.path().join("node.key"), "key").unwrap();
            assert!(is_fresh(tmp.path()).unwrap());
            for name in [
                TRANSITION_MARKER_FILENAME,
                "metadata.json",
                "ethrexdb.dat",
                "ethrexdb.dat.lidx",
                "rollup_store.sqlite",
                "LOCK",
                "notes.txt",
            ] {
                let path = tmp.path().join(name);
                std::fs::write(&path, "{}").unwrap();
                assert!(!is_fresh(tmp.path()).unwrap_or(false), "{name}");
                std::fs::remove_file(path).unwrap();
            }
            std::os::unix::fs::symlink("elsewhere", tmp.path().join("nodekey")).unwrap();
            assert!(!is_fresh(tmp.path()).unwrap());
        }
    }
}
