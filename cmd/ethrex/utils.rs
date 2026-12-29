use crate::decode;
use bytes::Bytes;
use directories::ProjectDirs;
use ethrex_common::types::{Block, Genesis};
use ethrex_p2p::{
    network::P2PContext,
    peer_table::{PeerTable, PeerTableServerProtocol as _},
    sync::{HistoryChain, SnapVersion, SyncMode},
    types::{Node, NodeRecord, SharedLocalNode},
};
use hex::FromHexError;
use secp256k1::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs::File,
    future::Future,
    io,
    net::{SocketAddr, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

#[derive(Serialize, Deserialize)]
pub struct NodeConfigFile {
    pub known_peers: Vec<Node>,
    pub node_record: NodeRecord,
}

impl NodeConfigFile {
    /// The connected peers and the record `local_node` serves.
    ///
    /// The record is read last, once the peer table has answered: it may still
    /// be updated during that wait, and the next start has to continue the
    /// `seq` peers saw last.
    pub async fn new(peer_table: PeerTable, local_node: &SharedLocalNode) -> Self {
        let connected_peers = peer_table.get_connected_nodes().await.unwrap_or(Vec::new());

        NodeConfigFile {
            known_peers: connected_peers,
            node_record: local_node.load().record.clone(),
        }
    }
}

pub fn read_jwtsecret_file(jwt_secret_path: &str) -> Bytes {
    match File::open(jwt_secret_path) {
        Ok(mut file) => decode::jwtsecret_file(&mut file),
        // Only a missing file is replaced by a fresh secret. Any other error (say, a
        // permissions problem) must not overwrite the secret the consensus client uses.
        Err(err) if err.kind() == io::ErrorKind::NotFound => write_jwtsecret_file(jwt_secret_path),
        Err(err) => panic!("Failed to open JWT secret file {jwt_secret_path}: {err}"),
    }
}

pub fn write_jwtsecret_file(jwt_secret_path: &str) -> Bytes {
    info!("JWT secret not found in the provided path, generating JWT secret");
    let secret = generate_jwt_secret();

    // Ensure the directory exists
    if let Some(parent_dir) = Path::new(jwt_secret_path).parent() {
        std::fs::create_dir_all(parent_dir).expect("Failed to create parent dir");
    }

    // The secret is what authenticates the Engine API, so the file is created
    // readable by its owner only (other local users could otherwise read it and
    // drive the node's fork choice), and never through an existing file or symlink.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(jwt_secret_path)
        .expect("Unable to create JWT secret file");
    io::Write::write_all(&mut file, secret.as_bytes()).expect("Unable to write JWT secret file");
    hex::decode(secret)
        .map(Bytes::from)
        .expect("Failed to decode generated JWT secret")
}

pub fn generate_jwt_secret() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let mut secret = [0u8; 32];
    rng.fill(&mut secret);
    hex::encode(secret)
}

pub fn read_chain_file(chain_rlp_path: &Path) -> anyhow::Result<Vec<Block>> {
    let chain_file = File::open(chain_rlp_path)?;
    decode::chain_file(chain_file)
}

pub fn parse_http_namespace(s: &str) -> eyre::Result<ethrex_rpc::RpcNamespace> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(eyre::eyre!("empty namespace in --http.api"));
    }
    if trimmed.eq_ignore_ascii_case("engine") {
        return Err(eyre::eyre!(
            "`engine` cannot be enabled on --http.api; it is served on the authenticated RPC port"
        ));
    }
    ethrex_rpc::RpcNamespace::from_prefix(&trimmed.to_ascii_lowercase()).ok_or_else(|| {
        eyre::eyre!(
            "unknown RPC namespace {trimmed:?}; expected one of eth, net, web3, debug, admin, txpool, testing"
        )
    })
}

pub fn parse_sync_mode(s: &str) -> eyre::Result<SyncMode> {
    match s {
        "full" => Ok(SyncMode::Full),
        "snap" => Ok(SyncMode::Snap),
        other => Err(eyre::eyre!(
            "Invalid syncmode {other:?} expected either snap or full",
        )),
    }
}

pub fn parse_snap_version(s: &str) -> eyre::Result<SnapVersion> {
    s.parse::<SnapVersion>().map_err(|err| eyre::eyre!(err))
}

pub fn parse_history_chain(s: &str) -> eyre::Result<HistoryChain> {
    match s {
        "off" => Ok(HistoryChain::Off),
        "postmerge" => Ok(HistoryChain::PostMerge),
        "all" => Ok(HistoryChain::All),
        // A bare block number backfills down to that block, for operators who
        // want only a recent slice of history.
        other => other.parse::<u64>().map(HistoryChain::Block).map_err(|_| {
            eyre::eyre!(
                "Invalid history.chain {other:?}, expected one of off, postmerge, all, or a block number",
            )
        }),
    }
}

pub fn parse_socket_addr(addr: &str, port: &str) -> io::Result<SocketAddr> {
    // NOTE: this blocks until hostname can be resolved
    format!("{addr}:{port}")
        .to_socket_addrs()?
        .next()
        .ok_or(io::Error::new(
            io::ErrorKind::NotFound,
            "Failed to parse socket address",
        ))
}

pub fn default_datadir() -> PathBuf {
    let app_name: &'static str = "ethrex";
    let project_dir = ProjectDirs::from("", "", app_name).expect("Couldn't find home directory");
    project_dir.data_local_dir().to_path_buf()
}

/// Ensures that the provided data directory exists and is a directory.
///
/// # Panics
///
/// Panics if the path points to something different than a directory, or
/// if the directory cannot be created.
/// Completes when the process is asked to stop: with Ctrl-C, or with `SIGTERM`, as service managers
/// and containers do.
///
/// `SIGTERM` is taken from the moment this is called, so that one that comes before the future is
/// awaited still counts. Ctrl-C ends the process until then.
pub fn shutdown_signal() -> io::Result<impl Future<Output = ()> + Send + 'static> {
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(unix)]
    let terminated = async move {
        terminate.recv().await;
    };
    #[cfg(not(unix))]
    let terminated = std::future::pending::<()>();
    Ok(async move {
        tokio::select! {
            interrupted = tokio::signal::ctrl_c() => if let Err(error) = interrupted {
                error!("Failed to wait for Ctrl-C: {error}");
            },
            () = terminated => {}
        }
    })
}

/// Cancels `cancel` when the process is asked to stop (see [`shutdown_signal`]), logging `notice`.
/// The task ends with that, or when it is aborted.
pub fn cancel_on_shutdown_signal(
    cancel: &CancellationToken,
    notice: &'static str,
) -> io::Result<tokio::task::JoinHandle<()>> {
    let (cancel, signal) = (cancel.clone(), shutdown_signal()?);
    Ok(tokio::spawn(async move {
        signal.await;
        info!("{notice}");
        cancel.cancel();
    }))
}

pub fn init_datadir(datadir: &Path) {
    if datadir.exists() {
        if !datadir.is_dir() {
            panic!("Datadir {datadir:?} exists but is not a directory");
        }
    } else {
        std::fs::create_dir_all(datadir).expect("Failed to create data directory");
    }
}

/// Stops discovery as part of shutting down, and freezes the record it serves.
///
/// Needed whatever began the shutdown, since on its own discovery only stops on
/// Ctrl-C, and to be called before the node config is stored: a record published
/// after the stored one would leave the next start behind the `seq` peers hold.
/// The freeze rules that out even when discovery does not stop in time, because
/// the message it is still handling can no longer change the record.
pub async fn stop_discovery_at_shutdown(p2p_context: &P2PContext, local_node: &SharedLocalNode) {
    if !p2p_context.stop_discovery(Duration::from_secs(5)).await {
        warn!("Discovery did not stop within its shutdown budget");
    }
    local_node.freeze();
}

pub fn store_node_config_file(config: NodeConfigFile, file_path: PathBuf) {
    let json = match serde_json::to_string(&config) {
        Ok(json) => json,
        Err(e) => {
            error!("Could not store config in file: {e:?}");
            return;
        }
    };

    // The next start continues the ENR `seq` stored here, so a crash while
    // writing must leave the previous file whole rather than truncated.
    if let Err(e) = write_file_atomically(&file_path, json.as_bytes()) {
        error!("Could not store config in file: {e:?}");
    };
}

/// Replaces `path` with `contents` so that a crash at any point leaves either
/// the old file or the new one, never a partial write.
///
/// The bytes go to a new sibling temporary file in the same directory, which is
/// synced to disk and then renamed over `path`; a rename within one
/// filesystem is atomic. The directory is synced last, so the rename itself
/// survives a crash. When the write or the rename fails, the temporary file is
/// removed and `path` is left as it was.
fn write_file_atomically(path: &Path, contents: &[u8]) -> io::Result<()> {
    static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

    let (mut file, temp_path) = create_temp_sibling(path, &TEMP_FILE_COUNTER)?;
    let written = io::Write::write_all(&mut file, contents)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&temp_path, path));
    if let Err(err) = written {
        // Best effort: the failed write is the error worth reporting, and a
        // leftover temporary file never blocks the next write.
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }

    #[cfg(unix)]
    {
        let dir = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Creates a new file next to `path`, named `<file name>.tmp.<pid>.<counter>`,
/// and returns it with its path.
///
/// The file is created exclusively, so an existing file, or whatever an
/// existing symlink points to, is never opened or truncated. A name already
/// taken, such as one left behind by a crashed process that had the same pid,
/// is skipped for the next `counter`.
fn create_temp_sibling(path: &Path, counter: &AtomicU64) -> io::Result<(File, PathBuf)> {
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    loop {
        let mut temp_name = file_name.to_os_string();
        temp_name.push(format!(
            ".tmp.{}.{}",
            std::process::id(),
            counter.fetch_add(1, Ordering::Relaxed)
        ));
        let temp_path = path.with_file_name(temp_name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => return Ok((file, temp_path)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

/// The node config persisted in `datadir`, or `None` when there is none yet.
pub fn read_node_config_file(datadir: &Path) -> Result<Option<NodeConfigFile>, String> {
    parse_node_config(datadir)
}

/// The `seq` of the ENR persisted in `datadir`, or `None` when no node config
/// was stored yet.
///
/// Reads nothing else from the file, so a peer or a record entry this version
/// cannot parse, as in a file another version wrote, does not lose the `seq`.
pub fn read_persisted_enr_seq(datadir: &Path) -> Result<Option<u64>, String> {
    #[derive(Deserialize)]
    struct PersistedConfig {
        node_record: PersistedRecord,
    }
    #[derive(Deserialize)]
    struct PersistedRecord {
        seq: u64,
    }

    let config: Option<PersistedConfig> = parse_node_config(datadir)?;
    Ok(config.map(|config| config.node_record.seq))
}

/// Parses `node_config.json` in `datadir` as a `T`.
///
/// Only a missing file is `None`. A file that is there but cannot be read or
/// parsed is an error, so it is never taken for a first boot.
///
/// The file is read as text because `serde_json` does not check the UTF-8 of
/// the fields `T` leaves out, and a file with invalid bytes is a damaged one.
fn parse_node_config<T: DeserializeOwned>(datadir: &Path) -> Result<Option<T>, String> {
    const NODE_CONFIG_FILENAME: &str = "node_config.json";
    let file_path = datadir.join(NODE_CONFIG_FILENAME);
    let contents = match std::fs::read_to_string(&file_path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("could not read {}: {err}", file_path.display())),
    };
    serde_json::from_str(&contents)
        .map(Some)
        .map_err(|err| format!("invalid node config file {}: {err}", file_path.display()))
}

pub fn parse_private_key(s: &str) -> eyre::Result<SecretKey> {
    Ok(SecretKey::from_slice(&parse_hex(s)?)?)
}

pub fn parse_public_key(s: &str) -> eyre::Result<PublicKey> {
    Ok(PublicKey::from_slice(&parse_hex(s)?)?)
}

pub fn parse_hex(s: &str) -> eyre::Result<Bytes, FromHexError> {
    match s.strip_prefix("0x") {
        Some(s) => hex::decode(s).map(Into::into),
        None => hex::decode(s).map(Into::into),
    }
}

/// The release channel reported in the client version. The published release
/// image sets `ETHREX_CHANNEL=stable` on its config at promotion time; otherwise
/// this falls back to the value baked at build time — the git branch, or the RC
/// suffix (e.g. `rc.1`) for release-tag builds. Promotion only stamps the env on
/// the image config, so the tested binary itself is byte-for-byte unchanged.
pub fn get_channel() -> String {
    std::env::var("ETHREX_CHANNEL")
        .ok()
        .filter(|channel| !channel.is_empty())
        .unwrap_or_else(|| env!("VERGEN_GIT_BRANCH").to_string())
}

/// Returns a detailed client version struct with git info.
pub fn get_client_version() -> ethrex_rpc::ClientVersion {
    ethrex_rpc::ClientVersion::new(
        env!("CARGO_PKG_NAME").to_string(),
        env!("CARGO_PKG_VERSION").to_string(),
        get_channel(),
        env!("VERGEN_GIT_SHA").to_string(),
        env!("VERGEN_RUSTC_HOST_TRIPLE").to_string(),
        env!("VERGEN_RUSTC_SEMVER").to_string(),
    )
}

/// Returns a detailed client version string with git info (for clap attributes).
pub fn get_client_version_string() -> String {
    get_client_version().to_string()
}

/// Returns a minimal client version string without git info.
pub fn get_minimal_client_version() -> String {
    format!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
}

/// Logs a multi-line banner one line at a time so every line carries the log
/// formatter's prefix instead of only the first.
fn log_banner(banner: &str) {
    for line in banner.lines() {
        info!("{line}");
    }
}

pub fn display_chain_initialization(genesis: &Genesis) {
    const BANNER: &str = include_str!("banner.txt");
    info!("");
    log_banner(BANNER);
    let border = "═".repeat(70);

    info!("{border}");
    info!("NETWORK CONFIGURATION");
    info!("{border}");

    for line in genesis.config.display_config().lines() {
        info!("{line}");
    }

    info!("");
    let hash = genesis.get_block().hash();
    info!("Genesis Block Hash: {hash:x}");
    info!("{border}");
}

pub fn is_memory_datadir(datadir: &Path) -> bool {
    datadir.ends_with("memory")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `SIGTERM` SHALL stop what waits for a request to stop, as Ctrl-C does, also when it comes
    /// before the wait, and SHALL not end the process.
    #[cfg(unix)]
    #[tokio::test]
    async fn sigterm_is_a_request_to_stop() {
        let terminate = || {
            let pid = std::process::id().to_string();
            let kill = std::process::Command::new("kill")
                .args(["-TERM", &pid])
                .status();
            assert!(kill.expect("kill").success());
        };
        let soon = std::time::Duration::from_secs(20);

        let cancel = tokio_util::sync::CancellationToken::new();
        let task = super::cancel_on_shutdown_signal(&cancel, "stopping").expect("a handler");
        let signal = super::shutdown_signal().expect("a handler");
        tokio::task::yield_now().await;
        assert!(!cancel.is_cancelled());
        terminate();
        tokio::time::timeout(soon, cancel.cancelled())
            .await
            .expect("cancelled");
        task.await.expect("the task ends");
        tokio::time::timeout(soon, signal)
            .await
            .expect("the signal came before the wait");
    }
    use ethrex_p2p::{
        peer_table::PeerTableServer, types::LocalNode, utils::public_key_from_signing_key,
    };
    use ethrex_storage::{EngineType, Store};
    use std::{future::Future, task::Poll};

    fn test_signer() -> SecretKey {
        SecretKey::from_slice(&[7; 32]).unwrap()
    }

    fn test_node() -> Node {
        Node::new(
            "203.0.113.7".parse().unwrap(),
            30303,
            30303,
            public_key_from_signing_key(&test_signer()),
        )
    }

    fn config_at_seq(seq: u64) -> NodeConfigFile {
        NodeConfigFile {
            known_peers: vec![test_node()],
            node_record: NodeRecord::from_node(&test_node(), seq, &test_signer()).unwrap(),
        }
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn an_absent_node_config_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        for datadir in [dir.path().to_path_buf(), dir.path().join("not-created")] {
            assert!(read_node_config_file(&datadir).unwrap().is_none());
            assert_eq!(read_persisted_enr_seq(&datadir), Ok(None));
        }
    }

    #[test]
    fn a_corrupt_node_config_is_an_error() {
        let whole = serde_json::to_string(&config_at_seq(41)).unwrap();
        let truncated = &whole[..whole.len() - 1];
        for contents in ["", "not json", "{}", truncated] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("node_config.json"), contents).unwrap();

            assert!(
                read_node_config_file(dir.path()).is_err(),
                "{contents:?} must not read as a node config"
            );
            let seq = read_persisted_enr_seq(dir.path());
            assert!(seq.is_err(), "{contents:?} must be an error, got {seq:?}");
        }
    }

    /// The `seq` alone would still parse: the damage is in a field it skips.
    #[test]
    fn invalid_utf8_in_the_known_peers_is_an_error() {
        let mut contents = serde_json::to_vec(&config_at_seq(41)).unwrap();
        let peer = contents
            .windows(8)
            .position(|window| window == b"enode://")
            .unwrap();
        contents[peer] = 0xff;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("node_config.json"), contents).unwrap();

        assert!(read_node_config_file(dir.path()).is_err());
        let seq = read_persisted_enr_seq(dir.path());
        assert!(seq.is_err(), "invalid UTF-8 must be an error, got {seq:?}");
    }

    /// Anything but `NotFound` is an error: a config that cannot be read may
    /// still hold a `seq`.
    #[test]
    fn an_unreadable_node_config_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // Opening or reading a directory as a file fails.
        std::fs::create_dir(dir.path().join("node_config.json")).unwrap();
        // A datadir that is a file fails the lookup itself.
        let file_datadir = dir.path().join("file");
        std::fs::write(&file_datadir, b"").unwrap();

        for datadir in [dir.path(), &file_datadir] {
            assert!(read_node_config_file(datadir).is_err());
            let seq = read_persisted_enr_seq(datadir);
            assert!(seq.is_err(), "{datadir:?} must be an error, got {seq:?}");
        }
    }

    /// Files other versions wrote hold peers and record entries that this one
    /// cannot parse. Their `seq` must be continued all the same.
    #[test]
    fn the_persisted_seq_is_read_from_a_config_this_version_cannot_parse() {
        let whole = serde_json::to_value(config_at_seq(41)).unwrap();

        // An IPv6 address without brackets, as `enode_url` writes it.
        let mut ipv6_peer = whole.clone();
        let public_key = hex::encode(test_node().public_key);
        ipv6_peer["known_peers"] =
            serde_json::json!([format!("enode://{public_key}@2001:db8::1:30303")]);

        // Before v25, `extra_fields` was called `other`; before v10, `pairs`
        // was a list.
        let mut renamed_field = whole.clone();
        let pairs = renamed_field["node_record"]["pairs"]
            .as_object_mut()
            .unwrap();
        let extra_fields = pairs.remove("extra_fields").unwrap();
        pairs.insert("other".to_string(), extra_fields);
        let mut pairs_as_list = whole;
        pairs_as_list["node_record"]["pairs"] = serde_json::json!([[[105, 100], [130, 118, 52]]]);

        for config in [ipv6_peer, renamed_field, pairs_as_list] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("node_config.json"), config.to_string()).unwrap();

            assert!(read_node_config_file(dir.path()).is_err(), "{config}");
            assert_eq!(read_persisted_enr_seq(dir.path()), Ok(Some(41)), "{config}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_temp_file_never_opens_an_existing_file_or_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "victim").unwrap();
        let temp_name =
            |counter: u64| format!("node_config.json.tmp.{}.{counter}", std::process::id());
        std::os::unix::fs::symlink(&victim, dir.path().join(temp_name(0))).unwrap();
        std::fs::write(dir.path().join(temp_name(1)), "leftover").unwrap();
        // A dangling symlink: opening through it would create its target.
        let missing = dir.path().join("missing");
        std::os::unix::fs::symlink(&missing, dir.path().join(temp_name(2))).unwrap();

        let path = dir.path().join("node_config.json");
        let (_, temp_path) = create_temp_sibling(&path, &AtomicU64::new(0)).unwrap();

        assert_eq!(temp_path, dir.path().join(temp_name(3)));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "victim");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(temp_name(1))).unwrap(),
            "leftover"
        );
        assert!(!missing.exists());
    }

    /// A symlink at the predictable `node_config.json.tmp` must not be followed.
    #[cfg(unix)]
    #[test]
    fn storing_the_node_config_leaves_a_symlink_at_a_fixed_temp_path_alone() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "victim").unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join("node_config.json.tmp")).unwrap();

        store_node_config_file(config_at_seq(41), dir.path().join("node_config.json"));

        assert_eq!(read_persisted_enr_seq(dir.path()), Ok(Some(41)));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "victim");
        assert_eq!(
            file_names(dir.path()),
            ["node_config.json", "node_config.json.tmp", "victim"]
        );
    }

    #[test]
    fn a_failed_store_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        // A file cannot be renamed over a directory.
        let path = dir.path().join("node_config.json");
        std::fs::create_dir(&path).unwrap();

        assert!(write_file_atomically(&path, b"contents").is_err());

        assert_eq!(file_names(dir.path()), ["node_config.json"]);
    }

    /// An update discovery makes while shutdown waits for the peer table must
    /// reach the stored config.
    #[tokio::test]
    async fn the_record_is_read_after_the_peer_table_answers() {
        let node = test_node();
        let peer_table = PeerTableServer::spawn(
            node.node_id(),
            10,
            Store::new("", EngineType::InMemory).unwrap(),
        );
        let local_node = SharedLocalNode::new(LocalNode {
            record: NodeRecord::from_node(&node, 41, &test_signer()).unwrap(),
            node,
        });

        let mut config = std::pin::pin!(NodeConfigFile::new(peer_table, &local_node));
        let waiting =
            std::future::poll_fn(|cx| Poll::Ready(config.as_mut().poll(cx).is_pending())).await;
        assert!(waiting, "the peer table cannot have answered yet");
        let edited = local_node
            .edit_record(&test_signer(), |entries| {
                assert!(entries.set_extra(b"eth2", vec![0xab; 16]));
            })
            .unwrap();

        assert_eq!(config.await.node_record, edited.record);
    }
}
