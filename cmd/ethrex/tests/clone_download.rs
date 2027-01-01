//! Download snapshots from a local server, honest and hostile ones, and let a real node catch up
//! from the result.
#![cfg(all(target_os = "linux", feature = "ethrexdb", not(feature = "l2")))]

use bytes::Bytes;
use ethrex::labs_self_heal::{
    BOOT_FAILURES_FILENAME, COMPILED_DATA_EPOCH, read_storage_meta_checked,
};
use ethrex_blockchain::{
    Blockchain,
    fork_choice::apply_fork_choice_with_deep_reorg,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    Address, H256, U256,
    types::{
        Block, BlockBody, Code, EIP1559Transaction, Genesis, GenesisAccount, Receipt, Transaction,
        TxKind,
    },
    utils::keccak,
};
use ethrex_rlp::encode::RLPEncode;
use ethrex_rpc::{
    EngineClient,
    types::{
        fork_choice::{ForkChoiceState, PayloadAttributesV3},
        payload::{ExecutionPayload, PayloadValidationStatus},
    },
};
use ethrex_storage::{
    EngineType, Store, ethrexdb,
    verification::{Check, Method, Verification},
};
use secp256k1::{Message, SECP256K1, SecretKey};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::{FileExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

const CHUNK: usize = 8 * 1024 * 1024;
/// The snapshot's block, the blocks the source holds beyond it, and the tip to catch up to.
const SNAPSHOT: usize = 40;
const TAIL: usize = 43;
const TIP: usize = 300;

fn genesis() -> Genesis {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/genesis/perf-ci.json"
    );
    let mut genesis = Genesis::try_from(Path::new(fixture)).unwrap();
    let account = |code, balance| GenesisAccount {
        code,
        storage: Default::default(),
        balance,
        nonce: 0,
    };
    genesis
        .alloc
        .insert(sender(), account(Bytes::new(), U256::one() << 100));
    // Store the block number at itself: NUMBER DUP1 SSTORE.
    genesis.alloc.insert(
        Address::repeat_byte(0x42),
        account(Bytes::from_static(&[0x43, 0x80, 0x55, 0x00]), U256::zero()),
    );
    genesis
}

/// For a chain whose block `tip` is a minute old.
fn recent_genesis(tip: usize) -> Genesis {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let mut genesis = genesis();
    genesis.timestamp = now.as_secs() - 12 * tip as u64 - 60;
    genesis
}

fn key() -> SecretKey {
    SecretKey::from_slice(&[7; 32]).unwrap()
}

fn sender() -> Address {
    let public = key().public_key(SECP256K1).serialize_uncompressed();
    Address::from_slice(&keccak(&public[1..]).as_bytes()[12..])
}

fn signed(chain_id: u64, nonce: u64, to: TxKind, data: Vec<u8>) -> Transaction {
    let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
        chain_id,
        nonce,
        max_priority_fee_per_gas: U256::from(1_000_000_000u64),
        max_fee_per_gas: U256::from(100_000_000_000u64),
        gas_limit: 200_000,
        to,
        data: data.into(),
        ..Default::default()
    });
    let (payload, _) = tx.signing_payload().unwrap().unwrap();
    let (id, signature) = SECP256K1
        .sign_ecdsa_recoverable(&Message::from_digest(keccak(&payload).0), &key())
        .serialize_compact();
    let Transaction::EIP1559Transaction(inner) = &mut tx else {
        unreachable!()
    };
    inner.signature_r = U256::from_big_endian(&signature[..32]);
    inner.signature_s = U256::from_big_endian(&signature[32..]);
    inner.signature_y_parity = U256::from(i32::from(id) as u64);
    tx
}

/// Runtime code that is unique per block and has a jump destination: `PUSH4 n; JUMPDEST; STOP`.
fn runtime(number: u64) -> Vec<u8> {
    let mut code = vec![0x63];
    code.extend_from_slice(&(number as u32).to_be_bytes());
    code.extend_from_slice(&[0x5b, 0x00]);
    code
}

/// Extend the chain in `store` up to `to`. Each block writes a slot and deploys a contract.
async fn extend(store: &Store, blocks: &mut Vec<Block>, to: usize) {
    let chain = Arc::new(Blockchain::default_with_store(store.clone()));
    let config = store.get_chain_config();
    while blocks.len() < to {
        let parent = match blocks.last() {
            Some(block) => block.header.clone(),
            None => store.get_block_header(0).unwrap().unwrap(),
        };
        let number = parent.number + 1;
        let code = runtime(number);
        let mut init = vec![
            0x60,
            code.len() as u8,
            0x80,
            0x60,
            9,
            0x5f,
            0x39,
            0x5f,
            0xf3,
        ];
        init.extend_from_slice(&code);
        let nonce = 2 * (number - 1);
        let to_contract = TxKind::Call(Address::repeat_byte(0x42));
        let txs = vec![
            signed(config.chain_id, nonce, to_contract, vec![]),
            signed(config.chain_id, nonce + 1, TxKind::Create, init),
        ];
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 12,
            fee_recipient: Address::repeat_byte(1),
            random: H256::zero(),
            withdrawals: Some(vec![]),
            beacon_root: Some(H256::repeat_byte(1)),
            slot_number: None,
            version: 3,
            elasticity_multiplier: 2,
            gas_ceil: parent.gas_limit,
        };
        let payload = create_payload(&args, store, Bytes::new()).unwrap();
        let block = chain
            .build_payload_with_transactions(payload, txs)
            .unwrap()
            .payload;
        chain.add_block(block.clone()).unwrap();
        apply_fork_choice_with_deep_reorg(&chain, block.hash(), H256::zero(), H256::zero())
            .await
            .unwrap();
        blocks.push(block);
    }
}

struct Fixture {
    tmp: tempfile::TempDir,
    genesis: Genesis,
    blocks: Vec<Block>,
}

impl Fixture {
    /// `source` holds a durable snapshot block and a replay tail. `peer` holds the whole chain.
    async fn new(tip: usize) -> Self {
        Self::with_genesis(tip, genesis(), false).await
    }

    /// The last block is a minute old, and `source` knows that its snapshot block is final.
    async fn recent(tip: usize) -> Self {
        Self::with_genesis(tip, recent_genesis(tip), true).await
    }

    async fn with_genesis(tip: usize, genesis: Genesis, finalize: bool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("genesis.json"),
            serde_json::to_vec(&genesis).unwrap(),
        )
        .unwrap();
        let mut blocks = Vec::new();
        for (name, sealed, to) in [("source", SNAPSHOT, TAIL), ("peer/chain-1729", 0, tip)] {
            let dir = tmp.path().join(name);
            let mut store = Store::new(&dir, EngineType::EthrexDbPureRust).unwrap();
            store.add_initial_state(genesis.clone()).await.unwrap();
            if name != "source" {
                // The same chain again. Building is deterministic.
                blocks.clear();
            }
            if sealed > 0 {
                extend(&store, &mut blocks, sealed).await;
                store.flush_all_cfs().unwrap();
            }
            extend(&store, &mut blocks, to).await;
            if finalize && sealed > 0 {
                let chain = Arc::new(Blockchain::default_with_store(store.clone()));
                let (tip, last) = (blocks[to - 1].hash(), blocks[sealed - 1].hash());
                apply_fork_choice_with_deep_reorg(&chain, tip, last, last)
                    .await
                    .unwrap();
            }
            store.shutdown().await.unwrap();
            fs::File::create(dir.join(".ethrex_datadir.lock")).unwrap();
        }
        Self {
            tmp,
            genesis,
            blocks,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn head(&self) -> &Block {
        &self.blocks[SNAPSHOT - 1]
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ethrex"))
            .current_dir(self.tmp.path())
            .env_clear()
            .env("HOME", self.tmp.path())
            .env("ETHREXDB_IO_BACKEND", "posix")
            .envs(env.iter().copied())
            .arg("clone")
            .args(args)
            .output()
            .unwrap()
    }

    fn download(&self, server: &str, destination: &str, extra: &[&str]) -> Output {
        let args = [
            &["download", server, destination][..],
            &["--network", "genesis.json", "--max-age-days", "100000"],
            extra,
        ];
        self.run(&args.concat(), &[])
    }

    /// Copy the source, let `change` damage it, and publish the result like an attacker would:
    /// without any of the checks in `pack-dir`, but with correct hashes.
    async fn forge<F: Future<Output = ()>>(
        &self,
        name: &str,
        change: impl FnOnce(PathBuf) -> F,
    ) -> String {
        let dir = self.path(name);
        copy_tree(&self.path("source"), &dir);
        change(dir.clone()).await;
        let objects = self.path(&format!("{name}-objects"));
        fs::create_dir(&objects).unwrap();
        let put = |data: &[u8]| {
            let id = hex::encode(Sha256::digest(data));
            fs::write(objects.join(&id), data).unwrap();
            id
        };
        let chunked = |path: PathBuf| {
            let data = fs::read(path).unwrap();
            (data.len(), data.chunks(CHUNK).map(put).collect::<Vec<_>>())
        };
        let header = &self.head().header;
        let checkpoint = serde_json::json!({
            "block_number": header.number,
            "block_hash": format!("{:#x}", header.hash()),
            "state_root": format!("{:#x}", header.state_root),
        });
        let (bytes, chunks) = chunked(dir.join("ethrexdb.dat"));
        let state = serde_json::json!({
            "version": 1, "checkpoint": checkpoint, "bytes": bytes, "chunks": chunks,
        });
        let mut files = Vec::new();
        for entry in fs::read_dir(dir.join("chain_history")).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            files.push(format!("chain_history/{name}"));
        }
        files.push("metadata.json".into());
        if dir.join("ethrexdb.code").exists() {
            files.push("ethrexdb.code".into());
        }
        let files: Vec<_> = files
            .into_iter()
            .filter(|name| !name.ends_with(".tmp"))
            .map(|name| {
                let (bytes, chunks) = chunked(dir.join(&name));
                serde_json::json!({"name": name, "bytes": bytes, "chunks": chunks})
            })
            .collect();
        let bundle = serde_json::json!({
            "version": 3,
            "anchor": {
                "chain_id": self.genesis.config.chain_id,
                "genesis_hash": format!("{:#x}", self.genesis.get_block().hash()),
                "checkpoint": checkpoint,
            },
            "state_manifest": put(state.to_string().as_bytes()),
            "files": files,
        });
        let index = serde_json::json!({"version": 1, "snapshots": [{
            "manifest": put(bundle.to_string().as_bytes()),
            "header": format!("0x{}", hex::encode(header.encode_to_vec())),
            "bytes": 1,
        }]});
        fs::write(objects.join("index.json"), index.to_string()).unwrap();
        serve(objects)
    }
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Serve the files of a directory.
fn serve(dir: PathBuf) -> String {
    respond(move |path| fs::read(dir.join(path.trim_start_matches('/'))).ok())
}

fn respond(answer: impl Fn(&str) -> Option<Vec<u8>> + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (stream, answer) = (stream.unwrap(), answer.clone());
            std::thread::spawn(move || {
                let _ = answer_one(stream, answer.as_ref());
            });
        }
    });
    address
}

fn answer_one(
    mut stream: TcpStream,
    answer: &dyn Fn(&str) -> Option<Vec<u8>>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut header = String::new();
    while reader.read_line(&mut header)? > 2 {
        header.clear();
    }
    let Some(path) = line.split(' ').nth(1) else {
        // Closed without a request, by a process that was killed.
        return Ok(());
    };
    let (status, body) = match answer(path) {
        Some(body) => ("200 OK", body),
        None => ("404 Not Found", vec![]),
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)
}

/// A beacon node that has finalized `blocks`, one per slot.
fn beacon(genesis_time: u64, blocks: &[Block]) -> String {
    let headers: Vec<_> = blocks.iter().map(|block| block.header.clone()).collect();
    respond(move |path| {
        let value = match path {
            "/eth/v1/beacon/genesis" => {
                serde_json::json!({"data": {"genesis_time": genesis_time.to_string()}})
            }
            "/eth/v1/config/spec" => serde_json::json!({"data": {"SECONDS_PER_SLOT": "12"}}),
            "/eth/v1/beacon/headers/finalized" => serde_json::json!({
                "data": {"header": {"message": {"slot": headers.len().to_string()}}}
            }),
            path => {
                let slot = path.strip_prefix("/eth/v1/beacon/blinded_blocks/")?;
                let header = headers.get(slot.parse::<usize>().ok()?.checked_sub(1)?)?;
                serde_json::json!({
                    "finalized": true,
                    "execution_optimistic": true,
                    "data": {"message": {"slot": slot, "body": {"execution_payload_header": {
                        "block_hash": format!("{:#x}", header.hash()),
                        "block_number": header.number.to_string(),
                        "state_root": format!("{:#x}", header.state_root),
                    }}}},
                })
            }
        };
        Some(value.to_string().into_bytes())
    })
}

fn text(output: &Output) -> String {
    String::from_utf8_lossy(&[&output.stdout[..], &output.stderr].concat()).into_owned()
}

fn succeeded(output: Output) -> serde_json::Value {
    assert!(output.status.success(), "{}", text(&output));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn failed(output: Output, reason: &str) {
    let text = text(&output);
    assert!(!output.status.success(), "{text}");
    let mut reasons = reason.split('|');
    assert!(
        reasons.any(|reason| text.contains(reason)),
        "expected {reason:?} in {text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn download_builds_a_node_that_catches_up() {
    let chain = Fixture::new(TIP).await;
    let head = chain.head();
    // Records that an honest publisher's node may well have, and that must stay behind.
    {
        let store = Store::new(chain.path("source"), EngineType::EthrexDbPureRust).unwrap();
        let next = chain.blocks[TAIL].hash();
        store
            .set_latest_valid_ancestor(next, head.hash())
            .await
            .unwrap();
        let mut side = chain.blocks[10].clone();
        side.header.extra_data = Bytes::from_static(b"side");
        side.header.hash = Default::default();
        store
            .add_block_header(
                side.header.compute_block_hash(&ethrex_crypto::NativeCrypto),
                side.header,
            )
            .await
            .unwrap();
        store.shutdown().await.unwrap();
    }
    let args = ["pack-dir", "source", "objects", "--index"];
    let packed = chain.run(&args, &[]);
    assert!(packed.status.success(), "{}", text(&packed));
    let before = tree(&chain.path("source"));
    let server = serve(chain.path("objects"));
    let node = beacon(chain.genesis.timestamp, &chain.blocks);

    // Neither a wrong hash, a beacon node on another chain, nor an old block is accepted, and
    // nothing is left behind.
    let wrong = format!("{:#x}", chain.blocks[5].hash());
    failed(
        chain.download(&server, "node/chain-1729", &["--block-hash", &wrong]),
        "No such file or directory",
    );
    fs::create_dir(chain.path("node")).unwrap();
    failed(
        chain.download(&server, "node/chain-1729", &["--block-hash", &wrong]),
        "no snapshot that can be used",
    );
    let shifted = beacon(chain.genesis.timestamp, &chain.blocks[1..]);
    failed(
        chain.download(&server, "node/chain-1729", &["--beacon-url", &shifted]),
        "NOT ON THE CHAIN",
    );
    failed(
        chain.download(
            &server,
            "node/chain-1729",
            &["--beacon-url", &node, "--max-age-days", "7"],
        ),
        "days old",
    );
    failed(
        chain.download(
            &server,
            "node/chain-1729",
            &["--beacon-url", &node, "--max-size-gb", "0"],
        ),
        "--max-size-gb",
    );
    assert_eq!(fs::read_dir(chain.path("node")).unwrap().count(), 0);

    let args = ["--beacon-url", &node, "--require-history-from", "0"];
    let result = succeeded(chain.download(&server, "node/chain-1729", &args));
    assert_eq!(result["block_number"], SNAPSHOT);
    assert_eq!(result["history_from"], 0);
    assert_eq!(tree(&chain.path("source")), before);
    assert_eq!(fs::read_dir(chain.path("node")).unwrap().count(), 1);
    failed(
        chain.download(&server, "node/chain-1729", &["--beacon-url", &node]),
        "destination already exists",
    );

    let datadir = chain.path("node/chain-1729");
    let record = read_storage_meta_checked(&datadir).unwrap().unwrap();
    assert_eq!(record.sync_mode.as_deref(), Some("snap"));
    assert_eq!(record.data_epoch.as_deref(), Some(COMPILED_DATA_EPOCH));
    assert_eq!(record.chain_id, Some(chain.genesis.config.chain_id));
    {
        let store = Store::open_read_only(&datadir).unwrap();
        assert_eq!(store.get_latest_block_header().hash(), head.hash());
        assert_eq!(store.get_earliest_block_number_sync().unwrap(), 0);
        for block in &chain.blocks[..SNAPSHOT] {
            let hash = block.hash();
            let body = store.get_block_body_by_hash(hash).await.unwrap();
            assert_eq!(body.as_ref(), Some(&block.body));
            assert_eq!(store.get_receipts_for_block(&hash).await.unwrap().len(), 2);
            for (index, tx) in block.body.transactions.iter().enumerate() {
                let tx = tx.hash(&ethrex_crypto::NativeCrypto);
                assert_eq!(
                    store.get_transaction_location(tx).await.unwrap(),
                    Some((block.header.number, hash, index as u64))
                );
            }
            let slot = H256::from_low_u64_be(block.header.number);
            assert_eq!(
                store
                    .get_storage_at(SNAPSHOT as u64, Address::repeat_byte(0x42), slot)
                    .unwrap(),
                Some(U256::from(block.header.number))
            );
        }
        for left_behind in &chain.blocks[SNAPSHOT..TAIL] {
            let hash = left_behind.hash();
            assert!(store.get_block_header_by_hash(hash).unwrap().is_none());
            assert!(store.get_block_body_by_hash(hash).await.unwrap().is_none());
        }
        let next = chain.blocks[TAIL].hash();
        assert_eq!(store.get_latest_valid_ancestor(next).await.unwrap(), None);
    }
    catch_up(&chain).await;
}

fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(tree(&path));
        } else {
            let data = fs::read(&path).unwrap();
            files.push((path, data));
        }
    }
    files.sort();
    files
}

struct Node(Child, u16, u16);

impl Drop for Node {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A port nobody uses. They come from below the range the kernel takes ports for outgoing
/// connections from: one of those could otherwise get it before the node binds it.
fn free_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    (0..12_000)
        .map(|_| std::process::id().wrapping_add(NEXT.fetch_add(1, Relaxed)) % 12_000)
        .map(|offset| 20_000 + offset as u16)
        .find(|port| TcpListener::bind(("127.0.0.1", *port)).is_ok())
        .expect("a free port")
}

/// Start `ethrex` as an operator would and wait for its enode.
fn start(chain: &Fixture, datadir: &str, extra: &[String]) -> (Node, String) {
    start_with_epoch(chain, datadir, extra, None)
}

fn start_with_epoch(
    chain: &Fixture,
    datadir: &str,
    extra: &[String],
    epoch: Option<&str>,
) -> (Node, String) {
    start_on(chain, datadir, extra, epoch, (free_port(), free_port()))
}

/// With the ports of its engine API and of its public one.
fn start_on(
    chain: &Fixture,
    datadir: &str,
    extra: &[String],
    epoch: Option<&str>,
    (auth, http): (u16, u16),
) -> (Node, String) {
    let p2p = free_port();
    let log = chain.path(&format!("{datadir}.log"));
    let file = fs::File::create(&log).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_ethrex"))
        .current_dir(chain.tmp.path())
        .env_clear()
        .envs(epoch.map(|value| ("ETHREX_DATA_EPOCH", value)))
        .env("HOME", chain.tmp.path())
        .env("ETHREXDB_IO_BACKEND", "posix")
        .args(["--network", "genesis.json", "--datadir", datadir])
        .args(["--authrpc.jwtsecret", "jwt.hex", "--p2p.addr", "127.0.0.1"])
        .args([
            format!("--authrpc.port={auth}"),
            format!("--http.port={http}"),
            format!("--p2p.port={p2p}"),
            format!("--discovery.port={p2p}"),
        ])
        .args(extra)
        .stdout(file.try_clone().unwrap())
        .stderr(file)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let mut node = Node(child, auth, http);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let text = fs::read_to_string(&log).unwrap();
        // While it downloads a snapshot, it only opens the engine API.
        if text.contains(&format!("HTTP-RPC server listening on 127.0.0.1:{http}"))
            && let Some(at) = text.find("enode://")
        {
            let enode = text[at..].split_whitespace().next().unwrap();
            return (node, enode.trim_matches('"').to_owned());
        }
        assert!(
            Instant::now() < deadline && node.0.try_wait().unwrap().is_none(),
            "node did not start: {text}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Start the downloaded node with default settings, tell it the head like a consensus client,
/// and let it fetch and execute the missing blocks from another node.
async fn catch_up(chain: &Fixture) {
    catch_up_with(chain, &[]).await;
}

async fn catch_up_with(chain: &Fixture, extra: &[String]) {
    let secret = Bytes::from(vec![5; 32]);
    fs::write(chain.path("jwt.hex"), hex::encode(&secret)).unwrap();
    let hash = |number: usize| chain.blocks[number - 1].hash();
    let state = |head| ForkChoiceState {
        head_block_hash: head,
        safe_block_hash: hash(SNAPSHOT),
        finalized_block_hash: hash(SNAPSHOT),
    };
    let update = async |node: &Node, head| {
        EngineClient::new(&format!("http://127.0.0.1:{}", node.1), secret.clone())
            .engine_forkchoice_updated_v3(state(head), None)
            .await
            .unwrap()
            .payload_status
            .status
    };
    let (peer, enode) = start(chain, "peer", &["--syncmode=full".into()]);
    assert_eq!(
        update(&peer, hash(TIP)).await,
        PayloadValidationStatus::Valid
    );
    let args = [extra, &[format!("--bootnodes={enode}")]].concat();
    let (node, _) = start(chain, "node", &args);
    let started = Instant::now();
    let mut answers = Vec::new();
    loop {
        let status = update(&node, hash(TIP)).await;
        let record = Verification::read(&chain.path("node/chain-1729")).unwrap();
        let record = record.expect("a record of the clone");
        if status == PayloadValidationStatus::Valid {
            // Nothing was answered before all of this node's own checks had passed.
            assert!(record.is_verified(), "{record:?}");
            assert_eq!(record.block_hash, hash(SNAPSHOT));
            assert!(
                answers
                    .iter()
                    .all(|s| *s == PayloadValidationStatus::Syncing)
            );
            break;
        }
        answers.push(status);
        if started.elapsed() > Duration::from_secs(120) {
            let log = fs::read_to_string(chain.path("node.log")).unwrap();
            panic!("the downloaded node did not catch up:\n{log}");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let log = fs::read_to_string(chain.path("node.log")).unwrap();
    // A database under verification uses full sync from the start.
    let is_protected = extra.iter().any(|arg| arg == "--verify-database");
    assert_ne!(
        log.contains("switching to full sync"),
        is_protected,
        "{log}"
    );
    println!(
        "caught up {} blocks in {:.1?}",
        TIP - SNAPSHOT,
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn hostile_snapshots_change_nothing() {
    let chain = Fixture::new(TAIL + 1).await;
    let head = chain.head();
    let trusted = format!("{:#x}", head.hash());
    let anchor = ["--block-hash", trusted.as_str()];
    let open = |dir: PathBuf| Store::new(dir, EngineType::EthrexDbPureRust).unwrap();

    // The forging itself works: an unchanged copy is accepted.
    let server = chain.forge("honest", async |_| {}).await;
    succeeded(chain.download(&server, "from-honest", &anchor));

    // A different state under the trusted root, with a valid superblock.
    let server = chain
        .forge("state", async |dir| {
            let path = dir.join("ethrexdb.dat");
            fs::remove_file(&path).unwrap();
            forge_state(&path, head);
        })
        .await;
    failed(chain.download(&server, "from-state", &anchor), "is invalid");
    // It is not tried again.
    failed(
        chain.download(&server, "from-state", &anchor),
        "rejected by an earlier run",
    );
    // Unless asked to forget that.
    let again = [&anchor[..], &["--discard-partial"]].concat();
    failed(chain.download(&server, "from-state", &again), "is invalid");
    assert!(!chain.path("from-state").exists());

    // A header that hides under the hash of the real one.
    let server = chain
        .forge("header", async |dir| {
            let store = open(dir);
            let mut header = chain.blocks[20].header.clone();
            header.gas_used += 1;
            store
                .add_block_header(chain.blocks[20].hash(), header)
                .await
                .unwrap();
            store.shutdown().await.unwrap();
        })
        .await;
    failed(
        chain.download(&server, "from-header", &anchor),
        "only 39 of 40 headers lead from genesis",
    );

    // Block data that does not match. At the head it is fatal, below it ends the history.
    let wrong_body = |number: usize| {
        let (hash, body) = (
            chain.blocks[number - 1].hash(),
            chain.blocks[0].body.clone(),
        );
        async move |dir: PathBuf| {
            let store = open(dir);
            store.add_block_body(hash, body).await.unwrap();
            store.shutdown().await.unwrap();
        }
    };
    let server = chain.forge("head-body", wrong_body(SNAPSHOT)).await;
    failed(
        chain.download(&server, "from-head-body", &anchor),
        "body does not match its header",
    );
    let server = chain.forge("old-body", wrong_body(15)).await;
    let result = succeeded(chain.download(&server, "from-old-body", &anchor));
    assert_eq!(result["history_from"], 16);
    let server = chain
        .forge("receipt", async |dir| {
            let store = open(dir);
            let hash = chain.blocks[29].hash();
            let mut receipts = store.get_receipts_for_block(&hash).await.unwrap();
            let forged = Receipt {
                succeeded: !receipts[1].succeeded,
                ..receipts.remove(1)
            };
            store.add_receipt(hash, 1, forged).await.unwrap();
            store.shutdown().await.unwrap();
        })
        .await;
    let strict = [&anchor[..], &["--require-history-from", "1"]].concat();
    failed(
        chain.download(&server, "from-receipt", &strict),
        "from block 31 on",
    );
    let result = succeeded(chain.download(&server, "from-receipt", &anchor));
    assert_eq!(result["history_from"], 31);
    {
        let store = Store::open_read_only(chain.path("from-receipt")).unwrap();
        assert_eq!(store.get_earliest_block_number_sync().unwrap(), 31);
        let old = chain.blocks[29].hash();
        assert!(store.get_block_header_by_hash(old).unwrap().is_some());
        assert_eq!(
            store.get_block_body_by_hash(old).await.unwrap(),
            None::<BlockBody>
        );
        assert!(store.get_receipts_for_block(&old).await.unwrap().is_empty());
    }

    // Bytecode outside the slab, with jump destinations that the hash does not cover.
    let code = runtime(25);
    let code_hash = keccak(&code);
    let server = chain
        .forge("jumps", async |dir| {
            let codes = codes(&dir).await;
            forge_codes(&dir, codes, code_hash);
        })
        .await;
    succeeded(chain.download(&server, "from-jumps", &anchor));
    let store = Store::open_read_only(chain.path("from-jumps")).unwrap();
    let imported = store.get_account_code(code_hash).unwrap().unwrap();
    assert_eq!(imported.code(), &code[..]);
    assert_eq!(imported.jumpdests()[..], Code::compute_jumpdests(&code)[..]);
    assert_ne!(imported.jumpdests()[..], [0u8; 1][..]);
    drop(store);

    // Missing bytecode.
    let server = chain
        .forge("no-code", async |dir| {
            fs::remove_file(dir.join("ethrexdb.code")).unwrap()
        })
        .await;
    failed(
        chain.download(&server, "from-no-code", &anchor),
        "is missing or wrong",
    );

    // Files that no manifest may name.
    for name in ["../escape", "node.key", "/etc/passwd"] {
        let objects = chain.path("honest-objects");
        let index: serde_json::Value =
            serde_json::from_slice(&fs::read(objects.join("index.json")).unwrap()).unwrap();
        let id = index["snapshots"][0]["manifest"].as_str().unwrap();
        let mut bundle: serde_json::Value =
            serde_json::from_slice(&fs::read(objects.join(id)).unwrap()).unwrap();
        bundle["files"][0]["name"] = name.into();
        let data = bundle.to_string();
        let id = hex::encode(Sha256::digest(&data));
        let mut index = index.clone();
        index["snapshots"][0]["manifest"] = id.clone().into();
        let server = respond(move |path| match path {
            "/index.json" => Some(index.to_string().into_bytes()),
            path if path[1..] == id => Some(data.clone().into_bytes()),
            path => fs::read(objects.join(&path[1..])).ok(),
        });
        failed(
            chain.download(&server, "from-names", &anchor),
            "invalid or duplicate file name",
        );
    }
    assert!(!chain.path("from-names").exists());
}

/// What a download writes into the lock of its staging directory.
const LOCK_TEXT: &str = "Made by ethrex clone download, version 1. It deletes this directory.\n";

/// Change a hash that is stored next to the accounts, in a page that gets a valid checksum again. The check
/// of all pages and of the root does not find it.
fn forge_hash(path: &Path) {
    use ethrex_storage::{
        api::Placement,
        merkle_audit::{audit_durable, is_wrong_data},
    };
    use ethrexdb::{PAGE_SIZE, PosixFileStore};
    let clean = fs::read(path).unwrap();
    for at in (2 * PAGE_SIZE..clean.len()).step_by(61) {
        let start = at - at % PAGE_SIZE;
        if at - start < 64 {
            continue;
        }
        let mut damaged = clean.clone();
        damaged[at] ^= 1;
        let page: &mut [u8; PAGE_SIZE] =
            (&mut damaged[start..start + PAGE_SIZE]).try_into().unwrap();
        let crc = ethrexdb::page::page_crc32c(page, 8);
        page[8..12].copy_from_slice(&crc.to_le_bytes());
        fs::write(path, damaged).unwrap();
        let store = PosixFileStore::open_read_only(path).unwrap();
        let config = ethrexdb::Config::default().async_checkpoint(false);
        let Ok(db) = ethrexdb::Database::open_read_only(Arc::new(store), config) else {
            continue;
        };
        let pages = PosixFileStore::open_read_only(path).unwrap();
        if db.scrub_all_pages().is_ok()
            && audit_durable(&db, &pages, Placement::Required).is_err_and(|err| is_wrong_data(&err))
        {
            return;
        }
    }
    panic!("no stored hash found");
}

/// Another state whose superblock claims to be the trusted block's.
fn forge_state(path: &Path, block: &Block) {
    use ethrexdb::{AccountHash, H256 as DbHash, SlotHash};
    let header = &block.header;
    let account = ethrexdb::AccountState {
        nonce: 1,
        balance: ethrexdb::U256::ZERO,
        storage_root: ethrexdb::EMPTY_TRIE_HASH,
        code_hash: ethrexdb::EMPTY_KECCAK_HASH,
    };
    let accounts = [Ok::<_, ethrexdb::BulkError>((
        AccountHash(DbHash([1; 32])),
        account,
    ))];
    ethrexdb::EthrexStateStore::bulk_load_v6_streaming_bounded_path(
        path,
        ethrexdb::Config::default(),
        header.number,
        DbHash(header.hash().0),
        None,
        ethrexdb::BulkConfig::default(),
        accounts,
        |_| {
            Ok(std::iter::empty::<
                Result<(SlotHash, ethrexdb::U256), ethrexdb::BulkError>,
            >())
        },
    )
    .unwrap();
    forge_roots(path, |root| root.state_root = DbHash(header.state_root.0));
}

/// Change the superblocks of a state file and give them valid checksums again.
fn forge_roots(path: &Path, change: impl Fn(&mut ethrexdb::page::RootPage)) {
    use ethrexdb::page::RootPage;
    let mut file = fs::read(path).unwrap();
    let mut forged = false;
    for slot in 0..2 {
        let mut page = ethrexdb::page::AlignedPage::zeroed();
        let range = slot * ethrexdb::PAGE_SIZE..(slot + 1) * ethrexdb::PAGE_SIZE;
        page.0.copy_from_slice(&file[range.clone()]);
        if let Ok((mut root, major)) = RootPage::decode_with_major(&page, slot as u64) {
            change(&mut root);
            file[range].copy_from_slice(&root.encode_with_major(major).unwrap().0);
            forged = true;
        }
    }
    assert!(forged);
    fs::write(path, file).unwrap();
}

/// The bytecode of all accounts.
async fn codes(dir: &Path) -> Vec<Code> {
    let store = Store::new(dir, EngineType::EthrexDbPureRust).unwrap();
    let mut codes = Vec::new();
    store
        .visit_inline_merkle_v2_accounts(&mut |_, account| {
            codes.push(account.code_hash);
            Ok(())
        })
        .unwrap();
    let codes = codes
        .into_iter()
        .filter_map(|hash| store.get_account_code(hash).unwrap())
        .collect();
    store.shutdown().await.unwrap();
    codes
}

/// Move all bytecode from the slab into history rows, and give one an empty jump table.
fn forge_codes(dir: &Path, codes: Vec<Code>, target: H256) {
    use ethrex_storage::{
        api::{StorageBackend, tables::ACCOUNT_CODES},
        backend::pure_rust_history::EthrexDbChainHistory,
        store::encode_code,
    };
    fs::remove_file(dir.join("ethrexdb.code")).unwrap();
    let history = EthrexDbChainHistory::open(dir, 1024 * 1024).unwrap();
    let mut tx = history.begin_write().unwrap();
    for code in codes {
        let code = if code.hash == target {
            Code::from_parts_unchecked(target, code.code(), vec![0u8; 1].into())
        } else {
            code
        };
        tx.put(ACCOUNT_CODES, code.hash.as_bytes(), &encode_code(&code))
            .unwrap();
    }
    tx.commit().unwrap();
    history.flush().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupted_downloads_continue() {
    let chain = Fixture::new(TAIL + 1).await;
    let trusted = format!("{:#x}", chain.head().hash());
    let anchor = ["--block-hash", trusted.as_str(), "--jobs", "1"];
    let server = chain.forge("honest", async |_| {}).await;
    let objects = chain.path("honest-objects");
    let staging = chain.path(".ethrex-clone-download-copy");

    // Kill the client while a server holds back the sixth object after the manifests.
    let (dir, served) = (objects.clone(), std::sync::atomic::AtomicUsize::new(0));
    let stalling = respond(move |path| {
        if served.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 8 {
            std::thread::sleep(Duration::from_secs(600));
        }
        fs::read(dir.join(&path[1..])).ok()
    });
    let mut client = Command::new(env!("CARGO_BIN_EXE_ethrex"))
        .current_dir(chain.tmp.path())
        .args(["clone", "download", &stalling, "copy"])
        .args(["--network", "genesis.json", "--max-age-days", "100000"])
        .args(anchor)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let archive = staging.join("archive");
    let deadline = Instant::now() + Duration::from_secs(60);
    let present = || {
        let files = if archive.exists() {
            tree(&archive)
        } else {
            vec![]
        };
        files.iter().filter(|(_, data)| !data.is_empty()).count()
    };
    while present() < 5 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    // Another process may not join in.
    failed(
        chain.download(&server, "copy", &anchor),
        "another download into this destination is running",
    );
    client.kill().unwrap();
    client.wait().unwrap();
    assert!(!chain.path("copy").exists());

    // A failing server leaves the partial download in place.
    let dir = objects;
    let broken = respond(move |path| match path {
        "/index.json" => fs::read(dir.join("index.json")).ok(),
        _ => None,
    });
    failed(chain.download(&broken, "copy", &anchor), "404");
    assert!(present() >= 5);

    // The snapshot left the index: say so, and only start over when told to.
    let empty = respond(|_| Some(br#"{"version":1,"snapshots":[]}"#.to_vec()));
    failed(
        chain.download(&empty, "copy", &anchor),
        "it is no longer in the index",
    );

    // Damage a finished file. Only that and the missing objects are fetched again.
    let (path, mut data) = tree(&archive)
        .into_iter()
        .find(|(path, data)| path.ends_with("ethrexdb.dat") && !data.is_empty())
        .unwrap();
    data[5_000] ^= 1;
    fs::write(path, data).unwrap();
    let output = chain.download(&server, "copy", &anchor);
    let log = text(&output);
    assert!(log.contains("resuming snapshot"), "{log}");
    let line = log
        .lines()
        .find(|line| line.contains("bytes fetched"))
        .unwrap();
    let mut numbers = line.split(' ').filter_map(|word| word.parse::<u64>().ok());
    assert!(numbers.next().unwrap() < numbers.next().unwrap(), "{line}");
    succeeded(output);
    assert!(!staging.exists());

    // A crash right after publishing leaves only the archive to remove.
    fs::create_dir_all(&archive).unwrap();
    fs::write(staging.join("lock"), LOCK_TEXT).unwrap();
    let private = fs::Permissions::from_mode(0o700);
    fs::set_permissions(&staging, private.clone()).unwrap();
    failed(
        chain.download(&server, "copy", &anchor),
        "destination already exists",
    );
    // Only the directory that was being published counts, not another in its place.
    let published = fs::metadata(chain.path("copy")).unwrap();
    let marker = |directory: String| {
        let request = serde_json::json!({
            "genesis": format!("{:#x}", chain.genesis.get_block().hash()),
            "config": chain.genesis.config, "max_age_days": 100_000, "max_size_gb": 1_024,
            "block_hash": trusted, "beacon_urls": [], "manifest": null,
            "trusted_key": null, "deep_verify": false, "require_history_from": null,
            "data_epoch": null,
        });
        let marker = serde_json::json!({
            "directory": directory, "request": request, "result": {"block_number": SNAPSHOT},
        });
        fs::write(staging.join("publishing"), marker.to_string()).unwrap();
    };
    marker("1:1".into());
    failed(
        chain.download(&server, "copy", &anchor),
        "destination already exists",
    );
    marker(format!("{}:{}", published.dev(), published.ino()));
    // It says nothing about other requirements.
    let args = ["download", &server, "copy", "--network", "genesis.json"];
    let args = [&args[..], &["--max-age-days", "100000"], &anchor].concat();
    let output = chain.run(&args, &[("ETHREX_DATA_EPOCH", "e2")]);
    failed(output, "with other options");
    let other = format!("{:#x}", chain.blocks[5].hash());
    let refused = |request: &[&str]| {
        let output = chain.download(&server, "copy", request);
        failed(output, "with other options");
    };
    refused(&["--block-hash", &other]);
    refused(&["--block-hash", &trusted, "--trusted-key", TRUSTED_KEY]);
    refused(&["--block-hash", &trusted, "--require-history-from", "1"]);
    refused(&["--block-hash", &trusted, "--max-size-gb", "0"]);
    // The chain ID is not part of the genesis hash.
    let path = chain.path("genesis.json");
    let original = fs::read(&path).unwrap();
    let mut changed: serde_json::Value = serde_json::from_slice(&original).unwrap();
    changed["config"]["chainId"] = 1_730.into();
    fs::write(&path, changed.to_string()).unwrap();
    refused(&anchor);
    fs::write(&path, original).unwrap();
    let result = succeeded(chain.download(&server, "copy", &anchor));
    assert_eq!(result["block_number"], SNAPSHOT);
    assert!(!staging.exists() && chain.path("copy").exists());

    // A resumed directory may not lead elsewhere, or be open to others.
    fs::remove_dir_all(chain.path("copy")).unwrap();
    let outside = chain.path("outside");
    fs::create_dir_all(outside.join("chain_history")).unwrap();
    fs::write(outside.join("precious"), "data").unwrap();
    let before = tree(&outside);
    let prepare = |change: &dyn Fn(&Path)| {
        let _ = fs::remove_dir_all(&staging);
        fs::create_dir(&staging).unwrap();
        fs::write(staging.join("lock"), LOCK_TEXT).unwrap();
        fs::set_permissions(&staging, private.clone()).unwrap();
        change(&staging);
    };
    let link = |to: &str, at: PathBuf| std::os::unix::fs::symlink(outside.join(to), at).unwrap();
    for change in [
        &(|dir: &Path| link("", dir.join("archive"))) as &dyn Fn(&Path),
        &|dir| {
            fs::create_dir(dir.join("archive")).unwrap();
            link("chain_history", dir.join("archive/chain_history"));
        },
        &|dir| {
            fs::create_dir(dir.join("archive")).unwrap();
            fs::hard_link(outside.join("precious"), dir.join("archive/ethrexdb.dat")).unwrap();
        },
        &|dir| {
            let open = fs::Permissions::from_mode(0o777);
            fs::set_permissions(dir, open).unwrap();
        },
    ] {
        for extra in [&[][..], &["--trusted-key", TRUSTED_KEY]] {
            prepare(change);
            sign(&chain, "honest", 7);
            let args = [&anchor[..], extra].concat();
            failed(
                chain.download(&server, "copy", &args),
                " of yours|is a link",
            );
            assert_eq!(tree(&outside), before);
        }
    }
    fs::remove_dir_all(&staging).unwrap();
    fs::create_dir(&staging).unwrap();
    fs::set_permissions(&staging, private.clone()).unwrap();

    // Nor may it be someone else's, whether the download gets anywhere or not.
    for lock in [None, Some(""), Some("data"), Some(&LOCK_TEXT[..9])] {
        fs::write(staging.join("precious"), "data").unwrap();
        if let Some(text) = lock {
            fs::write(staging.join("lock"), text).unwrap();
        }
        let before = tree(&staging);
        for url in ["http://127.0.0.1:1", server.as_str()] {
            failed(chain.download(url, "copy", &anchor), "is in the way");
            assert_eq!(tree(&staging), before);
        }
        let _ = fs::remove_file(staging.join("lock"));
    }
    fs::remove_file(staging.join("precious")).unwrap();
    // Nor may its lock be the one of another directory.
    fs::create_dir(chain.path("other")).unwrap();
    fs::write(chain.path("other/lock"), "").unwrap();
    fs::hard_link(chain.path("other/lock"), staging.join("lock")).unwrap();
    failed(chain.download(&server, "copy", &anchor), "is in the way");
    assert_eq!(fs::read(chain.path("other/lock")).unwrap(), b"");
    fs::remove_file(staging.join("lock")).unwrap();
    // One that was killed while it made the lock is no obstacle.
    fs::write(staging.join("lock"), &LOCK_TEXT[..9]).unwrap();
    let nothing = respond(|_| None);
    failed(chain.download(&nothing, "copy", &anchor), "404");
    assert!(!staging.exists());
    fs::create_dir(&staging).unwrap();
    fs::set_permissions(&staging, private.clone()).unwrap();

    // Starting over on request.
    fs::write(staging.join("lock"), LOCK_TEXT).unwrap();
    fs::create_dir_all(staging.join("archive")).unwrap();
    fs::write(staging.join("manifest"), "ab".repeat(32)).unwrap();
    let args = [&anchor[..], &["--discard-partial"]].concat();
    succeeded(chain.download(&server, "copy", &args));
}

/// CRC32C, which guards the history files against accidents but not against attackers.
fn crc(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for b in data {
        c ^= *b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
        }
    }
    !c
}

type Row = (Vec<u8>, Vec<u8>);

/// Move the rows of `table` from the manifest to a crafted SST: `change` picks the rows, in any
/// order, and how often the sparse index names the one data block.
fn craft(dir: &Path, table: usize, change: impl FnOnce(Vec<Row>) -> (Vec<Row>, usize)) {
    let path = dir.join("chain_history/manifest.bin");
    let raw = fs::read(&path).unwrap();
    let body = &raw[..raw.len() - 4];
    assert_eq!(crc(body).to_le_bytes(), raw[raw.len() - 4..]);
    let u32_at = |at: usize| u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
    let u64_at = |at: usize| u64::from_le_bytes(body[at..at + 8].try_into().unwrap());
    let id = u64_at(32);
    let mut at = 40;
    let mut start = at;
    let mut rows = Vec::new();
    for current in 0..=table {
        start = at;
        rows.clear();
        let count = u64_at(at);
        assert_eq!(
            (u32_at(at + 8), u32_at(at + 12)),
            (0, 0),
            "table {current} has runs"
        );
        at += 16;
        for _ in 0..count {
            let klen = u32_at(at) as usize;
            let key = body[at + 4..at + 4 + klen].to_vec();
            at += 4 + klen;
            let len = match body[at] {
                1 => 5 + u32_at(at + 1) as usize,
                2 => 21,
                _ => 1,
            };
            rows.push((key, body[at..at + len].to_vec()));
            at += len;
        }
    }
    let (rows, repeats) = change(rows);
    let mut block = Vec::new();
    let mut extents = std::collections::BTreeMap::<u32, u64>::new();
    for (key, entry) in &rows {
        block.extend((key.len() as u32).to_le_bytes());
        block.extend(key);
        block.extend(entry);
        if entry[0] == 2 {
            let seg = u32::from_le_bytes(entry[1..5].try_into().unwrap());
            let end = u64::from_le_bytes(entry[5..13].try_into().unwrap())
                + u32::from_le_bytes(entry[13..17].try_into().unwrap()) as u64;
            let slot = extents.entry(seg).or_default();
            *slot = end.max(*slot);
        }
    }
    block.extend(crc(&block).to_le_bytes());
    let mut file = block.clone();
    let end = file.len() as u64;
    let min = rows.iter().map(|r| &r.0).min().unwrap().clone();
    let max = rows.iter().map(|r| &r.0).max().unwrap().clone();
    let mut index = Vec::new();
    for _ in 0..repeats {
        index.extend((min.len() as u32).to_le_bytes());
        index.extend(&min);
        index.extend(0u64.to_le_bytes());
        index.extend((block.len() as u32).to_le_bytes());
    }
    index.extend(crc(&index).to_le_bytes());
    file.extend(&index);
    let mut footer = Vec::new();
    footer.extend(b"EDBI");
    footer.extend(2u32.to_le_bytes());
    footer.extend(id.to_le_bytes());
    footer.extend((table as u32).to_le_bytes());
    footer.extend(0u32.to_le_bytes());
    footer.extend((rows.len() as u64).to_le_bytes());
    footer.extend(end.to_le_bytes());
    footer.extend(end.to_le_bytes());
    footer.extend(0u32.to_le_bytes());
    footer.extend(0u32.to_le_bytes());
    footer.extend(end.to_le_bytes());
    footer.extend((index.len() as u32).to_le_bytes());
    footer.extend((repeats as u32).to_le_bytes());
    footer.extend(0u32.to_le_bytes());
    let footer_crc = crc(&footer);
    footer.extend(footer_crc.to_le_bytes());
    assert_eq!(footer.len(), 80);
    file.extend(&footer);
    fs::write(dir.join(format!("chain_history/idx-{id:06}.sst")), &file).unwrap();

    let mut out = body[..32].to_vec();
    out.extend((id + 1).to_le_bytes());
    out.extend(&body[40..start]);
    out.extend(0u64.to_le_bytes());
    out.extend(0u32.to_le_bytes());
    out.extend(1u32.to_le_bytes());
    out.extend([0u8, 0, 0]);
    out.extend(0u32.to_le_bytes());
    out.extend(1u32.to_le_bytes());
    out.extend(id.to_le_bytes());
    out.push(table as u8);
    out.extend((file.len() as u64).to_le_bytes());
    out.extend(footer_crc.to_le_bytes());
    out.extend((rows.len() as u64).to_le_bytes());
    out.push(0);
    for key in [&min, &max] {
        out.extend((key.len() as u32).to_le_bytes());
        out.extend(key);
    }
    out.extend((extents.len() as u32).to_le_bytes());
    for (seg, end) in extents {
        out.extend(seg.to_le_bytes());
        out.extend(end.to_le_bytes());
    }
    out.extend(&body[at..]);
    out.extend(crc(&out).to_le_bytes());
    fs::write(path, out).unwrap();
}

/// Table numbers in the history files.
const HEADER_ROWS: usize = 0;
const CANONICAL_ROWS: usize = 3;

#[tokio::test(flavor = "multi_thread")]
async fn crafted_index_files_are_refused() {
    let chain = Fixture::new(TAIL + 1).await;
    let trusted = format!("{:#x}", chain.head().hash());
    let anchor = ["--block-hash", trusted.as_str()];
    let compact = |dir: &Path| {
        use ethrex_storage::{
            api::StorageBackend, backend::pure_rust_history::EthrexDbChainHistory,
        };
        let history = EthrexDbChainHistory::open(dir, 1024 * 1024).unwrap();
        history.flush().unwrap();
    };
    // The crafting works: the same rows in a new file are accepted.
    let server = chain
        .forge("moved", async |dir| {
            compact(&dir);
            craft(&dir, HEADER_ROWS, |rows| (rows, 1));
        })
        .await;
    succeeded(chain.download(&server, "from-moved", &anchor));

    // Leave out one header and repeat another, so that their number is right.
    let missing = chain.blocks[19].hash().encode_to_vec();
    let twice = chain.blocks[9].hash().encode_to_vec();
    // Repeated rows can be apart or side by side. Without any, the count is what is wrong.
    for (name, copies, apart) in [
        ("hidden-apart", 2, true),
        ("hidden-beside", 2, false),
        ("missing", 1, false),
    ] {
        let server = chain
            .forge(name, async |dir| {
                compact(&dir);
                craft(&dir, HEADER_ROWS, |rows| {
                    let mut out = Vec::new();
                    for row in rows {
                        if row.0 == missing {
                            continue;
                        }
                        out.push(row.clone());
                        if copies == 2 && row.0 == twice {
                            if apart {
                                let filler = [&twice[..], &[0]].concat();
                                out.push((filler, vec![1, 1, 0, 0, 0, 0x80]));
                            }
                            out.push(row);
                        }
                    }
                    (out, 1)
                });
            })
            .await;
        let reason = if copies == 2 {
            "are repeated or out of order"
        } else {
            "only 39 of 40 headers"
        };
        failed(
            chain.download(&server, &format!("from-{name}"), &anchor),
            reason,
        );
    }

    // Name the same rows over and over, for a small file that never seems to end.
    let server = chain
        .forge("endless", async |dir| {
            compact(&dir);
            craft(&dir, CANONICAL_ROWS, |rows| {
                // One scan reads all numbers that agree in the lowest byte.
                let row = |n: u64| ((7 + 256 * n).to_le_bytes().to_vec(), rows[0].1.clone());
                ((0..1_000).map(row).collect(), 100_000)
            });
        })
        .await;
    let started = Instant::now();
    failed(
        chain.download(&server, "from-endless", &anchor),
        "is repeated, out of order or oversized",
    );
    assert!(started.elapsed() < Duration::from_secs(20));

    // The same with deleted rows, which readers drop before anyone sees them, and one block of
    // rows that is far larger than any the node writes.
    let server = chain
        .forge("deleted", async |dir| {
            compact(&dir);
            craft(&dir, CANONICAL_ROWS, |mut rows| {
                let first = rows[0].0.clone();
                rows.insert(0, (first, vec![3]));
                (rows, 1)
            });
        })
        .await;
    failed(
        chain.download(&server, "from-deleted", &anchor),
        "are repeated or out of order",
    );
    let server = chain
        .forge("large", async |dir| {
            compact(&dir);
            craft(&dir, CANONICAL_ROWS, |rows| {
                let row = |n: u64| ((7 + 256 * n).to_le_bytes().to_vec(), rows[0].1.clone());
                let mut rows: Vec<_> = (0..40_000).map(row).collect();
                rows.sort();
                (rows, 1)
            });
        })
        .await;
    failed(
        chain.download(&server, "from-large", &anchor),
        "is repeated, out of order or oversized",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn local_faults_do_not_condemn_a_snapshot() {
    let chain = Fixture::new(TAIL + 1).await;
    let trusted = format!("{:#x}", chain.head().hash());
    let anchor = ["--block-hash", trusted.as_str()];
    let common = ["--network", "genesis.json", "--max-age-days", "100000"];
    let server = chain.forge("honest", async |_| {}).await;

    // A setting that would put the bytecode elsewhere.
    let args = [&["download", &server, "copy"][..], &common, &anchor].concat();
    let slab = [("ETHREXDB_CODE_SLAB_PATH", "/tmp/elsewhere.code")];
    failed(chain.run(&args, &slab), "unset ETHREXDB_CODE_SLAB_PATH");
    assert!(!chain.path(".ethrex-clone-download-copy").exists());

    succeeded(chain.run(&args, &[]));

    // Networks have names, and the snapshot has to be for the one asked for.
    let named = |name| {
        let args = ["download", &server, "named", "--network", name];
        chain.run(&[&args[..], &common[2..], &anchor].concat(), &[])
    };
    failed(named("mainnet"), "for another block, chain or format");
    failed(named("no-such-network"), "--network");

    // The epoch that the node would use is recorded.
    let args = [&["download", &server, "epoch"][..], &common, &anchor].concat();
    succeeded(chain.run(&args, &[("ETHREX_DATA_EPOCH", "e1")]));
    let record = read_storage_meta_checked(&chain.path("epoch"))
        .unwrap()
        .unwrap();
    assert_eq!(record.data_epoch.as_deref(), Some("e1"));

    // A problem with the local files stops the client, and the next run carries on.
    let staging = chain.path(".ethrex-clone-download-local");
    let args = [&["download", &server, "local"][..], &common, &anchor].concat();
    fs::create_dir(&staging).unwrap();
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(staging.join("lock"), LOCK_TEXT).unwrap();
    fs::create_dir(staging.join("build")).unwrap();
    fs::write(staging.join("build/file"), "").unwrap();
    fs::set_permissions(staging.join("build"), fs::Permissions::from_mode(0o500)).unwrap();
    failed(chain.run(&args, &[]), "Permission denied");
    fs::set_permissions(staging.join("build"), fs::Permissions::from_mode(0o700)).unwrap();
    let output = chain.run(&args, &[]);
    assert!(!staging.exists(), "{}", text(&output));
    succeeded(output);

    // Damage that came with the snapshot is its own fault, and does not trap the client.
    let bad = chain
        .forge("damaged", async |dir| {
            let mut data = fs::read(dir.join("ethrexdb.code")).unwrap();
            data[0] ^= 1;
            fs::write(dir.join("ethrexdb.code"), data).unwrap();
        })
        .await;
    failed(chain.download(&bad, "damaged-copy", &anchor), "is invalid");
    succeeded(chain.download(&server, "damaged-copy", &anchor));

    // Text from the host cannot control the terminal.
    let escape =
        respond(|_| Some(br#"{"version":1,"snapshots":[],"\u001b[2Jclone: done":1}"#.to_vec()));
    let output = chain.download(&escape, "escape", &anchor);
    failed(output.clone(), "malformed snapshot index");
    assert!(!text(&output).contains("\u{1b}[2J"));

    // A proxy never sees requests that stay on this machine.
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = seen.clone();
    let proxy = respond(move |_| {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        None
    });
    let node = beacon(chain.genesis.timestamp, &chain.blocks);
    let trust = ["--beacon-url", node.as_str()];
    let args = [&["download", &server, "proxied"][..], &common, &trust].concat();
    succeeded(chain.run(&args, &[("http_proxy", &proxy), ("all_proxy", &proxy)]));
    assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 0);
}

/// Example key of RFC 8410, section 10.3.
const SIGNING_KEY: &str = "-----BEGIN PRIVATE KEY-----
MC4CAQAwBQYDK2VwBCIEINTuctv5E1hK1bbY8fdp+K06/nwoy/HU++CXqI9EdVhC
-----END PRIVATE KEY-----
";
const TRUSTED_KEY: &str = "19bf44096984cdfe8541bac167dc3b96c85086aa30b6b6cb0c5c38ad703166e1";

/// Sign the snapshot that `forge` published as `name`, as a publisher whose checks failed would.
fn sign(chain: &Fixture, name: &str, history_from: u64) {
    sign_as(chain, name, |statement| {
        statement["history_from"] = history_from.into();
    });
}

fn sign_as(chain: &Fixture, name: &str, change: impl FnOnce(&mut serde_json::Value)) {
    let objects = chain.path(&format!("{name}-objects"));
    let index = fs::read(objects.join("index.json")).unwrap();
    let index: serde_json::Value = serde_json::from_slice(&index).unwrap();
    let manifest = index["snapshots"][0]["manifest"].as_str().unwrap();
    let seed = "d4ee72dbf913584ad5b6d8f1f769f8ad3afe7c28cbf1d4fbe097a88f44755842";
    let seed = hex::decode(seed).unwrap();
    let key = ring::signature::Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
    let mut statement = serde_json::json!({
        "manifest": manifest, "history_from": 0, "chain_config": chain.genesis.config,
        "data_epoch": COMPILED_DATA_EPOCH, "finalized": true,
    });
    change(&mut statement);
    let signature = key.sign(format!("ethrex clone snapshot v2\n{statement}").as_bytes());
    let path = objects.join(format!("{manifest}.sig"));
    fs::write(path, format!("{}\n{statement}\n", hex::encode(signature))).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn signed_snapshots_are_used_as_they_are() {
    let chain = Fixture::new(TIP).await;
    let head = format!("{:#x}", chain.head().hash());
    fs::write(chain.path("key.pem"), SIGNING_KEY).unwrap();
    let pack = |extra: &[&str]| {
        let args = [&["pack-dir", "source", "objects", "--index"], extra].concat();
        chain.run(&args, &[])
    };
    fs::set_permissions(chain.path("key.pem"), fs::Permissions::from_mode(0o644)).unwrap();
    failed(pack(&["--signing-key", "key.pem"]), "chmod 600");
    assert!(!chain.path("objects").exists());
    fs::set_permissions(chain.path("key.pem"), fs::Permissions::from_mode(0o600)).unwrap();

    // What a node writes that was started with an explicit storage backend.
    let record = serde_json::json!({
        "backend": "ethrexdb-pure", "data_epoch": null, "sync_mode": "snap",
        "chain_id": chain.genesis.config.chain_id,
        "genesis_hash": format!("{:#x}", chain.genesis.get_block().hash()),
    });
    let path = chain.path("source/ethrex_storage_meta.json");
    fs::write(path, record.to_string()).unwrap();

    // Without a signature by that key there is no silent return to the slow way.
    let packed = pack(&[]);
    assert!(packed.status.success(), "{}", text(&packed));
    let server = serve(chain.path("objects"));
    let anchor = ["--block-hash", head.as_str()];
    let trusted = [&anchor[..], &["--trusted-key", TRUSTED_KEY]].concat();
    fs::create_dir(chain.path("node")).unwrap();
    let copy = "node/chain-1729";
    failed(chain.download(&server, copy, &trusted), "no signature");
    let packed = pack(&["--signing-key", "key.pem"]);
    assert!(packed.status.success(), "{}", text(&packed));
    assert!(text(&packed).contains(TRUSTED_KEY));
    let other = "11".repeat(32);
    let wrong = [&anchor[..], &["--trusted-key", &other]].concat();
    failed(chain.download(&server, copy, &wrong), "not signed with");
    // The signature does not replace the finalized block.
    let elsewhere = format!("{:#x}", chain.blocks[5].hash());
    let wrong = ["--block-hash", &elsewhere, "--trusted-key", TRUSTED_KEY];
    failed(
        chain.download(&server, copy, &wrong),
        "not the block given with --block-hash",
    );
    assert_eq!(fs::read_dir(chain.path("node")).unwrap().count(), 0);

    // An earlier attempt was cut short and left more than the snapshot has.
    let manifest = String::from_utf8(packed.stdout.clone()).unwrap();
    let staging = chain.path("node/.ethrex-clone-download-chain-1729");
    let stray = staging.join("archive/chain_history/seg-009999.dat");
    fs::create_dir_all(stray.parent().unwrap()).unwrap();
    fs::write(&stray, b"stray").unwrap();
    fs::write(staging.join("lock"), LOCK_TEXT).unwrap();
    fs::write(staging.join("archive/ethrex_storage_meta.json"), b"{}").unwrap();
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(staging.join("manifest"), manifest.trim()).unwrap();

    let result = succeeded(chain.download(&server, copy, &trusted));
    assert_eq!(result["block_number"], SNAPSHOT);
    assert_eq!(result["history_from"], 0);
    assert!(!staging.exists());
    let datadir = chain.path(copy);
    let mode = fs::metadata(&datadir).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    let contents = |dir: &Path| -> Vec<_> {
        tree(dir)
            .into_iter()
            .map(|(path, data)| (path.strip_prefix(dir).unwrap().to_owned(), data))
            .filter(|(path, _)| {
                let name = path.to_str().unwrap();
                let history = name.starts_with("chain_history/") && !name.ends_with(".tmp");
                history || ["ethrexdb.code", "metadata.json"].contains(&name)
            })
            .collect()
    };
    let (copied, original) = (contents(&datadir), contents(&chain.path("source")));
    let names = |files: &[(PathBuf, Vec<u8>)]| -> Vec<_> {
        files.iter().map(|(path, _)| path.clone()).collect()
    };
    assert_eq!(names(&copied), names(&original));
    assert!(copied == original, "history or bytecode differ");
    let record = read_storage_meta_checked(&datadir).unwrap().unwrap();
    assert_eq!(record.sync_mode.as_deref(), Some("snap"));
    // As it was, and the node keeps it.
    assert_eq!(record.data_epoch, None);
    catch_up(&chain).await;
    let record = read_storage_meta_checked(&datadir).unwrap().unwrap();
    assert_eq!(record.data_epoch, None);
}

/// Every way to store chunks gives the same files, whether they are downloaded or restored.
#[tokio::test(flavor = "multi_thread")]
async fn packed_snapshots_hold_the_same_files() {
    let chain = Fixture::new(TIP).await;
    let head = format!("{:#x}", chain.head().hash());
    fs::write(chain.path("key.pem"), SIGNING_KEY).unwrap();
    fs::set_permissions(chain.path("key.pem"), fs::Permissions::from_mode(0o600)).unwrap();
    let trusted = ["--block-hash", &head, "--trusted-key", TRUSTED_KEY];
    let (mut states, mut sizes) = (Vec::new(), Vec::new());
    for (format, version) in [("raw", 3), ("zstd", 4), ("columns", 4)] {
        let objects = format!("{format}-objects");
        let packed = chain.run(
            &[
                "pack-dir",
                "source",
                &objects,
                "--index",
                "--signing-key",
                "key.pem",
                "--format",
                format,
            ],
            &[],
        );
        assert!(packed.status.success(), "{}", text(&packed));
        let id = String::from_utf8(packed.stdout).unwrap();
        let bundle = fs::read(chain.path(&objects).join(id.trim())).unwrap();
        let bundle: serde_json::Value = serde_json::from_slice(&bundle).unwrap();
        assert_eq!(bundle["version"], version);
        assert_eq!(bundle["packing"].is_string(), version == 4);
        // New databases compress their bytecode, which older clients cannot read.
        assert_eq!(bundle["requires"], serde_json::json!(["code-slab-2"]));
        let all = tree(&chain.path(&objects));
        sizes.push(all.iter().map(|(_, data)| data.len()).sum::<usize>());

        let server = serve(chain.path(&objects));
        succeeded(chain.download(&server, format, &trusted));
        states.push(fs::read(chain.path(format).join("ethrexdb.dat")).unwrap());
        // Nor does an untrusted download see a difference.
        let rebuilt = format!("{format}-rebuilt");
        succeeded(chain.download(&server, &rebuilt, &trusted[..2]));
    }
    assert!(states[1] == states[0] && states[2] == states[0]);
    assert!(
        sizes[1] < sizes[0] / 10 && sizes[2] < sizes[0] / 10,
        "{sizes:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn packed_downloads_resume_and_refuse_wrong_objects() {
    let chain = Fixture::new(TAIL + 1).await;
    let trusted = format!("{:#x}", chain.head().hash());
    let anchor = ["--block-hash", trusted.as_str(), "--jobs", "1"];
    let packed = chain.run(&["pack-dir", "source", "objects", "--index"], &[]);
    assert!(packed.status.success(), "{}", text(&packed));
    let id = String::from_utf8(packed.stdout).unwrap().trim().to_owned();
    let objects = chain.path("objects");
    let read = |id: &str| -> serde_json::Value {
        serde_json::from_slice(&fs::read(objects.join(id)).unwrap()).unwrap()
    };
    let bundle = read(&id);
    let packing = read(bundle["packing"].as_str().unwrap());
    let last = packing["files"].as_array().unwrap().iter().rev();
    let last = last
        .flat_map(|file| file.as_array().unwrap())
        .next()
        .unwrap();
    let last = format!("/{}", last[0].as_str().unwrap());

    // Everything but one object arrives. The next run fetches that one only.
    let (dir, missing) = (objects.clone(), last.clone());
    let broken = respond(move |path| match path == missing {
        true => None,
        false => fs::read(dir.join(&path[1..])).ok(),
    });
    failed(chain.download(&broken, "copy", &anchor), "404");
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (dir, seen) = (objects.clone(), requests.clone());
    let server = respond(move |path| {
        seen.lock().unwrap().push(path.to_owned());
        fs::read(dir.join(&path[1..])).ok()
    });
    succeeded(chain.download(&server, "copy", &anchor));
    let requests = requests.lock().unwrap().clone();
    // The index, three manifests and the object.
    assert_eq!(requests.len(), 5, "{requests:?}");
    assert_eq!(requests.last(), Some(&last));

    // A server that changes an object cannot get past its hash.
    let (dir, changed) = (objects.clone(), last);
    let lying = respond(move |path| {
        let mut data = fs::read(dir.join(&path[1..])).ok()?;
        if path == changed {
            *data.last_mut()? ^= 1;
        }
        Some(data)
    });
    failed(chain.download(&lying, "other", &anchor), "corrupt data");
    assert!(!chain.path("other").exists());

    // An object that a manifest names, but that holds something else. No retry can help.
    let put = |value: &serde_json::Value| {
        let data = value.to_string();
        let id = hex::encode(Sha256::digest(&data));
        fs::write(objects.join(&id), data).unwrap();
        id
    };
    let wrong = [1u8, 2, 3];
    let object = hex::encode(Sha256::digest(wrong));
    fs::write(objects.join(&object), wrong).unwrap();
    let mut forged = packing.clone();
    forged["state"][0] = serde_json::json!([object, 3]);
    let mut other = bundle.clone();
    other["packing"] = put(&forged).into();
    let other = put(&other);
    let index = fs::read_to_string(objects.join("index.json")).unwrap();
    fs::write(objects.join("index.json"), index.replace(&id, &other)).unwrap();
    let discard = [&anchor[..], &["--discard-partial"]].concat();

    // Files that this version cannot read are refused before any of them is fetched.
    let mut newer = bundle;
    newer["requires"] = serde_json::json!(["code-slab-2", "state-7"]);
    let newer = put(&newer);
    let listed = index.replace(&id, &newer);
    let (dir, fetched) = (objects.clone(), Arc::new(std::sync::Mutex::new(Vec::new())));
    let seen = fetched.clone();
    let server = respond(move |path| {
        seen.lock().unwrap().push(path[1..].to_owned());
        match path {
            "/index.json" => Some(listed.clone().into_bytes()),
            _ => fs::read(dir.join(&path[1..])).ok(),
        }
    });
    failed(chain.download(&server, "newer", &anchor), "state-7");
    assert_eq!(*fetched.lock().unwrap(), ["index.json", newer.as_str()]);
    assert!(!chain.path("newer").exists());
    assert!(!chain.path(".ethrex-clone-download-newer").exists());

    let server = serve(objects.clone());
    failed(
        chain.download(&server, "other", &discard),
        "It was deleted and will be skipped",
    );
    assert!(!chain.path("other").exists());
    failed(chain.download(&server, "other", &anchor), "rejected");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signature_does_not_replace_the_state_root() {
    let chain = Fixture::new(TAIL + 1).await;
    let head = chain.head();
    let hash = format!("{:#x}", head.hash());
    let trusted = ["--block-hash", &hash, "--trusted-key", TRUSTED_KEY];
    let server = chain.forge("honest", async |_| {}).await;
    sign(&chain, "honest", 7);
    let deep = [&trusted[..], &["--deep-verify"]].concat();
    succeeded(chain.download(&server, "from-deep", &deep));
    let result = succeeded(chain.download(&server, "from-honest", &trusted));
    let record = read_storage_meta_checked(&chain.path("from-honest"));
    let epoch = record.unwrap().unwrap().data_epoch;
    assert_eq!(epoch.as_deref(), Some(COMPILED_DATA_EPOCH));
    // As signed, whatever the files say.
    assert_eq!(result["history_from"], 7);
    let wanted = [&trusted[..], &["--require-history-from", "6"]].concat();
    failed(
        chain.download(&server, "from-later", &wanted),
        "from block 7 on, not from 6",
    );

    let server = chain
        .forge("state", async |dir| {
            let path = dir.join("ethrexdb.dat");
            fs::remove_file(&path).unwrap();
            forge_state(&path, head);
        })
        .await;
    sign(&chain, "state", 0);
    let output = chain.download(&server, "from-state", &trusted);
    assert!(text(&output).contains("is invalid"), "{}", text(&output));
    failed(output, "state root");
    assert!(!chain.path("from-state").exists());

    // Nor is a wrong hash next to right accounts, which only spoils the roots of later blocks.
    let server = chain
        .forge("hashes", async |dir| forge_hash(&dir.join("ethrexdb.dat")))
        .await;
    sign(&chain, "hashes", 0);
    let output = chain.download(&server, "from-hashes", &deep);
    assert!(text(&output).contains("is invalid"), "{}", text(&output));
    failed(
        output,
        "a hash that is stored next to the accounts and slots is wrong",
    );
    assert!(!chain.path("from-hashes").exists());
    copy_tree(&chain.path("source"), &chain.path("spoiled"));
    forge_hash(&chain.path("spoiled/ethrexdb.dat"));
    let output = chain.run(&["pack-dir", "spoiled", "spoiled-objects"], &[]);
    failed(output, "wrong state data");

    // An unfinished rewind must not reach the new node either.
    let server = chain
        .forge("rewind", async |dir| {
            let store = Store::new(dir, EngineType::EthrexDbPureRust).unwrap();
            let header = chain.head().header.clone();
            store.begin_l2_rewind(1, &header).unwrap();
            store.shutdown().await.unwrap();
        })
        .await;
    sign(&chain, "rewind", 0);
    failed(
        chain.download(&server, "from-rewind", &trusted),
        "unfinished L2 rewind",
    );
    assert!(!chain.path("from-rewind").exists());
}

/// A wrong receipt is not something to sign.
#[tokio::test(flavor = "multi_thread")]
async fn only_checked_history_is_signed() {
    let chain = Fixture::new(TAIL + 1).await;
    fs::write(chain.path("key.pem"), SIGNING_KEY).unwrap();
    fs::set_permissions(chain.path("key.pem"), fs::Permissions::from_mode(0o600)).unwrap();
    let damage = async |number: usize| {
        let store = Store::new(chain.path("source"), EngineType::EthrexDbPureRust).unwrap();
        let hash = chain.blocks[number - 1].hash();
        let mut receipts = store.get_receipts_for_block(&hash).await.unwrap();
        receipts[0].cumulative_gas_used += 1;
        store.add_receipts(hash, receipts).await.unwrap();
        store.shutdown().await.unwrap();
    };
    let signatures = |objects: &str| {
        let files = fs::read_dir(chain.path(objects)).unwrap();
        let names = files.map(|file| file.unwrap().path());
        let found: Vec<_> = names
            .filter(|path| path.extension().is_some_and(|end| end == "sig"))
            .collect();
        found
    };
    damage(30).await;
    let args = ["--signing-key", "key.pem"];
    let packed = chain.run(&[&["pack-dir", "source", "old"], &args[..]].concat(), &[]);
    assert!(packed.status.success(), "{}", text(&packed));
    let signature = fs::read_to_string(&signatures("old")[0]).unwrap();
    let statement: serde_json::Value =
        serde_json::from_str(signature.lines().nth(1).unwrap()).unwrap();
    assert_eq!(statement["history_from"], 31);
    assert_eq!(statement["data_epoch"], serde_json::Value::Null);

    damage(SNAPSHOT).await;
    failed(
        chain.run(&[&["pack-dir", "source", "new"], &args[..]].concat(), &[]),
        "clients need the body and receipts",
    );
    assert!(signatures("new").is_empty());
}

/// A publisher can make mistakes, hold damaged files, or lose the key.
#[tokio::test(flavor = "multi_thread")]
async fn signed_files_are_checked_all_the_same() {
    let chain = Fixture::new(TAIL + 1).await;
    let hash = format!("{:#x}", chain.head().hash());
    let trusted = ["--block-hash", &hash, "--trusted-key", TRUSTED_KEY];
    let open = |dir: PathBuf| Store::new(dir, EngineType::EthrexDbPureRust).unwrap();
    // Only what surely contradicts the block is deleted.
    let refused = |server: &str, name: &str, reason: &str, sure: bool| {
        sign(&chain, name, 0);
        let destination = format!("from-{name}");
        let output = chain.download(server, &destination, &trusted);
        assert!(text(&output).contains(reason), "{name}: {}", text(&output));
        failed(output, if sure { "is invalid" } else { "was kept" });
        assert!(!chain.path(&destination).exists());
        let archive = format!(".ethrex-clone-download-{destination}/archive");
        assert_eq!(chain.path(&archive).exists(), !sure);
    };

    // A page that nobody owns. The accounts and slots are all right.
    let server = chain
        .forge("allocator", async |dir| {
            let path = dir.join("ethrexdb.dat");
            let mut file = fs::read(&path).unwrap();
            file.resize(file.len() + ethrexdb::PAGE_SIZE, 0);
            fs::write(&path, file).unwrap();
            let pages = fs::metadata(&path).unwrap().len() / ethrexdb::PAGE_SIZE as u64;
            forge_roots(&path, |root| {
                assert!(root.next_id < pages);
                root.next_id = pages;
            });
        })
        .await;
    refused(&server, "allocator", "is neither used nor free", false);

    let server = chain
        .forge("code", async |dir| {
            let path = dir.join("ethrexdb.code");
            let mut file = fs::read(&path).unwrap();
            let last = file.iter().rposition(|byte| *byte != 0).unwrap();
            file[last] ^= 1;
            fs::write(path, file).unwrap();
        })
        .await;
    refused(&server, "code", "odeSlab", false);

    let server = chain
        .forge("header", async |dir| {
            let store = open(dir);
            let mut header = chain.blocks[20].header.clone();
            header.gas_used += 1;
            store
                .add_block_header(chain.blocks[20].hash(), header)
                .await
                .unwrap();
            store.shutdown().await.unwrap();
        })
        .await;
    refused(&server, "header", "headers lead from genesis", false);

    let server = chain
        .forge("receipt", async |dir| {
            let store = open(dir);
            let hash = chain.blocks[29].hash();
            let mut receipts = store.get_receipts_for_block(&hash).await.unwrap();
            receipts[0].cumulative_gas_used += 1;
            store.add_receipts(hash, receipts).await.unwrap();
            store.shutdown().await.unwrap();
        })
        .await;
    refused(&server, "receipt", "it is good from 31 only", true);

    // What cannot fit this node is refused before the download.
    let server = chain.forge("other", async |_| {}).await;
    let early = |reason: &str| {
        failed(chain.download(&server, "from-other", &trusted), reason);
        assert!(!chain.path(".ethrex-clone-download-from-other").exists());
    };
    sign_as(&chain, "other", |statement| {
        statement["chain_config"]["pragueTime"] = 9_999_999_999u64.into();
    });
    early("another chain configuration");
    sign_as(&chain, "other", |statement| {
        statement["data_epoch"] = "older".into();
    });
    early("data epoch");
    // No epoch is fine, unless the node's settings ask for one.
    sign_as(&chain, "other", |statement| {
        statement["data_epoch"] = serde_json::Value::Null;
    });
    let args = [
        &[
            "download",
            &server,
            "from-other",
            "--network",
            "genesis.json",
        ][..],
        &["--max-age-days", "100000"],
        &trusted,
    ]
    .concat();
    let output = chain.run(&args, &[("ETHREX_DATA_EPOCH", COMPILED_DATA_EPOCH)]);
    failed(output, "data epoch");
    assert!(!chain.path(".ethrex-clone-download-from-other").exists());

    // The settings file counts as well, and the environment comes first, as for the node.
    fs::write(
        chain.path("ethrex.toml"),
        "[storage.self_heal]\ndata_epoch = \"from-file\"\n",
    )
    .unwrap();
    let with_file = |args: &[&str], epoch: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ethrex"));
        command
            .current_dir(chain.tmp.path())
            .env_clear()
            .env("HOME", chain.tmp.path())
            .env("ETHREXDB_IO_BACKEND", "posix")
            .args(["--config", "ethrex.toml", "clone"])
            .args(args);
        if let Some(epoch) = epoch {
            command.env("ETHREX_DATA_EPOCH", epoch);
        }
        command.output().unwrap()
    };
    failed(with_file(&args, None), "this node uses Some(\"from-file\")");
    let output = with_file(&args, Some("from-env"));
    failed(output, "this node uses Some(\"from-env\")");
    let common = &args[3..args.len() - 2];
    for (name, epoch) in [("from-file", None), ("from-env", Some("from-env"))] {
        let rebuild = [&["download", &server, name], common].concat();
        succeeded(with_file(&rebuild, epoch));
        let record = read_storage_meta_checked(&chain.path(name))
            .unwrap()
            .unwrap();
        assert_eq!(record.data_epoch.as_deref(), Some(name));
    }
    sign_as(&chain, "other", |statement| {
        statement["data_epoch"] = "from-file".into();
    });
    succeeded(with_file(&args, None));
    fs::remove_dir_all(chain.path("from-other")).unwrap();
    sign(&chain, "other", SNAPSHOT as u64 + 1);
    early("checked no history");
}

/// Too few file handles look like damaged files. The download must survive that at any point.
#[tokio::test(flavor = "multi_thread")]
async fn a_lack_of_file_handles_keeps_a_signed_download() {
    let chain = Fixture::new(TAIL + 1).await;
    let hash = format!("{:#x}", chain.head().hash());
    let server = chain.forge("honest", async |_| {}).await;
    sign(&chain, "honest", 0);
    let staging = chain.path(".ethrex-clone-download-copy");
    let mut failed_checks = 0;
    for limit in (12..1_024).step_by(4) {
        let output = Command::new("bash")
            .args(["-c", "ulimit -n $0 && exec \"$@\"", &limit.to_string()])
            .args([env!("CARGO_BIN_EXE_ethrex"), "clone", "download", &server])
            .args(["copy", "--network", "genesis.json", "--jobs", "1"])
            .args(["--max-age-days", "100000", "--block-hash", &hash])
            .args(["--trusted-key", TRUSTED_KEY])
            .current_dir(chain.tmp.path())
            .env("ETHREXDB_IO_BACKEND", "posix")
            .output()
            .unwrap();
        if output.status.success() {
            assert!(failed_checks > 0, "no limit made the checks fail");
            return;
        }
        let text = text(&output);
        assert!(!text.contains("is invalid"), "limit {limit}: {text}");
        assert!(!staging.join("rejected").exists(), "limit {limit}");
        failed_checks += usize::from(text.contains("but checking them failed"));
    }
    panic!("the download never succeeded");
}

/// Options that let a fresh node start from the snapshot at `server`.
fn auto(server: &str) -> Vec<String> {
    vec![
        format!("--snapshot.url={server}"),
        format!("--snapshot.key={TRUSTED_KEY}"),
    ]
}

/// The node's log without the picture that it starts with.
fn log(chain: &Fixture, datadir: &str) -> String {
    // The end can be half a character while the node writes.
    let text = fs::read(chain.path(&format!("{datadir}.log"))).unwrap();
    let text = String::from_utf8_lossy(&text);
    let lines = text.lines().filter(|line| !line.contains(['░', '▒']));
    lines.collect::<Vec<_>>().join("\n")
}

fn staging(chain: &Fixture, datadir: &str) -> PathBuf {
    chain.path(&format!("{datadir}/.ethrex-clone-download-chain-1729"))
}

/// The head that a stopped node's database holds.
fn stored_head(chain: &Fixture, datadir: &str) -> u64 {
    let store = Store::open_read_only(chain.path(&format!("{datadir}/chain-1729"))).unwrap();
    store.get_latest_block_number().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_node_starts_from_a_snapshot_by_default() {
    let chain = Fixture::recent(TIP).await;
    // The publisher does not vouch for the block, but a beacon node does.
    let server = chain.forge("honest", async |_| {}).await;
    sign_as(&chain, "honest", |statement| {
        statement["finalized"] = false.into();
    });
    let beacon = beacon(chain.genesis.timestamp, &chain.blocks);
    let args = [
        auto(&server),
        vec![format!("--snapshot.beacon-url={beacon}")],
    ]
    .concat();
    drop(start(&chain, "beacon-node", &args));
    assert_eq!(stored_head(&chain, "beacon-node"), SNAPSHOT as u64);

    // As a publisher makes it.
    fs::write(chain.path("key.pem"), SIGNING_KEY).unwrap();
    fs::set_permissions(chain.path("key.pem"), fs::Permissions::from_mode(0o600)).unwrap();
    let args = [
        "pack-dir",
        "source",
        "objects",
        "--index",
        "--signing-key",
        "key.pem",
    ];
    let packed = chain.run(&args, &[]);
    assert!(packed.status.success(), "{}", text(&packed));
    let server = serve(chain.path("objects"));
    // The operator had prepared the node's identity.
    let datadir = chain.path("node/chain-1729");
    fs::create_dir_all(&datadir).unwrap();
    fs::write(datadir.join("node.key"), [9; 32]).unwrap();
    catch_up_with(&chain, &auto(&server)).await;
    let found = log(&chain, "node");
    assert!(found.contains("starting from a snapshot"), "{found}");
    assert!(found.contains("started from a snapshot"), "{found}");
    assert_eq!(fs::read(datadir.join("node.key")).unwrap(), [9; 32]);
    assert!(!staging(&chain, "node").exists());

    // Now it has a database, and stays with it.
    drop(start(&chain, "node", &auto(&server)));
    let found = log(&chain, "node");
    assert!(found.contains("holds a database already"), "{found}");
    assert!(!found.contains("looking for a snapshot"), "{found}");
    assert!(stored_head(&chain, "node") >= SNAPSHOT as u64);
}

/// For the engine API, signed with its secret.
fn token(secret: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let encode = |data: &[u8]| -> String {
        let digits = data.chunks(3).flat_map(|part| {
            let bits = (0..3).fold(0, |bits, i| {
                bits << 8 | u32::from(*part.get(i).unwrap_or(&0))
            });
            (0..=part.len()).map(move |i| DIGITS[(bits >> (18 - 6 * i) & 63) as usize] as char)
        });
        digits.collect()
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let claims = format!(r#"{{"iat":{}}}"#, now.unwrap().as_secs());
    let header = encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let signed = format!("{header}.{}", encode(claims.as_bytes()));
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
    let signature = encode(ring::hmac::sign(&key, signed.as_bytes()).as_ref());
    format!("{signed}.{signature}")
}

/// While a node downloads a snapshot, its consensus client can sync, and it finds peers and fetches the blocks since
/// then. Nothing of that is executed before the snapshot is checked and in place. Then nobody is needed to
/// get to the head.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_prepares_its_start_during_the_download() {
    let chain = Fixture::recent(TIP).await;
    chain.forge("honest", async |_| {}).await;
    sign(&chain, "honest", 0);
    let secret = Bytes::from(vec![5; 32]);
    fs::write(chain.path("jwt.hex"), hex::encode(&secret)).unwrap();
    let hash = |number: usize| chain.blocks[number - 1].hash();
    let (peer, enode) = start(&chain, "peer", &["--syncmode=full".into()]);
    let update = async |port: u16, head| {
        let state = ForkChoiceState {
            head_block_hash: head,
            safe_block_hash: hash(SNAPSHOT),
            finalized_block_hash: hash(SNAPSHOT),
        };
        let client = EngineClient::new(&format!("http://127.0.0.1:{port}"), secret.clone());
        let answer = client.engine_forkchoice_updated_v3(state, None).await;
        answer.map(|answer| answer.payload_status.status)
    };
    // The last blocks only come from the consensus client.
    let last_of_peer = TIP - 2;
    let valid = PayloadValidationStatus::Valid;
    assert_eq!(update(peer.1, hash(last_of_peer)).await.unwrap(), valid);

    // The snapshot's files arrive once the test allows it.
    let (objects, log_file) = (chain.path("honest-objects"), chain.path("node.log"));
    let allowed = Arc::new(AtomicBool::new(false));
    let is_allowed = allowed.clone();
    let server = respond(move |path| {
        let has_begun = || {
            let log = fs::read(&log_file).unwrap_or_default();
            String::from_utf8_lossy(&log).contains("starting from a snapshot")
        };
        while has_begun() && !is_allowed.load(Relaxed) {
            std::thread::sleep(Duration::from_millis(20));
        }
        fs::read(objects.join(path.trim_start_matches('/'))).ok()
    });
    let (auth, http) = (free_port(), free_port());
    let args = [auto(&server), vec![format!("--bootnodes={enode}")]].concat();
    let until = async |what: &str, is_done: &dyn Fn(&str) -> bool| {
        let started = Instant::now();
        loop {
            let found = match chain.path("node.log").exists() {
                true => log(&chain, "node"),
                false => String::new(),
            };
            if is_done(&found) {
                return found;
            }
            assert!(started.elapsed().as_secs() < 90, "{what}:\n{found}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let node = std::thread::scope(|scope| {
        let node = scope.spawn(|| start_on(&chain, "node", &args, None, (auth, http)));
        let prepared = async {
            until("no engine API", &|log| {
                log.contains("Syncing the consensus client")
            })
            .await;
            assert!(
                TcpListener::bind(("127.0.0.1", http)).is_ok(),
                "only the engine API is open"
            );
            let syncing = PayloadValidationStatus::Syncing;
            let client = EngineClient::new(&format!("http://127.0.0.1:{auth}"), secret.clone());
            let send = async |block: Block| {
                let root = block.header.parent_beacon_block_root.unwrap();
                let payload = ExecutionPayload::from_block(block, None);
                let answer = client.engine_new_payload_v3(payload, vec![], root).await;
                answer.unwrap().status
            };
            // It has the parent of the first block, and its state. Not even that is executed, and nothing
            // is built on it. A block with a wrong state root gets no other answer.
            let first = chain.blocks[0].clone();
            let mut wrong = first.clone();
            wrong.header.state_root = H256::repeat_byte(1);
            wrong.header.hash = Default::default();
            assert_eq!(send(first.clone()).await, syncing);
            assert_eq!(send(wrong).await, syncing);
            let state = ForkChoiceState {
                head_block_hash: first.hash(),
                safe_block_hash: H256::zero(),
                finalized_block_hash: H256::zero(),
            };
            let attributes = PayloadAttributesV3 {
                timestamp: first.header.timestamp + 12,
                prev_randao: H256::zero(),
                suggested_fee_recipient: Address::repeat_byte(1),
                withdrawals: Some(vec![]),
                parent_beacon_block_root: Some(H256::zero()),
            };
            let answer = client
                .engine_forkchoice_updated_v3(state, Some(attributes))
                .await;
            let answer = answer.unwrap();
            assert_eq!(answer.payload_status.status, syncing);
            assert!(answer.payload_id.is_none());
            // The other methods of this port: what needs the state is refused, also in a batch.
            let ask = async |body: serde_json::Value| {
                let url = format!("http://127.0.0.1:{auth}");
                let request = reqwest::Client::new().post(url).bearer_auth(token(&secret));
                let answer = request.json(&body).send().await.unwrap();
                answer.json::<serde_json::Value>().await.unwrap()
            };
            let call = serde_json::json!({"to": Address::repeat_byte(0x42), "data": "0x"});
            let refused = [
                ("eth_call", serde_json::json!([call, "latest"])),
                ("eth_estimateGas", serde_json::json!([call])),
                ("eth_createAccessList", serde_json::json!([call, "latest"])),
                (
                    "eth_simulateV1",
                    serde_json::json!([{"blockStateCalls": [{"calls": [call]}]}, "latest"]),
                ),
                ("eth_callBundle", serde_json::json!([{}])),
                ("eth_getBalance", serde_json::json!([sender(), "latest"])),
                ("eth_sendRawTransaction", serde_json::json!(["0x00"])),
            ];
            let request = |id: usize, method: &str, params: &serde_json::Value| serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            let mut batch = Vec::new();
            for (id, (method, params)) in refused.iter().enumerate() {
                let request = request(id, method, params);
                let answer = ask(request.clone()).await;
                assert!(
                    answer["error"].to_string().contains("no state yet"),
                    "{method}: {answer}"
                );
                batch.push(request);
            }
            let answers = ask(batch.into()).await;
            let answers = answers.as_array().unwrap();
            assert_eq!(answers.len(), refused.len());
            assert!(
                answers
                    .iter()
                    .all(|a| a["error"].to_string().contains("no state yet")),
                "{answers:?}"
            );
            let none = serde_json::json!([]);
            let answer = ask(request(1, "eth_chainId", &none)).await;
            assert_eq!(answer["result"], "0x6c1");
            let answer = ask(request(1, "eth_syncing", &none)).await;
            assert!(answer["result"].is_object(), "{answer}");

            assert_eq!(update(auth, hash(last_of_peer)).await.unwrap(), syncing);
            until("no blocks", &|log| {
                log.contains("All blocks since the snapshot are there")
            })
            .await;
            for number in last_of_peer + 1..=TIP {
                assert_eq!(send(chain.blocks[number - 1].clone()).await, syncing);
            }
            assert_eq!(update(auth, hash(TIP)).await.unwrap(), syncing);
            let found = log(&chain, "node");
            assert!(!found.contains("Executing"), "{found}");
            assert!(!chain.path("node/chain-1729/ethrexdb.dat").exists());
        };
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(prepared));
        // Nobody else has the blocks any more.
        drop(peer);
        allowed.store(true, Relaxed);
        node.join().unwrap().0
    });
    let found = until("the node does not get to the head", &|log| {
        log.contains(&format!("Last block: {TIP} "))
    })
    .await;
    let place = |what: &str| {
        found
            .find(what)
            .unwrap_or_else(|| panic!("no {what}: {found}"))
    };
    assert!(place("started from a snapshot") < place("Blocks that were fetched meanwhile"));
    assert!(place("Blocks that were fetched meanwhile") < place("Executing"));
    assert!(found.contains("complete=true"), "{found}");
    assert!(found.contains("no peer download needed"), "{found}");
    assert!(!found.contains("the node has to do this check"), "{found}");
    let started = Instant::now();
    while update(auth, hash(TIP)).await.unwrap() != valid {
        assert!(started.elapsed().as_secs() < 60, "{}", log(&chain, "node"));
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    drop(node);
}

/// A node starts on files that were not checked completely. What would stop its start for ever is found
/// before.
#[tokio::test(flavor = "multi_thread")]
async fn what_a_start_needs_is_checked_before_it() {
    use ethrex_storage::{
        api::{
            StorageBackend,
            tables::{ACCOUNT_CODES, BODIES, CANONICAL_BLOCK_HASHES, CHAIN_DATA, MISC_VALUES},
        },
        backend::pure_rust_history::EthrexDbChainHistory,
        offline_import::HistoryArchive,
        store::encode_code,
    };
    let chain = Fixture::new(TAIL).await;
    let durable = (SNAPSHOT as u64, chain.head().hash());
    let damaged = |name: &str, table: &'static str, key: Vec<u8>| {
        let dir = chain.path(name);
        copy_tree(&chain.path("source"), &dir);
        let history = EthrexDbChainHistory::open(&dir, 1024 * 1024).unwrap();
        let mut tx = history.begin_write().unwrap();
        tx.delete(table, &key).unwrap();
        tx.commit().unwrap();
        history.flush().unwrap();
        dir
    };
    let tail = |dir: &Path| {
        let history = HistoryArchive::open(dir).unwrap();
        history
            .verify_replay_tail(durable)
            .map_err(|err| err.to_string())
    };
    let history = HistoryArchive::open(&chain.path("source")).unwrap();
    history.verify_replay_tail(durable).unwrap();
    assert!(
        history
            .verify_replay_tail((durable.0, H256::zero()))
            .is_err()
    );
    drop(history);
    let last = (TAIL as u64).to_le_bytes().to_vec();
    let dir = damaged("no-hash", CANONICAL_BLOCK_HASHES, last);
    assert!(tail(&dir).unwrap_err().contains("missing canonical hash"));
    let body = chain.blocks[SNAPSHOT].hash().encode_to_vec();
    let dir = damaged("no-body", BODIES, body);
    assert!(tail(&dir).unwrap_err().contains("missing body"));
    // Every start reads the number of the safe block.
    let history = EthrexDbChainHistory::open(&dir, 1024 * 1024).unwrap();
    let mut tx = history.begin_write().unwrap();
    tx.put(CHAIN_DATA, &3u8.encode_to_vec(), &[1, 2]).unwrap();
    tx.commit().unwrap();
    history.flush().unwrap();
    drop(history);
    let found = HistoryArchive::open(&dir).unwrap().verify_pointers();
    assert!(found.is_err());

    // Nor does one get past the mark of a reorg, or a damaged list of free pages.
    let dir = damaged("mark", BODIES, vec![1]);
    let history = EthrexDbChainHistory::open(&dir, 1024 * 1024).unwrap();
    let mut tx = history.begin_write().unwrap();
    tx.put(MISC_VALUES, b"deep_reorg_marker", &[1]).unwrap();
    tx.commit().unwrap();
    history.flush().unwrap();
    drop(history);
    let start = |dir: &Path| HistoryArchive::open(dir).unwrap().verify_start(dir);
    let found = start(&dir).unwrap_err().to_string();
    assert!(found.contains("deep_reorg_marker"), "{found}");
    let dir = damaged("free", BODIES, vec![1]);
    start(&dir).unwrap();
    forge_roots(&dir.join("ethrexdb.dat"), |root| {
        // Any page that is no list.
        root.free_list_head = root.physical_root;
    });
    let found = start(&dir).unwrap_err().to_string();
    assert!(found.contains("free-list"), "{found}");

    // Bytecode that no account has any more can come back, so all of it has to be right.
    let code = Code::from_parts_unchecked(H256::repeat_byte(5), &[1], vec![0u8; 1].into());
    let dir = damaged("code", BODIES, vec![1]);
    let intact = Store::new(&dir, EngineType::EthrexDbPureRust).unwrap();
    intact.check_structure().unwrap();
    intact.shutdown().await.unwrap();
    drop(intact);
    let history = EthrexDbChainHistory::open(&dir, 1024 * 1024).unwrap();
    let mut tx = history.begin_write().unwrap();
    tx.put(ACCOUNT_CODES, code.hash.as_bytes(), &encode_code(&code))
        .unwrap();
    tx.commit().unwrap();
    history.flush().unwrap();
    // Both hold the lock.
    drop((tx, history));
    let mounted = Store::open_read_only(&dir).unwrap();
    assert!(
        mounted
            .codes_in_history(&Default::default())
            .unwrap()
            .contains(&code.hash)
    );
    drop(mounted);
    let store = Store::new(&dir, EngineType::EthrexDbPureRust).unwrap();
    let found = store.check_structure().unwrap_err().to_string();
    assert!(found.contains("invalid bytecode"), "{found}");
    store.shutdown().await.unwrap();
    drop(store);

    // Claimed history has to be there, also below the earliest block that the database names.
    let dir = damaged("gap", BODIES, chain.blocks[9].hash().encode_to_vec());
    let store = Store::new(&dir, EngineType::EthrexDbPureRust).unwrap();
    store.update_earliest_block_number(20).await.unwrap();
    store
        .check_history_to(durable.0, durable.1, Some(11))
        .unwrap();
    let missing = store.check_history_to(durable.0, durable.1, Some(1));
    assert!(missing.unwrap_err().to_string().contains("block 10"));
    store.shutdown().await.unwrap();
}

/// Every reason not to clone ends in a node with snap sync, an empty chain and no leftovers.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_cannot_clone_uses_snap_sync() {
    let chain = Fixture::recent(TAIL + 1).await;
    let server = chain.forge("honest", async |_| {}).await;
    let check = |name: &str, args: &[String], reason: &str| {
        // Running and answering.
        drop(start(&chain, name, args));
        let found = log(&chain, name);
        assert!(
            reason.split('|').any(|reason| found.contains(reason)),
            "{name}: {found}"
        );
        assert!(
            !found.contains("started from a snapshot"),
            "{name}: {found}"
        );
        assert!(!staging(&chain, name).exists(), "{name}");
        assert_eq!(stored_head(&chain, name), 0, "{name}");
    };
    let with = |extra: &str| [auto(&server), vec![extra.to_owned()]].concat();

    check("unset", &[], "no trusted snapshot source is configured");
    check(
        "half",
        &auto(&server)[..1],
        "--snapshot.url needs --snapshot.key",
    );
    check("trustless", &with("--trustless"), "--trustless is set");
    check("unsigned", &auto(&server), "no signature");
    sign(&chain, "honest", 0);
    let other = [
        format!("--snapshot.url={server}"),
        format!("--snapshot.key={}", "11".repeat(32)),
    ];
    check("other-key", &other, "not signed with");
    check(
        "no-key",
        &[other[0].clone(), "--snapshot.key=no".into()],
        "Ed25519",
    );
    check(
        "slow",
        &with("--snapshot.snap-sync-seconds=0"),
        "not clearly faster",
    );
    check("snap", &with("--syncmode=snap"), "snap");
    assert!(!log(&chain, "snap").contains("--syncmode auto"));
    // Nothing listens there.
    let gone = free_port();
    let gone = format!("http://127.0.0.1:{gone}");
    check("gone", &auto(&gone), "read the snapshot index");
    let wrong = beacon(chain.genesis.timestamp, &chain.blocks[1..]);
    let wrong = with(&format!("--snapshot.beacon-url={wrong}"));
    check("fork", &wrong, "no snapshot that can be used");

    for (name, reason) in [
        ("chain_config", "no snapshot that can be used"),
        ("data_epoch", "no snapshot that can be used"),
        ("finalized", "no snapshot that can be used"),
    ] {
        sign_as(&chain, "honest", |statement| match name {
            "chain_config" => statement[name]["pragueTime"] = 9_999_999_999u64.into(),
            "data_epoch" => statement[name] = "older".into(),
            _ => statement[name] = false.into(),
        });
        check(name, &auto(&server), reason);
    }

    // Failures after the decision to clone.
    sign(&chain, "honest", 0);
    let objects = chain.path("honest-objects");
    let largest = fs::read_dir(&objects)
        .unwrap()
        .map(|file| file.unwrap())
        .max_by_key(|file| file.metadata().unwrap().len())
        .unwrap();
    let missing = format!("/{}", largest.file_name().to_str().unwrap());
    let partial =
        respond(move |path| (path != missing).then(|| fs::read(objects.join(&path[1..])).ok())?);
    check("partial", &auto(&partial), "404");
    let forged = chain
        .forge("state", async |dir| {
            let path = dir.join("ethrexdb.dat");
            fs::remove_file(&path).unwrap();
            forge_state(&path, chain.head());
        })
        .await;
    sign(&chain, "state", 0);
    // On a busy machine the check of the state ends after the start. Then the node finds it, deletes the
    // state and starts again.
    let (node, _) = start(&chain, "wrong-state", &auto(&forged));
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let found = log(&chain, "wrong-state");
        let is_replaced = found.contains("Deleting the downloaded state")
            && found.contains("the accounts give the state root")
            && found.matches("Auth-RPC server listening on").count() == 2;
        if found.contains("trusted state root") || is_replaced {
            break;
        }
        assert!(Instant::now() < deadline, "{found}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(node);
    assert!(!staging(&chain, "wrong-state").exists());
    assert_eq!(stored_head(&chain, "wrong-state"), 0);

    // A datadir with a directory in it is not one that this may replace.
    fs::create_dir_all(chain.path("full/chain-1729/mine")).unwrap();
    check("full", &auto(&server), "or something else");
    assert!(chain.path("full/chain-1729/mine").exists());
    // An unfinished manual download is left alone.
    let manual = staging(&chain, "manual");
    fs::create_dir_all(&manual).unwrap();
    fs::set_permissions(&manual, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(manual.join("node.key"), "mine").unwrap();
    for name in ["manifest", "auto"] {
        fs::write(manual.join(name), "mine").unwrap();
        fs::remove_dir_all(chain.path("manual/chain-1729")).ok();
        drop(start(&chain, "manual", &auto(&server)));
        assert!(log(&chain, "manual").contains("is in the way"));
        assert_eq!(fs::read(manual.join("node.key")).unwrap(), b"mine");
    }
    // What the startup refuses is refused before a download.
    let refused = chain.path("rollup/chain-1729");
    fs::create_dir_all(&refused).unwrap();
    fs::write(refused.join("rollup_store.sqlite"), "").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ethrex"))
        .current_dir(chain.tmp.path())
        .env_clear()
        .env("HOME", chain.tmp.path())
        .args(["--network", "genesis.json", "--datadir", "rollup"])
        .args(["--authrpc.jwtsecret", "jwt.hex", "--p2p.addr", "127.0.0.1"])
        .args(
            ["authrpc", "http", "p2p", "discovery"].map(|n| format!("--{n}.port={}", free_port())),
        )
        .args(auto(&server))
        .output()
        .unwrap();
    failed(output.clone(), "L2");
    assert!(!text(&output).contains("looking for a snapshot"));
    assert_eq!(fs::read_dir(refused).unwrap().count(), 2);

    // Servers that accept requests and never answer do not hold the node.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", silent.local_addr().unwrap());
    let started = Instant::now();
    check("silent", &auto(&address), "out of time|timed out");
    let beacon = with(&format!("--snapshot.beacon-url={address}"));
    check("silent-beacon", &beacon, "snap sync");
    assert!(
        started.elapsed() < Duration::from_secs(40),
        "{:?}",
        started.elapsed()
    );
}

/// Old snapshots are not used, however fast they are.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_does_not_start_from_an_old_snapshot() {
    let chain = Fixture::new(TAIL + 1).await;
    let server = chain.forge("honest", async |_| {}).await;
    sign(&chain, "honest", 0);
    drop(start(&chain, "old", &auto(&server)));
    let found = log(&chain, "old");
    assert!(found.contains("at most 24 are allowed"), "{found}");
    assert_eq!(stored_head(&chain, "old"), 0);
    let args = [auto(&server), vec!["--snapshot.max-age=1000000".into()]].concat();
    // Old enough that catching up takes longer than any snap sync.
    drop(start(&chain, "older", &args));
    assert!(log(&chain, "older").contains("not clearly faster"));
}

/// An answer that calls a block invalid names its last valid ancestor. That is not known yet.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_called_invalid_on_an_unverified_state() {
    use serde_json::json;
    let chain = Fixture::recent(TAIL + 1).await;
    let server = chain.forge("honest", async |_| {}).await;
    sign(&chain, "honest", 0);
    let secret = [5; 32];
    fs::write(chain.path("jwt.hex"), hex::encode(secret)).unwrap();
    let (node, _) = start(&chain, "node", &auto(&server));
    let new_payload = async |block: &Block| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::default(),
            &json!({"iat": now.unwrap().as_secs()}),
            &jsonwebtoken::EncodingKey::from_secret(&secret),
        );
        let payload = ethrex_rpc::types::payload::ExecutionPayload::from_block(block.clone(), None);
        let params = json!([payload, [], block.header.parent_beacon_block_root]);
        let request =
            json!({"jsonrpc": "2.0", "id": 1, "method": "engine_newPayloadV3", "params": params});
        let client = reqwest::Client::new().post(format!("http://127.0.0.1:{}", node.1));
        let response = client
            .bearer_auth(token.unwrap())
            .json(&request)
            .send()
            .await;
        let answer: serde_json::Value = response.unwrap().json().await.unwrap();
        answer
    };
    let child = &chain.blocks[SNAPSHOT];
    let mut wrong = child.clone();
    wrong.header.state_root = H256::repeat_byte(1);
    wrong.header.hash = Default::default();
    for _ in 0..2 {
        let answer = new_payload(&wrong).await;
        assert!(answer["error"].is_object(), "{answer}");
        assert!(answer["result"].is_null(), "{answer}");
    }
    let answer = new_payload(child).await;
    assert_eq!(answer["result"]["status"], "SYNCING", "{answer}");
    assert!(answer["result"]["latestValidHash"].is_null(), "{answer}");
}

/// Every record of the history is read, also those that nothing else looks at.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_history_record_is_found() {
    let chain = Fixture::new(TAIL + 1).await;
    copy_tree(&chain.path("source"), &chain.path("damaged"));
    let check = |dir: &str| {
        let store = Store::new(chain.path(dir), EngineType::EthrexDbPureRust)?;
        store.check_structure()
    };
    check("source").unwrap();
    let history = chain.path("damaged/chain_history");
    let file = fs::read_dir(&history).unwrap().map(|e| e.unwrap().path());
    let file = file.max_by_key(|path| fs::metadata(path).unwrap().len());
    let file = file.unwrap();
    // The node has read them before, so its caches still have the right ones.
    let store = Store::new(chain.path("damaged"), EngineType::EthrexDbPureRust).unwrap();
    for block in &chain.blocks[..SNAPSHOT] {
        store.get_receipts_for_block(&block.hash()).await.unwrap();
        store.get_block_body_by_hash(block.hash()).await.unwrap();
    }
    store.check_structure().unwrap();
    let disk = fs::File::options().read(true).write(true).open(&file);
    let (disk, length) = (disk.unwrap(), fs::metadata(&file).unwrap().len());
    let mut found = 0;
    for at in (length / 8..length).step_by(length as usize / 16) {
        let mut old = [0];
        disk.read_exact_at(&mut old, at).unwrap();
        disk.write_all_at(&[old[0] ^ 1], at).unwrap();
        let result = store.check_structure();
        assert!(!result.as_ref().is_err_and(|err| err.is_local_failure()));
        found += usize::from(result.is_err());
        disk.write_all_at(&old, at).unwrap();
    }
    store.check_structure().unwrap();
    // A file that cannot be read for now is another matter.
    let index = fs::read_dir(&history).unwrap().map(|e| e.unwrap().path());
    let index = index.filter(|path| {
        path.extension()
            .is_some_and(|end| end == "dat" || end == "sst")
    });
    let index: Vec<_> = index.collect();
    let mode = |bits| {
        for path in &index {
            fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
        }
    };
    let reopened = {
        store.shutdown().await.unwrap();
        drop(store);
        Store::new(chain.path("damaged"), EngineType::EthrexDbPureRust).unwrap()
    };
    mode(0o000);
    let result = reopened.check_structure();
    mode(0o600);
    if let Err(err) = result {
        assert!(err.is_local_failure(), "{err}");
    }
    reopened.check_structure().unwrap();
    println!("{}: {found} damaged bytes found", file.display());
    assert!(found > 0);
}

/// A database without a record is left alone, unless its operator asks for the checks. It is never
/// deleted.
#[tokio::test(flavor = "multi_thread")]
async fn an_older_database_is_verified_on_request() {
    let chain = Fixture::recent(TIP).await;
    let server = chain.forge("honest", async |_| {}).await;
    sign(&chain, "honest", 0);
    let ask = ["--verify-database".to_owned()];
    drop(start(&chain, "node", &auto(&server)));
    let datadir = chain.path("node/chain-1729");
    let record = |datadir: &Path| Verification::read(datadir).unwrap();
    fs::remove_file(datadir.join("verification.json")).unwrap();
    // Another one is wrong.
    copy_tree(&chain.path("node"), &chain.path("wrong"));
    let wrong = chain.path("wrong/chain-1729");
    for name in ["ethrexdb.dat", "ethrexdb.dat.lidx", "ethrexdb.dat.hotpages"] {
        let _ = fs::remove_file(wrong.join(name));
    }
    forge_state(&wrong.join("ethrexdb.dat"), &chain.blocks[SNAPSHOT - 1]);

    drop(start(&chain, "node", &[]));
    assert_eq!(record(&datadir), None);
    // Nor can it be asked for once a snap sync has begun to replace the database.
    copy_tree(&chain.path("node"), &chain.path("replaced"));
    let replaced = chain.path("replaced/chain-1729");
    let store = Store::new(&replaced, EngineType::EthrexDbPureRust).unwrap();
    store
        .invalidate_flatkeyvalue_for_snap_recovery()
        .await
        .unwrap();
    store.shutdown().await.unwrap();
    drop(store);
    failed(run_node(&chain, "replaced", &ask), "has begun to replace");
    assert_eq!(record(&replaced), None);
    assert!(!Verification::is_requested(&replaced).unwrap());
    // A reorg can replace the block, as long as that is not final.
    copy_tree(&chain.path("node"), &chain.path("reorged"));
    let reorged = chain.path("reorged/chain-1729");
    let mut header = chain.blocks[SNAPSHOT - 1].header.clone();
    header.gas_limit += 1;
    let old = H256(keccak(header.encode_to_vec()).0);
    Verification::new(Method::Existing, &header, old)
        .write(&reorged)
        .unwrap();
    // The checks notice it themselves, and go on with the other block.
    copy_tree(&chain.path("reorged"), &chain.path("noticed"));
    let noticed = chain.path("noticed/chain-1729");
    let old_id = record(&noticed).unwrap().id;
    let store = Store::new(&noticed, EngineType::EthrexDbPureRust).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    // Trouble with the record is no fault of the database.
    let in_the_way = noticed.join("verification.json.tmp");
    fs::create_dir(&in_the_way).unwrap();
    let checks = tokio::spawn(ethrex::verification::run(store.clone(), cancel.clone()));
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert!(!checks.is_finished() && record(&noticed).unwrap().id == old_id);
    fs::remove_dir(&in_the_way).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while record(&noticed).is_some_and(|r| r.id == old_id || r.passed.is_empty()) {
        assert!(Instant::now() < deadline && !checks.is_finished());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    cancel.cancel();
    checks.await.unwrap().unwrap();
    let now = record(&noticed).unwrap();
    assert_eq!(
        chain.blocks[now.block_number as usize - 1].hash(),
        now.block_hash
    );
    assert_eq!(now.failed, None);
    drop(store);
    let store = Store::new(&reorged, EngineType::EthrexDbPureRust).unwrap();
    // A check of the replaced block that ends only now says nothing.
    let replaced_block = record(&reorged).unwrap();
    assert_eq!(
        store
            .note_check(&replaced_block, Err("wrong root"))
            .await
            .unwrap(),
        None
    );
    let last = (Check::Anchor, TIP as u64, chain.head().hash());
    assert!(record(&reorged).unwrap().failed.is_none());
    assert!(store.verify_after_reorg().await.unwrap());
    assert_eq!(
        store.note_check(&replaced_block, Ok(last)).await.unwrap(),
        None
    );
    assert!(!store.verify_after_reorg().await.unwrap());
    assert!(record(&reorged).is_some_and(|r| {
        chain.blocks[r.block_number as usize - 1].hash() == r.block_hash && r.passed.is_empty()
    }));
    let block_now = record(&reorged).unwrap();
    assert_eq!(
        store
            .note_check(&block_now, Err("wrong root"))
            .await
            .unwrap(),
        Some(false)
    );
    assert!(record(&reorged).unwrap().failed.is_some());
    drop(store);
    // Nor does an L2 import into it.
    fs::write(chain.path("none.rlp"), "").unwrap();
    for command in ["import", "import-bench"] {
        let args = [command, "--l2", "none.rlp"].map(String::from);
        failed(run_node(&chain, "reorged", &args), "An L2 neither uses");
    }
    // If the database cannot tell its canonical block, that is an end too, and not a wait for ever.
    copy_tree(&chain.path("node"), &chain.path("unreadable"));
    let unreadable = chain.path("unreadable/chain-1729");
    let header = &chain.blocks[1].header;
    Verification::new(Method::Existing, header, chain.blocks[1].hash())
        .write(&unreadable)
        .unwrap();
    let store = Store::new(&unreadable, EngineType::EthrexDbPureRust).unwrap();
    store.shutdown().await.unwrap();
    drop(store);
    {
        use ethrex_storage::{
            api::{StorageBackend, tables::CANONICAL_BLOCK_HASHES},
            backend::pure_rust_history::EthrexDbChainHistory,
        };
        let history = EthrexDbChainHistory::open(&unreadable, 1024 * 1024).unwrap();
        let mut tx = history.begin_write().unwrap();
        tx.put(
            CANONICAL_BLOCK_HASHES,
            &header.number.to_le_bytes(),
            b"no hash",
        )
        .unwrap();
        tx.commit().unwrap();
        history.flush().unwrap();
    }
    let store = Store::new(&unreadable, EngineType::EthrexDbPureRust).unwrap();
    // If it cannot tell which block is canonical, a check that passed does not count, and one that failed does.
    copy_tree(&chain.path("unreadable"), &chain.path("unsure"));
    let unsure = chain.path("unsure/chain-1729");
    {
        let store = Store::new(&unsure, EngineType::EthrexDbPureRust).unwrap();
        let before = store.verification_gate().record().unwrap();
        let passed = Ok((Check::State, header.number, before.block_hash));
        assert_eq!(store.note_check(&before, passed).await.unwrap(), None);
        let failed = store.note_check(&before, Err("wrong root")).await;
        assert_eq!(failed.unwrap(), Some(false));
        let now = record(&unsure).unwrap();
        assert!(now.failed.is_some() && now.passed.is_empty());
    }
    // It does not end before that is recorded either.
    let in_the_way = unreadable.join("verification.json.tmp");
    fs::create_dir(&in_the_way).unwrap();
    let checks = tokio::spawn(ethrex::verification::run(store.clone(), Default::default()));
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert!(!checks.is_finished() && record(&unreadable).unwrap().failed.is_none());
    // From here on it does nothing else, such as to look for a reorg, which needs this lock.
    let guard = store.lock_fcu().await;
    fs::remove_dir(&in_the_way).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(60), checks).await;
    drop(guard);
    let reason = ended.unwrap().unwrap().unwrap_err();
    assert!(reason.contains("cannot be read"), "{reason}");
    assert!(record(&unreadable).unwrap().failed.is_some());
    drop(store);
    // While one waits for the checks, no snap sync begins.
    copy_tree(&chain.path("node"), &chain.path("asked"));
    let store = Store::new(chain.path("asked/chain-1729"), EngineType::EthrexDbPureRust).unwrap();
    assert!(store.verify_existing(false).await.unwrap().is_some());
    let refused = store.invalidate_flatkeyvalue_for_snap_recovery().await;
    assert!(
        refused
            .unwrap_err()
            .to_string()
            .contains("asked for its verification")
    );
    assert!(!store.is_snap_recovery_in_progress().unwrap());
    drop(store);
    // Starts that failed before that was asked for do not make this one delete it. A new database
    // would have no record.
    copy_tree(&chain.path("node"), &chain.path("crashed"));
    let crashed = chain.path("crashed/chain-1729");
    fs::write(
        crashed.join(BOOT_FAILURES_FILENAME),
        r#"{"consecutive_failures": 9, "last_failure_unix": 1}"#,
    )
    .unwrap();
    drop(start(&chain, "crashed", &ask));
    assert!(record(&crashed).is_some_and(|r| r.method == Method::Existing && r.failed.is_none()));
    // A chain whose state on disk is still the one of genesis has something to verify too.
    let store = Store::new(chain.path("short"), EngineType::EthrexDbPureRust);
    let mut store = store.unwrap();
    store
        .add_initial_state(chain.genesis.clone())
        .await
        .unwrap();
    assert_eq!(store.verify_existing(false).await.unwrap(), None);
    let mut short = Vec::new();
    extend(&store, &mut short, 3).await;
    assert_eq!(store.verify_existing(false).await.unwrap(), Some(0));
    store.shutdown().await.unwrap();
    drop(store);
    // Nothing that passed before a reorg counts after it, also if the block is back before anyone looks.
    let back = chain.path("back");
    let mut store = Store::new(&back, EngineType::EthrexDbPureRust).unwrap();
    store
        .add_initial_state(chain.genesis.clone())
        .await
        .unwrap();
    store.shutdown().await.unwrap();
    drop(store);
    let own = &short[2];
    Verification::new(Method::Existing, &own.header, own.hash())
        .write(&back)
        .unwrap();
    let mut store = Store::new(&back, EngineType::EthrexDbPureRust).unwrap();
    // This also loads the settings of the chain.
    store
        .add_initial_state(chain.genesis.clone())
        .await
        .unwrap();
    let blockchain = Blockchain::default_with_store(store.clone());
    for block in &short {
        blockchain.add_block(block.clone()).unwrap();
        let (number, hash) = (block.header.number, block.hash());
        store
            .forkchoice_update(vec![(number, hash)], number, hash, None, None)
            .await
            .unwrap();
    }
    assert!(!store.verify_after_reorg().await.unwrap());
    let before = store.verification_gate().record().unwrap();
    assert_eq!(before.block_hash, own.hash());
    for check in [Check::State, Check::Structure, Check::Execution] {
        let result = Ok((check, 3, own.hash()));
        assert_eq!(
            store.note_check(&before, result).await.unwrap(),
            Some(false)
        );
    }
    for head in [&short[1], own] {
        let (number, hash) = (head.header.number, head.hash());
        store
            .forkchoice_update(vec![(number, hash)], number, hash, None, None)
            .await
            .unwrap();
        let canonical = store.get_canonical_block_hash_sync(3).unwrap();
        assert_eq!(canonical.is_some(), number == 3);
    }
    let last = Ok((Check::Anchor, 3, own.hash()));
    assert_eq!(store.note_check(&before, last).await.unwrap(), None);
    assert!(store.verification_gate().is_closed());
    let after = store.verification_gate().record().unwrap();
    assert!(after.block_hash == own.hash() && after.id != before.id && after.passed.is_empty());
    // A start knows nothing of a reorg before it, so it counts nothing either.
    let result = Ok((Check::State, 3, own.hash()));
    assert_eq!(store.note_check(&after, result).await.unwrap(), Some(false));
    assert!(record(&back).unwrap().has_passed(Check::State));
    store.shutdown().await.unwrap();
    drop((blockchain, store));
    let store = Store::new(&back, EngineType::EthrexDbPureRust).unwrap();
    assert!(
        !store
            .verification_gate()
            .record()
            .unwrap()
            .has_passed(Check::State)
    );
    drop(store);
    // Also if the start has to go back to genesis, because it cannot execute the blocks again.
    let stuck = chain.path("stuck/chain-1729");
    fs::create_dir(chain.path("stuck")).unwrap();
    copy_tree(&chain.path("short"), &stuck);
    fs::remove_file(stuck.join("verification.json")).unwrap();
    {
        use ethrex_storage::{
            api::{StorageBackend, tables::BODIES},
            backend::pure_rust_history::EthrexDbChainHistory,
        };
        let history = EthrexDbChainHistory::open(&stuck, 1024 * 1024).unwrap();
        let mut tx = history.begin_write().unwrap();
        for block in &short {
            tx.delete(BODIES, &block.hash().encode_to_vec()).unwrap();
        }
        tx.commit().unwrap();
        history.flush().unwrap();
    }
    // Nor if that start fails before it can write the record, and the next one is not asked again.
    // The request is there first, or the start would refuse the directory in the way before it notes one.
    Verification::request(&stuck).unwrap();
    fs::create_dir(stuck.join("verification.json.tmp")).unwrap();
    failed(run_node(&chain, "stuck", &ask), "verification.json");
    assert!(Verification::protects(&stuck).unwrap());
    fs::remove_dir(stuck.join("verification.json.tmp")).unwrap();
    drop(start(&chain, "stuck", &[]));
    assert!(!Verification::is_requested(&stuck).unwrap());
    // Nor if it fails because of a setting, which comes before anything is opened.
    copy_tree(&chain.path("node"), &chain.path("setting"));
    let args = [ask[0].clone(), "--nat.extip=nowhere".into()];
    failed(run_node(&chain, "setting", &args), "nat.extip");
    assert!(Verification::is_requested(&chain.path("setting/chain-1729")).unwrap());
    // Someone's file by that name is neither taken for a request nor deleted.
    copy_tree(&chain.path("node"), &chain.path("named"));
    let mine = chain.path("named/chain-1729/verification.request");
    fs::write(&mine, "mine").unwrap();
    for args in [&[][..], &ask[..]] {
        failed(run_node(&chain, "named", args), "is not a file of ethrex");
        assert_eq!(fs::read(&mine).unwrap(), b"mine");
    }
    assert_eq!(record(&chain.path("named/chain-1729")), None);
    fs::remove_file(&mine).unwrap();
    let mine = chain.path("named/chain-1729/verification.json.tmp");
    fs::write(&mine, "mine").unwrap();
    failed(run_node(&chain, "named", &ask), "is in the way");
    assert_eq!(fs::read(&mine).unwrap(), b"mine");
    // Nothing prepares another way to sync than the one it uses until then.
    copy_tree(&chain.path("node"), &chain.path("witness"));
    let args = [ask[0].clone(), "--syncmode=witness".into()];
    drop(start(&chain, "witness", &args));
    let found = log(&chain, "witness");
    assert!(
        !found.contains("Instant Sync (--syncmode witness) enabled"),
        "{found}"
    );
    assert!(record(&chain.path("witness/chain-1729")).is_some());
    // An L2 could not use its database any more.
    copy_tree(&chain.path("node"), &chain.path("rollup"));
    let rollup = chain.path("rollup/chain-1729");
    fs::create_dir(rollup.join("rollup_store")).unwrap();
    failed(run_node(&chain, "rollup", &ask), "belongs to an L2");
    assert!(!Verification::is_requested(&rollup).unwrap());
    // Also not if it is about to be moved.
    let old = chain.path("old-rollup");
    copy_tree(&rollup, &old);
    failed(run_node(&chain, "old-rollup", &ask), "belongs to an L2");
    assert!(!Verification::is_requested(&old).unwrap() && !old.join("chain-1729").exists());
    // Half of a database that was being moved does not start without the other half, which has the request.
    copy_tree(&chain.path("node"), &chain.path("half"));
    fs::write(chain.path("half/verification.request"), "").unwrap();
    fs::write(
        chain.path("half/.ethrex_migration_in_progress"),
        "target=chain-1729\n",
    )
    .unwrap();
    failed(
        run_node(&chain, "half/chain-1729", &[]),
        "interrupted datadir migration",
    );
    assert!(!chain.path("half/chain-1729/chain-1729").exists());
    // Nor if it was being moved further down.
    copy_tree(&chain.path("node"), &chain.path("down"));
    fs::write(
        chain.path("down/chain-1729/.ethrex_migration_in_progress"),
        "target=chain-1729\n",
    )
    .unwrap();
    failed(
        run_node(&chain, "down", &[]),
        "interrupted datadir migration",
    );
    // Nor does it matter if the head is behind the state, or missing. The start ends after the request here.
    for (name, head) in [("behind", Some(0u64)), ("headless", None)] {
        copy_tree(&chain.path("node"), &chain.path(name));
        let datadir = chain.path(name).join("chain-1729");
        {
            use ethrex_storage::{
                api::{StorageBackend, tables::CHAIN_DATA},
                backend::pure_rust_history::EthrexDbChainHistory,
            };
            let history = EthrexDbChainHistory::open(&datadir, 1024 * 1024).unwrap();
            let mut tx = history.begin_write().unwrap();
            let latest = 4u8.encode_to_vec();
            match head {
                Some(head) => tx.put(CHAIN_DATA, &latest, &head.to_le_bytes()).unwrap(),
                None => tx.delete(CHAIN_DATA, &latest).unwrap(),
            }
            tx.commit().unwrap();
            history.flush().unwrap();
        }
        assert!(
            ethrex::verification::request_if_needed(&datadir).unwrap(),
            "{name}"
        );
        assert!(Verification::protects(&datadir).unwrap(), "{name}");
        if head.is_some() {
            drop(start(&chain, name, &[]));
            assert!(record(&datadir).is_some_and(|r| r.method == Method::Existing));
        }
    }
    // A database that is moved into the directory of its network first takes the request along.
    copy_tree(&chain.path("short"), &chain.path("moved"));
    fs::remove_file(chain.path("moved/verification.json")).unwrap();
    drop(start(&chain, "moved", &ask));
    assert!(record(&chain.path("moved/chain-1729")).is_some_and(|r| r.method == Method::Existing));
    assert!(!Verification::is_requested(&chain.path("moved")).unwrap());
    assert!(!Verification::is_requested(&chain.path("moved/chain-1729")).unwrap());
    assert!(record(&stuck).is_some_and(|r| r.method == Method::Existing && r.block_number == 0));
    assert_eq!(stored_head(&chain, "stuck"), 0);
    // It answers VALID only after all checks have passed, see there.
    catch_up_with(&chain, &ask).await;
    assert!(record(&datadir).is_some_and(|r| r.method == Method::Existing && r.is_verified()));
    // That was once.
    drop(start(&chain, "node", &ask));
    assert!(log(&chain, "node").contains("is verified already"));

    // A record that cannot be written says nothing about the database, however often that happens.
    copy_tree(&chain.path("wrong"), &chain.path("blocked"));
    let blocked = chain.path("blocked/chain-1729");
    // A killed node may have left the file.
    let _ = fs::remove_file(blocked.join("verification.json.tmp"));
    fs::create_dir(blocked.join("verification.json.tmp")).unwrap();
    let before = fs::read(blocked.join("ethrexdb.dat")).unwrap();
    for _ in 0..5 {
        failed(run_node(&chain, "blocked", &ask), "verification.json");
        assert!(blocked.join("ethrexdb.dat").exists());
    }
    assert_eq!(
        fs::read(blocked.join("ethrexdb.dat")).unwrap().len(),
        before.len()
    );
    let both = ["--dev".to_owned(), "--verify-database".to_owned()];
    failed(
        run_node(&chain, "blocked", &both),
        "cannot be used with --dev",
    );

    let (mut node, _) = start(&chain, "wrong", &ask);
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = node.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "{}", log(&chain, "wrong"));
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    let found = log(&chain, "wrong");
    assert!(!found.contains("Starting again"), "{found}");
    // Neither used nor deleted, with or without the option.
    for args in [&ask[..], &[]] {
        failed(run_node(&chain, "wrong", args), "It was not changed");
        let opened = ethrex::initializers::open_store(&wrong);
        assert!(opened.unwrap_err().to_string().contains("was not changed"));
        assert!(wrong.join("ethrexdb.dat").exists());
        assert!(record(&wrong).is_some_and(|r| r.failed.is_some() && !r.discarded));
    }
}

/// Run a node that is expected to end by itself.
fn run_node(chain: &Fixture, datadir: &str, args: &[String]) -> Output {
    let ports = ["authrpc", "http", "p2p", "discovery"];
    Command::new(env!("CARGO_BIN_EXE_ethrex"))
        .current_dir(chain.tmp.path())
        .env_clear()
        .env("HOME", chain.tmp.path())
        .env("ETHREXDB_IO_BACKEND", "posix")
        .args(["--network", "genesis.json", "--datadir", datadir])
        .args(["--authrpc.jwtsecret", "jwt.hex", "--p2p.addr", "127.0.0.1"])
        .args(ports.map(|name| format!("--{name}.port={}", free_port())))
        .args(args)
        .output()
        .unwrap()
}

fn ports_answer(node: &Node) -> bool {
    [node.1, node.2]
        .iter()
        .all(|port| std::net::TcpStream::connect(("127.0.0.1", *port)).is_ok())
}

/// A downloaded state that turns out to be wrong is deleted, and snap sync takes its place, also if
/// the process is killed at any moment of that.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_state_is_replaced_by_snap_sync() {
    let chain = Fixture::recent(TAIL + 1).await;
    let server = chain.forge("honest", async |_| {}).await;
    sign(&chain, "honest", 0);
    let mut args = auto(&server);
    let (node, _) = start(&chain, "good", &args);
    // On a busy machine the check of the state ends after the start.
    let deadline = Instant::now() + Duration::from_secs(60);
    let record = loop {
        let record = Verification::read(&chain.path("good/chain-1729")).unwrap();
        if let Some(record) = record.filter(|record| record.has_passed(Check::State)) {
            break record;
        }
        assert!(Instant::now() < deadline, "{}", log(&chain, "good"));
        std::thread::sleep(Duration::from_millis(50));
    };
    drop(node);
    assert!(!record.is_verified(), "nothing was executed on it");
    // The same database with other accounts, under a root that looks right.
    let head = chain.head();
    let spoil = |name: &str| {
        copy_tree(&chain.path("good"), &chain.path(name));
        let datadir = chain.path(name).join("chain-1729");
        let path = datadir.join("ethrexdb.dat");
        for name in ["ethrexdb.dat", "ethrexdb.dat.lidx", "ethrexdb.dat.hotpages"] {
            let _ = fs::remove_file(datadir.join(name));
        }
        forge_state(&path, head);
        Verification::new(Method::Clone, &head.header, head.hash())
            .write(&datadir)
            .unwrap();
    };
    let discarded = |name: &str| {
        let record = Verification::read(&chain.path(name).join("chain-1729")).unwrap();
        record.is_some_and(|record| record.discarded && record.failed.is_some())
    };
    let wait = |name: &str, done: &dyn Fn(&str) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done(&log(&chain, name)) {
            assert!(Instant::now() < deadline, "{}", log(&chain, name));
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    // Also with a setting that has no use for snap sync.
    args.push("--syncmode=full".into());

    spoil("spoiled");
    let (node, _) = start(&chain, "spoiled", &args);
    let twice = |text: &str| text.matches("Auth-RPC server listening on").count() == 2;
    wait("spoiled", &twice);
    // It stays up from here on.
    std::thread::sleep(Duration::from_secs(5));
    assert!(ports_answer(&node), "{}", log(&chain, "spoiled"));
    let found = log(&chain, "spoiled");
    assert!(found.contains("Starting again without"), "{found}");
    assert!(!found.contains("looking for a snapshot"), "{found}");
    assert!(discarded("spoiled"));
    drop(node);
    assert_eq!(stored_head(&chain, "spoiled"), 0);
    // It is deleted once, and the unfinished snap sync goes on.
    drop(start(&chain, "spoiled", &args));
    assert!(!log(&chain, "spoiled").contains("Deleting the downloaded state"));
    assert!(!log(&chain, "spoiled").contains("looking for a snapshot"));

    // A setting that the database refuses says nothing about its files.
    copy_tree(&chain.path("good"), &chain.path("setting"));
    let datadir = chain.path("setting/chain-1729");
    let fresh = Verification::new(Method::Clone, &head.header, head.hash());
    fresh.write(&datadir).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ethrex"))
        .current_dir(chain.tmp.path())
        .env_clear()
        .env("HOME", chain.tmp.path())
        .env("ETHREXDB_IO_BACKEND", "posix")
        .env("ETHREXDB_CODE_SLAB_PATH", chain.path("elsewhere.code"))
        .args(["--network", "genesis.json", "--datadir", "setting"])
        .args(["--authrpc.jwtsecret", "jwt.hex", "--p2p.addr", "127.0.0.1"])
        .args(
            ["authrpc", "http", "p2p", "discovery"].map(|n| format!("--{n}.port={}", free_port())),
        )
        .output()
        .unwrap();
    assert!(!output.status.success(), "{}", text(&output));
    assert_eq!(Verification::read(&datadir).unwrap().as_ref(), Some(&fresh));
    // Nor do files that may not be written.
    let state = datadir.join("ethrexdb.dat");
    fs::set_permissions(&state, fs::Permissions::from_mode(0o400)).unwrap();
    ethrex::verification::blame_snapshot(&datadir, None, "a setting");
    fs::set_permissions(&state, fs::Permissions::from_mode(0o600)).unwrap();
    // Nor does half a record of bytecode, which a crash can leave.
    let code = datadir.join("ethrexdb.code");
    let whole = fs::read(&code).unwrap();
    fs::write(&code, [&whole[..], &[7; 20]].concat()).unwrap();
    ethrex::verification::blame_snapshot(&datadir, None, "a setting");
    fs::write(&code, whole).unwrap();
    assert_eq!(Verification::read(&datadir).unwrap(), Some(fresh));
    assert!(datadir.join("ethrexdb.dat").exists());

    // A wrong state can end the start already, if it checks the root by itself.
    spoil("final");
    {
        let datadir = chain.path("final/chain-1729");
        let store = Store::new(&datadir, EngineType::EthrexDbPureRust).unwrap();
        ethrex::verification::blame_snapshot(&datadir, Some(&store), "another root");
        assert!(ethrex::verification::needs_snap_sync(&datadir).unwrap());
    }

    // Files that no start gets past, so that the checks would never run.
    copy_tree(&chain.path("good"), &chain.path("unstartable"));
    let datadir = chain.path("unstartable/chain-1729");
    let mut code = fs::read(datadir.join("ethrexdb.code")).unwrap();
    code[110] ^= 1;
    fs::write(datadir.join("ethrexdb.code"), code).unwrap();
    Verification::new(Method::Clone, &head.header, head.hash())
        .write(&datadir)
        .unwrap();
    let (node, _) = start(&chain, "unstartable", &args);
    let found = log(&chain, "unstartable");
    assert!(
        found.contains("could not start from the snapshot"),
        "{found}"
    );
    assert!(discarded("unstartable"), "{found}");
    drop(node);
    assert_eq!(stored_head(&chain, "unstartable"), 0);

    for (index, step) in ["shutting down the node", "Starting again", "Deleting the"]
        .into_iter()
        .flat_map(|step| [0, 3, 10, 30, 100].map(|pause| (step, pause)))
        .enumerate()
    {
        let name = format!("killed-{index}");
        spoil(&name);
        let (node, _) = start(&chain, &name, &args);
        wait(&name, &|text| text.contains(step.0));
        std::thread::sleep(Duration::from_millis(step.1));
        drop(node);
        // This start may still have to restart itself.
        let (node, _) = start(&chain, &name, &args);
        let deadline = Instant::now() + Duration::from_secs(60);
        while !discarded(&name) {
            assert!(
                Instant::now() < deadline,
                "{step:?}: {}",
                log(&chain, &name)
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(node);
        assert_eq!(stored_head(&chain, &name), 0, "{step:?}");
    }
}

/// A process that stops gives up its lock on the datadir before its threads end. It must not
/// replace the datadir any more, which another process may already use.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopping_node_does_not_replace_the_datadir() {
    use ethrex_clone::bootstrap::{Fresh, Outcome, Settings, run};
    let chain = Fixture::recent(TAIL + 1).await;
    let server = chain.forge("honest", async |_| {}).await;
    sign(&chain, "honest", 0);
    let datadir = chain.path("node/chain-1729");
    fs::create_dir_all(&datadir).unwrap();
    fs::write(datadir.join(ethrex_storage::DATADIR_LOCK_FILENAME), "").unwrap();
    let settings = Settings {
        url: server,
        key: TRUSTED_KEY.into(),
        beacon_urls: Vec::new(),
        max_age_hours: 24,
        snap_sync_seconds: None,
    };
    let exchange = std::sync::Mutex::new(());
    let fresh = Fresh {
        datadir: &datadir,
        genesis: &chain.genesis,
        data_epoch: Some(COMPILED_DATA_EPOCH.into()),
        epoch_requested: false,
        exchange: &exchange,
    };
    let marker = staging(&chain, "node").join("publishing");
    let clone = |meanwhile: &dyn Fn()| {
        let turn = exchange.lock().unwrap();
        std::thread::scope(|scope| {
            let clone = scope.spawn(|| run(&settings, &fresh, &|_| {}));
            // Everything is checked, and only the exchange is missing.
            while !marker.exists() {
                assert!(!clone.is_finished(), "{:?}", clone.join());
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(500));
            assert!(!clone.is_finished());
            assert!(!datadir.join("ethrexdb.dat").exists());
            meanwhile();
            drop(turn);
            clone.join().unwrap()
        })
    };
    // Another process made a database. It stays, and all of the snapshot goes.
    let other = datadir.join("ethrexdb.dat");
    let outcome = clone(&|| fs::write(&other, "other").unwrap());
    assert!(matches!(outcome, Outcome::SnapSync(_)), "{outcome:?}");
    assert_eq!(fs::read(&other).unwrap(), b"other");
    assert!(!staging(&chain, "node").exists());
    fs::remove_file(&other).unwrap();

    // Someone puts a file next to the snapshot while it is downloaded. Nothing deletes it.
    let archive = staging(&chain, "node").join("archive");
    let notes = archive.join("chain_history/notes");
    let outcome = std::thread::scope(|scope| {
        let clone = scope.spawn(|| {
            run(&settings, &fresh, &|_| {
                fs::create_dir_all(&notes).unwrap();
                fs::write(notes.join("mine"), "mine").unwrap();
            })
        });
        clone.join().unwrap()
    });
    let Outcome::SnapSync(reason) = outcome else {
        panic!("{outcome:?}")
    };
    assert!(reason.contains("did not make it"), "{reason}");
    assert_eq!(fs::read(notes.join("mine")).unwrap(), b"mine");
    fs::remove_dir_all(&notes).unwrap();

    // The next start continues, also after one that ended just before the exchange.
    fs::write(datadir.join("node.key"), "secret").unwrap();
    fs::copy(datadir.join("node.key"), archive.join("node.key")).unwrap();
    let lock = archive.join(ethrex_storage::DATADIR_LOCK_FILENAME);
    let _ = fs::remove_file(&lock);
    fs::hard_link(datadir.join(ethrex_storage::DATADIR_LOCK_FILENAME), &lock).unwrap();
    let outcome = clone(&|| {});
    assert!(matches!(outcome, Outcome::Cloned(_)), "{outcome:?}");
    assert_eq!(fs::read(datadir.join("node.key")).unwrap(), b"secret");
    assert!(!staging(&chain, "node").exists());
    assert!(datadir.join("ethrexdb.dat").exists());
}

/// A process that is killed or stopped at any point leaves nothing half done.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_survives_interruptions_of_its_start() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let chain = Fixture::recent(TAIL + 1).await;
    chain.forge("honest", async |_| {}).await;
    sign(&chain, "honest", 0);
    let objects = chain.path("honest-objects");
    let index = fs::read(objects.join("index.json")).unwrap();
    let index: serde_json::Value = serde_json::from_slice(&index).unwrap();
    let manifest = index["snapshots"][0]["manifest"].as_str().unwrap();
    let bundle: serde_json::Value =
        serde_json::from_slice(&fs::read(objects.join(manifest)).unwrap()).unwrap();
    let state = objects.join(bundle["state_manifest"].as_str().unwrap());
    let state: serde_json::Value = serde_json::from_slice(&fs::read(state).unwrap()).unwrap();
    let held = state["chunks"][0].as_str().unwrap().to_owned();
    // The probe asks for a chunk once. After that, hold it back or refuse it.
    let (stall, refuse) = (
        Arc::new(AtomicBool::new(true)),
        Arc::new(AtomicBool::new(false)),
    );
    let seen = Arc::new(AtomicUsize::new(0));
    let server = {
        let (stall, refuse, seen, objects) = (stall.clone(), refuse.clone(), seen.clone(), objects);
        respond(move |path| {
            if path[1..] == held && seen.fetch_add(1, Ordering::SeqCst) > 0 {
                while stall.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if refuse.load(Ordering::SeqCst) {
                    return None;
                }
            }
            fs::read(objects.join(&path[1..])).ok()
        })
    };
    let launch = |datadir: &str| {
        seen.store(0, Ordering::SeqCst);
        let file = fs::File::create(chain.path(&format!("{datadir}.log"))).unwrap();
        Command::new(env!("CARGO_BIN_EXE_ethrex"))
            .current_dir(chain.tmp.path())
            .env_clear()
            .env("HOME", chain.tmp.path())
            .env("ETHREXDB_IO_BACKEND", "posix")
            .args(["--network", "genesis.json", "--datadir", datadir])
            .args(["--authrpc.jwtsecret", "jwt.hex", "--p2p.addr", "127.0.0.1"])
            .args(
                ["authrpc", "http", "p2p", "discovery"]
                    .map(|n| format!("--{n}.port={}", free_port())),
            )
            .args(auto(&server))
            .stdout(file.try_clone().unwrap())
            .stderr(file)
            .spawn()
            .unwrap()
    };
    let wait = |datadir: &str, reason: &str, child: &mut Child| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !log(&chain, datadir).contains(reason) {
            let ended = child.try_wait().unwrap().is_some();
            assert!(
                !ended && Instant::now() < deadline,
                "{}",
                log(&chain, datadir)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    // Killed, and then stopped politely, while the state file is missing. Each start continues.
    let holds = |datadir: &str| {
        let other = staging(&chain, datadir).join("archive/ethrexdb.code");
        fs::metadata(other).is_ok_and(|file| file.len() > 0)
    };
    for (round, signal) in ["-KILL", "-TERM"].iter().enumerate() {
        let mut child = launch("node");
        wait("node", "starting from a snapshot", &mut child);
        while !holds("node") {
            std::thread::sleep(Duration::from_millis(5));
        }
        let started = Instant::now();
        let kill = Command::new("kill")
            .args([*signal, &child.id().to_string()])
            .status();
        assert!(kill.unwrap().success());
        assert!(!child.wait().unwrap().success());
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(log(&chain, "node").contains("resuming snapshot"), round > 0);
        assert!(staging(&chain, "node").exists());
        assert!(!chain.path("node/chain-1729/ethrexdb.dat").exists());
    }
    // A start that may not clone removes the partial download.
    copy_tree(&chain.path("node"), &chain.path("changed-mind"));
    let private = fs::Permissions::from_mode(0o700);
    fs::set_permissions(staging(&chain, "changed-mind"), private).unwrap();
    drop(start(&chain, "changed-mind", &["--trustless".into()]));
    assert!(!staging(&chain, "changed-mind").exists());
    assert_eq!(stored_head(&chain, "changed-mind"), 0);

    stall.store(false, Ordering::SeqCst);
    seen.store(0, Ordering::SeqCst);
    drop(start(&chain, "node", &auto(&server)));
    assert!(log(&chain, "node").contains("resuming snapshot"));
    assert_eq!(stored_head(&chain, "node"), SNAPSHOT as u64);
    assert!(!staging(&chain, "node").exists());

    // Killed right after the first file of a new database, which only names its format.
    let first = chain.path("first-file/chain-1729");
    fs::create_dir_all(&first).unwrap();
    fs::copy(
        chain.path("node/chain-1729/metadata.json"),
        first.join("metadata.json"),
    )
    .unwrap();
    drop(start(&chain, "first-file", &auto(&server)));
    assert!(log(&chain, "first-file").contains("holds a database already"));
    assert_eq!(stored_head(&chain, "first-file"), 0);

    // Killed at different moments while it falls back. The next start works in any case: with snap
    // sync if there is a database, and with a new decision if there is none.
    refuse.store(true, Ordering::SeqCst);
    for pause in [0, 5, 20, 60, 150, 400, 1_000] {
        let name = format!("fallback-{pause}");
        let mut child = launch(&name);
        wait(&name, "404", &mut child);
        std::thread::sleep(Duration::from_millis(pause));
        child.kill().unwrap();
        child.wait().unwrap();
        seen.store(0, Ordering::SeqCst);
        drop(start(&chain, &name, &auto(&server)));
        let found = log(&chain, &name);
        assert!(
            found.contains("holds a database already") || found.contains("404"),
            "{name}: {found}"
        );
        assert_eq!(stored_head(&chain, &name), 0, "{name}");
        assert!(!staging(&chain, &name).exists(), "{name}: {found}");
    }
}

/// The table of common slot hashes lies next to the archive while a packed snapshot is fetched.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_survives_interruptions_of_a_packed_download() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut genesis = recent_genesis(TAIL + 1);
    // Contracts with slots of the same number, which go into the table.
    for contract in 0x50..0x5a {
        let storage = (1..9)
            .map(|slot| (U256::from(slot), U256::from(contract)))
            .collect();
        let account = GenesisAccount {
            code: Bytes::from_static(&[0]),
            storage,
            balance: U256::zero(),
            nonce: 1,
        };
        genesis
            .alloc
            .insert(Address::repeat_byte(contract), account);
    }
    let chain = Fixture::with_genesis(TAIL + 1, genesis, true).await;
    fs::write(chain.path("key.pem"), SIGNING_KEY).unwrap();
    fs::set_permissions(chain.path("key.pem"), fs::Permissions::from_mode(0o600)).unwrap();
    let packed = chain.run(
        &[
            "pack-dir",
            "source",
            "objects",
            "--index",
            "--signing-key",
            "key.pem",
        ],
        &[],
    );
    assert!(packed.status.success(), "{}", text(&packed));
    let objects = chain.path("objects");
    let read = |id: &str| -> serde_json::Value {
        serde_json::from_slice(&fs::read(objects.join(id)).unwrap()).unwrap()
    };
    let bundle = read(String::from_utf8(packed.stdout).unwrap().trim());
    let packing = read(bundle["packing"].as_str().unwrap());
    let held = packing["state"][0][0].as_str().unwrap().to_owned();
    let table_bytes = packing["slots_bytes"].as_u64().unwrap();
    assert!(table_bytes >= 8 * 32);
    let table = packing["slots"][0].as_str().unwrap().to_owned();
    // The probe asks for each object once. After that the state is held back, and the test hears that
    // the client waits for it, with the table complete.
    let stall = Arc::new(AtomicBool::new(true));
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let count = |id: &str| {
        let requests = requests.lock().unwrap();
        requests.iter().filter(|request| *request == id).count()
    };
    let server = {
        let (stall, objects) = (stall.clone(), objects.clone());
        let (held, requests) = (held.clone(), requests.clone());
        respond(move |path| {
            let earlier = {
                let mut requests = requests.lock().unwrap();
                requests.push(path[1..].to_owned());
                requests.iter().filter(|id| **id == path[1..]).count() - 1
            };
            while path[1..] == held && earlier > 0 && stall.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
            fs::read(objects.join(&path[1..])).ok()
        })
    };
    let slots = |datadir: &str| staging(&chain, datadir).join("slots");
    for datadir in ["node", "changed-mind"] {
        requests.lock().unwrap().clear();
        let file = fs::File::create(chain.path(&format!("{datadir}.log"))).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_ethrex"))
            .current_dir(chain.tmp.path())
            .env_clear()
            .env("HOME", chain.tmp.path())
            .env("ETHREXDB_IO_BACKEND", "posix")
            .args(["--network", "genesis.json", "--datadir", datadir])
            .args(["--authrpc.jwtsecret", "jwt.hex", "--p2p.addr", "127.0.0.1"])
            .args(
                ["authrpc", "http", "p2p", "discovery"]
                    .map(|n| format!("--{n}.port={}", free_port())),
            )
            .args(auto(&server))
            .stdout(file.try_clone().unwrap())
            .stderr(file)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while count(&held) < 2 {
            assert!(Instant::now() < deadline, "{}", log(&chain, datadir));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(fs::metadata(slots(datadir)).unwrap().len(), table_bytes);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            !chain
                .path(&format!("{datadir}/chain-1729/ethrexdb.dat"))
                .exists()
        );
    }
    stall.store(false, Ordering::SeqCst);
    // One start goes on with it, and one that may not clone removes it.
    requests.lock().unwrap().clear();
    drop(start(&chain, "node", &auto(&server)));
    assert!(log(&chain, "node").contains("resuming snapshot"));
    // By the probe, and the state once more by the download. The table was there.
    assert_eq!((count(&held), count(&table)), (2, 1));
    assert_eq!(stored_head(&chain, "node"), SNAPSHOT as u64);
    drop(start(&chain, "changed-mind", &["--trustless".into()]));
    assert_eq!(stored_head(&chain, "changed-mind"), 0);
    for datadir in ["node", "changed-mind"] {
        assert!(!staging(&chain, datadir).exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn instant_boot_candidate_rechecks_identity_and_joins_before_handoff() {
    use ethrex_clone::instant::{Candidate, Issue, Outcome, Phase, issue, prepare_candidate};

    let chain = Fixture::recent(TAIL + 1).await;
    fs::write(chain.path("key.pem"), SIGNING_KEY).unwrap();
    fs::set_permissions(chain.path("key.pem"), fs::Permissions::from_mode(0o600)).unwrap();
    let packed = chain.run(
        &[
            "pack-instant",
            "source",
            "objects",
            "--signing-key",
            "key.pem",
        ],
        &[],
    );
    assert!(packed.status.success(), "{}", text(&packed));
    let manifest = std::str::from_utf8(&packed.stdout)
        .unwrap()
        .trim()
        .to_owned();
    tokio::task::spawn_blocking(move || {
        let candidate = || Candidate {
            source: chain.path("objects").display().to_string(),
            work: chain.path("auto-work"),
            manifest: manifest.clone(),
            trusted_key: TRUSTED_KEY.into(),
            header: chain.head().header.clone(),
            history_from: SNAPSHOT as u64,
            max_bytes: 1_000_000_000,
            require_publisher_finality: true,
        };
        let prepare = |c| {
            prepare_candidate(
                c,
                chain.genesis.clone(),
                None,
                std::path::Path::new("chain-1729"),
            )
        };
        let mut wrong = candidate();
        wrong.header.state_root = H256::zero();
        assert_eq!(issue(&prepare(wrong).err().unwrap()), Issue::Rejected);
        let mut wrong = candidate();
        wrong.trusted_key = "00".repeat(32);
        assert_eq!(issue(&prepare(wrong).err().unwrap()), Issue::Rejected);

        let session = prepare(candidate()).unwrap();
        let status = session.status();
        let reader = session.follower();
        let scratch = session.directory().to_owned();
        let deadline = Instant::now() + Duration::from_secs(60);
        while status.borrow().phase != Phase::Verified {
            assert!(Instant::now() < deadline, "{:?}", *status.borrow());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(reader.0.status()["productionAllowed"], false);
        drop(reader);
        let expected = candidate().work.join(&manifest).join("verified");
        assert_eq!(session.join().unwrap(), Outcome::Verified(expected.clone()));
        assert!(!scratch.exists());
        let native = expected.join("chain-1729");
        assert!(native.join("ethrexdb.dat").is_file());
        let record = Verification::read(&native).unwrap().unwrap();
        assert_eq!(record.method, Method::InstantBoot);
        assert_eq!(record.block_number, chain.head().header.number);
        assert_eq!(record.block_hash, chain.head().hash());
        assert_eq!(record.state_root, chain.head().header.state_root);
        assert!(record.passed.is_empty());
        assert!(!record.is_good());
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn instant_boot_follows_but_never_builds() {
    exercise_instant_boot(None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn instant_boot_with_signed_epoch_survives_restart() {
    exercise_instant_boot(Some(COMPILED_DATA_EPOCH)).await;
}

async fn exercise_instant_boot(epoch: Option<&str>) {
    use ethrex_rpc::types::fork_choice::PayloadAttributesV3;
    let chain = Fixture::new(TAIL + 1).await;
    let head = chain.head();
    if let Some(epoch) = epoch {
        let record = serde_json::json!({
            "backend": "ethrexdb-pure", "data_epoch": epoch, "sync_mode": "snap",
            "chain_id": chain.genesis.config.chain_id,
            "genesis_hash": format!("{:#x}", chain.genesis.get_block().hash()),
        });
        fs::write(
            chain.path("source/ethrex_storage_meta.json"),
            record.to_string(),
        )
        .unwrap();
    }
    let secret = Bytes::from(vec![5; 32]);
    fs::write(chain.path("jwt.hex"), hex::encode(&secret)).unwrap();
    fs::write(chain.path("key.pem"), SIGNING_KEY).unwrap();
    fs::set_permissions(chain.path("key.pem"), fs::Permissions::from_mode(0o600)).unwrap();
    let packed = chain.run(
        &[
            "pack-instant",
            "source",
            "objects",
            "--signing-key",
            "key.pem",
        ],
        &[],
    );
    assert!(packed.status.success(), "{}", text(&packed));
    let id = std::str::from_utf8(&packed.stdout).unwrap().trim();
    let objects = chain.path("objects");
    let settings = serde_json::json!({
        "source":objects,"work":chain.path("work"),"manifest":id,"trusted_key":TRUSTED_KEY,
        "history_from":SNAPSHOT,"max_bytes":1_000_000_000,
        "anchor":{"chain_id":chain.genesis.config.chain_id,"genesis_hash":format!("{:#x}",chain.genesis.get_block().hash()),
        "checkpoint":{"block_number":SNAPSHOT,"block_hash":format!("{:#x}",head.hash()),"state_root":format!("{:#x}",head.header.state_root)}}
    });
    fs::write(
        chain.path("boot.json"),
        serde_json::to_vec(&settings).unwrap(),
    )
    .unwrap();
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(objects.join(id)).unwrap()).unwrap();
    let files = manifest["files"].as_array().unwrap();
    let object =
        |f: &serde_json::Value| objects.join(format!("{}.pack", f["groups"][0].as_str().unwrap()));
    let missing = object(
        files
            .iter()
            .find(|f| f["name"].as_str().unwrap().ends_with("/manifest.bin"))
            .unwrap(),
    );
    fs::rename(&missing, chain.path("held")).unwrap();
    let work = chain.path("work").join(id);
    let extra = [
        "--instant-boot=boot.json".into(),
        // An explicit choice, whatever else is set.
        "--snapshot.url=http://127.0.0.1:9".into(),
        format!("--snapshot.key={TRUSTED_KEY}"),
        #[cfg(feature = "quote")]
        "--quote.any".into(),
        #[cfg(feature = "quote")]
        "--http.api=eth,net,web3,quote".into(),
    ];
    let check = async |node: &Node| {
        let client = EngineClient::new(&format!("http://127.0.0.1:{}", node.1), secret.clone());
        let state = || ForkChoiceState {
            head_block_hash: head.hash(),
            safe_block_hash: head.hash(),
            finalized_block_hash: head.hash(),
        };
        let response = client
            .engine_forkchoice_updated_v3(
                state(),
                Some(PayloadAttributesV3 {
                    timestamp: head.header.timestamp + 12,
                    withdrawals: Some(vec![]),
                    parent_beacon_block_root: Some(H256::zero()),
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            response.payload_status.status,
            PayloadValidationStatus::Syncing
        );
        assert!(response.payload_id.is_none());
        let err = client.engine_get_payload_v5(1).await.unwrap_err();
        assert!(format!("{err:?}").contains("Instant Boot"), "{err:?}");
        let response = client
            .engine_forkchoice_updated_v3(state(), None)
            .await
            .unwrap();
        assert_eq!(
            response.payload_status.status,
            PayloadValidationStatus::Syncing
        );
    };
    let (node, _) = start_with_epoch(&chain, "first", &extra, epoch);
    check(&node).await;
    use serde_json::json;
    let jwt=jsonwebtoken::encode(&jsonwebtoken::Header::default(),&json!({"iat":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()}),&jsonwebtoken::EncodingKey::from_secret(&secret)).unwrap();
    let http = reqwest::Client::new();
    let rpc = async |method: &str, params: serde_json::Value| {
        let auth = method.starts_with("engine_");
        let port = if auth { node.1 } else { node.2 };
        http.post(format!("http://127.0.0.1:{port}"))
            .bearer_auth(&jwt)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap()
    };
    let status = rpc("eth_instantBootStatus", json!([])).await;
    assert_eq!(status["result"]["phase"], "Hydrating", "{status}");
    #[cfg(feature = "quote")]
    {
        let pools = rpc("quote_pools", json!([])).await;
        assert!(pools.to_string().contains("quotes are off"), "{pools}");
    }
    let contract = ethrex_common::evm::calculate_create_address(sender(), 49);
    let code = rpc("eth_getCode", json!([contract, "latest"])).await;
    assert_eq!(
        code["result"],
        format!("0x{}", hex::encode(runtime(25))),
        "{code}"
    );
    let quote = rpc(
        "eth_callBundle",
        json!([{"txs":["0x01"],"blockNumber":"0x29","stateBlockNumber":"latest"}]),
    )
    .await;
    assert!(quote.to_string().contains("Instant Boot"), "{quote}");
    for version in 1..=6 {
        let response = rpc(
            &format!("engine_getPayloadV{version}"),
            json!(["0x0000000000000001"]),
        )
        .await;
        assert!(response.to_string().contains("Instant Boot"), "{response}");
    }
    let state = |hash| ForkChoiceState {
        head_block_hash: hash,
        safe_block_hash: head.hash(),
        finalized_block_hash: head.hash(),
    };
    for version in 1..=4 {
        let attrs = ethrex_rpc::types::fork_choice::PayloadAttributesV4::default();
        let response = rpc(
            &format!("engine_forkchoiceUpdatedV{version}"),
            json!([state(head.hash()), attrs]),
        )
        .await;
        let status = &response["result"]["payloadStatus"]["status"];
        assert_eq!(status, "SYNCING", "{response}");
        assert!(response["result"]["payloadId"].is_null(), "{response}");
    }
    // Execute two siblings on top of the immutable checkpoint, changing
    // canonical head twice without writing to the publisher's page cache.
    let child = &chain.blocks[SNAPSHOT];
    let mut sibling = child.clone();
    sibling.header.extra_data = Bytes::from_static(b"alternate");
    sibling.header.hash = Default::default();
    for (version, block) in [(1, child), (2, &sibling), (3, child), (4, &sibling)] {
        let payload = ethrex_rpc::types::payload::ExecutionPayload::from_block(block.clone(), None);
        let res = rpc(
            "engine_newPayloadV3",
            json!([payload, [], block.header.parent_beacon_block_root]),
        )
        .await;
        assert_eq!(res["result"]["status"], "SYNCING", "{res}");
        assert!(res["result"]["latestValidHash"].is_null(), "{res}");
        let attrs = ethrex_rpc::types::fork_choice::PayloadAttributesV4::default();
        let res = rpc(
            &format!("engine_forkchoiceUpdatedV{version}"),
            json!([state(block.hash()), attrs]),
        )
        .await;
        let status = &res["result"]["payloadStatus"];
        assert_eq!(status["status"], "SYNCING", "{res}");
        assert!(status["latestValidHash"].is_null(), "{res}");
        assert!(res["result"]["payloadId"].is_null(), "{res}");
        assert!(rpc("eth_syncing", json!([])).await["result"].is_object());
        assert_eq!(
            rpc("eth_getBlockByNumber", json!(["latest", false])).await["result"]["hash"],
            json!(block.hash())
        );
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while rpc("eth_instantBootStatus", json!([])).await["result"]["checkedChunks"]
        .as_u64()
        .unwrap()
        < files[0]["bytes"].as_u64().unwrap().div_ceil(65536)
    {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(node); // SIGKILL with history still incomplete
    assert!(!work.join("verified").exists());
    assert_eq!(
        fs::read_to_string(work.join("phase")).unwrap(),
        "\"Hydrating\""
    );
    // The scratch directory contains no legacy state, even after a hard kill.
    let scratch = fs::read_dir(&work)
        .unwrap()
        .flatten()
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".follower-")
        })
        .unwrap()
        .path()
        .join("chain-1729");
    assert_eq!(fs::metadata(scratch.join("ethrexdb.dat")).unwrap().len(), 0);
    assert!(Store::new(&scratch, EngineType::EthrexDbPureRust).is_err());
    let mut extra = extra.to_vec();
    if let Some(epoch) = epoch {
        let record = read_storage_meta_checked(&scratch).unwrap().unwrap();
        assert_eq!(record.data_epoch.as_deref(), Some(epoch));
        assert_eq!(record.sync_mode.as_deref(), Some("full"));
        fs::write(
            chain.path("restart.toml"),
            format!("[storage.self_heal]\ndata_epoch = {epoch:?}\n"),
        )
        .unwrap();
        extra.push("--config=restart.toml".into());
    }
    let state = object(&files[0]);
    fs::rename(&state, chain.path("state-held")).unwrap();
    fs::rename(&objects, chain.path("offline")).unwrap();
    let (mut node, _) = start(&chain, "second", &extra);
    assert!(!log(&chain, "second").contains("--syncmode auto"));
    check(&node).await;
    assert!(!scratch.exists());
    fs::rename(chain.path("offline"), &objects).unwrap();
    fs::rename(chain.path("held"), missing).unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while fs::read_to_string(work.join("phase")).unwrap() != "\"Verified\"" {
        assert!(
            Instant::now() < deadline,
            "{}",
            fs::read_to_string(chain.path("second.log")).unwrap()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    check(&node).await;
    // A wrong execution root could be caused by a bad signed parent.
    // Do not let the CL remember this block as INVALID.
    let mut wrong = child.clone();
    wrong.header.state_root = H256::zero();
    wrong.header.hash = Default::default();
    let payload = ethrex_rpc::types::payload::ExecutionPayload::from_block(wrong.clone(), None);
    let response = http
        .post(format!("http://127.0.0.1:{}", node.1))
        .bearer_auth(&jwt)
        .json(
            &json!({"jsonrpc":"2.0","id":2,"method":"engine_newPayloadV3",
            "params":[payload, [], wrong.header.parent_beacon_block_root]}),
        )
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert!(response["error"].is_object(), "{response}");
    assert!(response["result"].is_null(), "{response}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = node.0.try_wait().unwrap() {
            assert!(status.code().is_some_and(|code| code != 0));
            break;
        }
        assert!(Instant::now() < deadline, "follower did not stop");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(node);
    let record = read_storage_meta_checked(&work.join("verified/chain-1729"))
        .unwrap()
        .unwrap();
    assert_eq!(record.data_epoch.as_deref(), epoch);
    let mut store = Store::new(
        work.join("verified/chain-1729"),
        EngineType::EthrexDbPureRust,
    )
    .unwrap();
    store
        .add_initial_state(chain.genesis.clone())
        .await
        .unwrap();
    let gate = store.verification_gate();
    let arrival = gate.record().unwrap();
    assert_eq!(arrival.method, Method::InstantBoot);
    assert_eq!(arrival.block_hash, head.hash());
    assert!(arrival.passed.is_empty());
    assert!(store.require_block_production().is_err());
    // Replay an existing child without asking the gated node to build it.
    let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
    blockchain.add_block(child.clone()).unwrap();
    apply_fork_choice_with_deep_reorg(&blockchain, child.hash(), H256::zero(), H256::zero())
        .await
        .unwrap();
    assert!(store.require_block_production().is_err());
    drop(blockchain);
    assert_eq!(
        store.inline_merkle_v2_durable_head_block(),
        Some((SNAPSHOT as u64, head.hash(), head.header.state_root))
    );
    store.shutdown().await.unwrap();
}
