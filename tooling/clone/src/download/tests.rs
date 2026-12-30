//! Talk to servers that misbehave. The tests with real databases are in
//! `cmd/ethrex/tests/clone_download.rs`.
use super::{fetch, source::HttpSource, *};
use crate::digest;
use serde_json::json;
use std::{
    collections::HashMap,
    io::{BufRead, BufReader},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

type Handler = dyn Fn(&str, usize, &mut TcpStream) -> std::io::Result<()> + Send + Sync;

/// Answer each connection with `handler(path, number of earlier requests for it, stream)`.
fn serve(
    handler: impl Fn(&str, usize, &mut TcpStream) -> std::io::Result<()> + Send + Sync + 'static,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let handler: Arc<Handler> = Arc::new(handler);
    let seen = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, handler, seen) = (stream.unwrap(), handler.clone(), seen.clone());
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let path = line.split(' ').nth(1).unwrap_or_default().to_owned();
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) <= 2 {
                        break;
                    }
                }
                let count = {
                    let mut seen = seen.lock().unwrap();
                    let entry = seen.entry(path.clone()).or_default();
                    *entry += 1;
                    *entry - 1
                };
                let _ = handler(&path, count, &mut stream);
            });
        }
    });
    address
}

fn reply(stream: &mut TcpStream, status: &str, body: &[u8]) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

fn hashed(address: &str, id: &str, len: u64) -> Result<Vec<u8>, FetchError> {
    let source = HttpSource::new(address).unwrap();
    fetch::get_hashed(&source, id, len, Some(len), &AtomicBool::new(false))
}

#[test]
fn passing_faults_are_retried() {
    let data = vec![7u8; 100_000];
    let id = digest(&data);
    let address = serve(move |_, count, stream| match count {
        0 => reply(stream, "503 Service Unavailable", b""),
        1 => reply(stream, "429 Too Many Requests", b""),
        2 => reply(stream, "200 OK", &[8; 100_000]),
        3 => reply(stream, "200 OK", &data[..10]),
        // Promise more than is sent.
        4 => {
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n")?;
            stream.write_all(&data[..500])
        }
        // Close without an answer.
        5 => Ok(()),
        _ => reply(stream, "200 OK", &data),
    });
    assert_eq!(digest(&hashed(&address, &id, 100_000).unwrap()), id);
}

#[test]
fn hopeless_answers_stop_at_once() {
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let elsewhere = serve(|_, _, stream| reply(stream, "200 OK", b"x"));
    let address = serve(move |path, _, stream| {
        count.fetch_add(1, Ordering::SeqCst);
        match path {
            p if p.starts_with("/moved") => write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: {elsewhere}/x\r\nContent-Length: 0\r\n\r\n"
            ),
            p if p.starts_with("/denied") => reply(stream, "403 Forbidden", b""),
            _ => reply(stream, "404 Not Found", b""),
        }
    });
    let id = digest(b"x");
    for (index, base) in ["/moved", "/denied", ""].iter().enumerate() {
        let err = hashed(&format!("{address}{base}"), &id, 1).unwrap_err();
        assert!(!err.retry, "{err}");
        assert_eq!(requests.load(Ordering::SeqCst), index + 1);
    }
}

/// Neither the server nor the growing pauses between attempts hold a request beyond its deadline.
#[test]
fn no_pause_outlasts_the_deadline() {
    for header in ["Retry-After: 50\r\n", ""] {
        let address = serve(move |_, _, stream| {
            write!(
                stream,
                "HTTP/1.1 503 Service Unavailable\r\n{header}Content-Length: 0\r\n\r\n"
            )
        });
        let start = Instant::now();
        let source = HttpSource::new(&address).unwrap();
        let source = source.until(start + Duration::from_secs(2));
        let stop = AtomicBool::new(false);
        fetch::get_hashed(&source, &digest(b"x"), 1, None, &stop).unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(4));
    }
}

#[test]
fn oversized_and_endless_bodies_are_cut_off() {
    let sent = Arc::new(AtomicUsize::new(0));
    let total = sent.clone();
    let address = serve(move |path, _, stream| {
        if path.contains("announced") {
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: 99999999999\r\n\r\n"
            )?;
        } else {
            write!(stream, "HTTP/1.1 200 OK\r\n\r\n")?;
        }
        loop {
            stream.write_all(&[0; 65_536])?;
            total.fetch_add(65_536, Ordering::SeqCst);
        }
    });
    for base in ["/announced", "/endless"] {
        let source = HttpSource::new(&format!("{address}{base}")).unwrap();
        let err = source.get(INDEX, MAX_INDEX).unwrap_err();
        assert!(err.to_string().contains("expected size"), "{err}");
    }
    assert!(sent.load(Ordering::SeqCst) < 64 * 1024 * 1024);
}

#[test]
fn downloads_resume_and_repair() -> Result<()> {
    let contents: Vec<u8> = (0..CHUNK * 2 + 1_000).map(|n| (n / 4_096) as u8).collect();
    let parts: Vec<&[u8]> = contents.chunks(CHUNK).collect();
    let files = [
        Sidecar {
            name: "big".into(),
            bytes: contents.len() as u64,
            chunks: parts.iter().map(|part| digest(part)).collect(),
        },
        Sidecar {
            name: "empty".into(),
            bytes: 0,
            chunks: vec![],
        },
    ];
    let objects: HashMap<String, Vec<u8>> = parts
        .iter()
        .map(|part| (format!("/{}", digest(part)), part.to_vec()))
        .collect();
    let last = format!("/{}", files[0].chunks[2]);
    let down = Arc::new(AtomicBool::new(true));
    let requests = Arc::new(AtomicUsize::new(0));
    let (is_down, count) = (down.clone(), requests.clone());
    let address = serve(move |path, _, stream| {
        count.fetch_add(1, Ordering::SeqCst);
        if path == last && is_down.load(Ordering::SeqCst) {
            return reply(stream, "404 Not Found", b"");
        }
        reply(stream, "200 OK", &objects[path])
    });
    let source = HttpSource::new(&address)?;
    let tmp = tempfile::tempdir()?;
    let err = fetch::download(&source, tmp.path(), &files, None, 1, None, None).unwrap_err();
    assert!(err.to_string().contains("404"), "{err:#}");
    assert_eq!(requests.load(Ordering::SeqCst), 3);

    // Only the missing chunk is fetched, and a damaged one once more.
    down.store(false, Ordering::SeqCst);
    fetch::download(&source, tmp.path(), &files, None, 4, None, None)?;
    assert_eq!(requests.load(Ordering::SeqCst), 4);
    assert_eq!(fs::read(tmp.path().join("big"))?, contents);
    assert_eq!(fs::read(tmp.path().join("empty"))?, b"");
    assert!(fetch::is_intact(tmp.path(), &files)?);
    assert_eq!(fetch::read_back(tmp.path(), &files[0])?, contents);
    let mut damaged = contents.clone();
    damaged[CHUNK + 5] ^= 1;
    damaged.extend_from_slice(b"trailing");
    fs::write(tmp.path().join("big"), damaged)?;
    assert!(!fetch::is_intact(tmp.path(), &files)?);
    assert!(fetch::read_back(tmp.path(), &files[0]).is_err());
    fetch::download(&source, tmp.path(), &files, None, 4, None, None)?;
    assert_eq!(requests.load(Ordering::SeqCst), 5);
    assert_eq!(fs::read(tmp.path().join("big"))?, contents);

    // An archive entry that became a link is not followed.
    fs::remove_file(tmp.path().join("big"))?;
    std::os::unix::fs::symlink("/dev/null", tmp.path().join("big"))?;
    assert!(fetch::download(&source, tmp.path(), &files, None, 1, None, None).is_err());
    Ok(())
}

/// Every file is synced once it is complete, and only a few are open at a time.
#[test]
fn many_small_files_are_downloaded() -> Result<()> {
    const JOBS: usize = 8;
    static MOST_OPEN: AtomicUsize = AtomicUsize::new(0);
    static SYNCS: AtomicUsize = AtomicUsize::new(0);
    let files: Vec<_> = (0..300)
        .map(|index| Sidecar {
            name: format!("one of many {index}"),
            bytes: 8,
            chunks: vec![digest(&u64::to_le_bytes(index))],
        })
        .collect();
    let objects: HashMap<String, [u8; 8]> = (0..300)
        .map(|index| (format!("/{}", files[index].chunks[0]), index.to_le_bytes()))
        .collect();
    let address = serve(move |path, _, stream| reply(stream, "200 OK", &objects[path]));
    let source = HttpSource::new(&address)?;
    let tmp = tempfile::tempdir()?;
    let sync = |_: &std::fs::File| {
        let handles = fs::read_dir("/proc/self/fd")?.flatten();
        let open = handles
            .filter_map(|handle| fs::read_link(handle.path()).ok())
            .filter(|path| path.to_string_lossy().contains("one of many"))
            .count();
        MOST_OPEN.fetch_max(open, Ordering::SeqCst);
        SYNCS.fetch_add(1, Ordering::SeqCst);
        // So slow that the regular syncs overlap with files being completed.
        std::thread::sleep(std::time::Duration::from_millis(100));
        Ok(())
    };
    fetch::download_with(&source, tmp.path(), &files, None, JOBS, None, sync, None)?;
    assert!(fetch::is_intact(tmp.path(), &files)?);
    assert!(SYNCS.load(Ordering::SeqCst) >= files.len());
    let most = MOST_OPEN.load(Ordering::SeqCst);
    assert!((1..=JOBS + 2).contains(&most), "{most} files were open");
    Ok(())
}

/// What a failed download has written is synced as well.
#[test]
fn a_failed_download_syncs_what_it_has() -> Result<()> {
    static SYNCS: AtomicUsize = AtomicUsize::new(0);
    let contents = vec![7; CHUNK + 5];
    let files = [Sidecar {
        name: "big".into(),
        bytes: contents.len() as u64,
        chunks: contents.chunks(CHUNK).map(digest).collect(),
    }];
    let first = format!("/{}", files[0].chunks[0]);
    let address = serve(move |path, _, stream| match path == first {
        true => reply(stream, "200 OK", &contents[..CHUNK]),
        false => reply(stream, "404 Not Found", b""),
    });
    let source = HttpSource::new(&address)?;
    let tmp = tempfile::tempdir()?;
    let result = fetch::download_with(
        &source,
        tmp.path(),
        &files,
        None,
        1,
        None,
        |_| {
            SYNCS.fetch_add(1, Ordering::SeqCst);
            Ok(())
        },
        None,
    );
    assert!(format!("{:#}", result.unwrap_err()).contains("404"));
    assert!(SYNCS.load(Ordering::SeqCst) > 0);
    Ok(())
}

/// The disk refuses data some time after it was written, once, while several workers write one file.
#[test]
fn a_late_write_error_stops_the_download() -> Result<()> {
    static SYNCS: AtomicUsize = AtomicUsize::new(0);
    let contents: Vec<u8> = (0..CHUNK * 6).map(|n| (n / 1_000) as u8).collect();
    let files = [Sidecar {
        name: "big".into(),
        bytes: contents.len() as u64,
        chunks: contents.chunks(CHUNK).map(digest).collect(),
    }];
    let objects: HashMap<String, Vec<u8>> = contents
        .chunks(CHUNK)
        .map(|part| (format!("/{}", digest(part)), part.to_vec()))
        .collect();
    let address = serve(move |path, _, stream| reply(stream, "200 OK", &objects[path]));
    let source = HttpSource::new(&address)?;
    let tmp = tempfile::tempdir()?;
    let get = |sync| fetch::download_with(&source, tmp.path(), &files, None, 4, None, sync, None);
    let err = get(|file| {
        // Only after something was written.
        let is_first = file.metadata()?.len() > 0 && SYNCS.fetch_add(1, Ordering::SeqCst) == 0;
        match is_first {
            true => Err(std::io::Error::other("the disk is broken")),
            false => Ok(()),
        }
    });
    let err = format!("{:#}", err.unwrap_err());
    assert!(err.contains("write big: the disk is broken"), "{err}");
    get(std::fs::File::sync_data)?;
    assert_eq!(fs::read(tmp.path().join("big"))?, contents);
    Ok(())
}

const GENESIS: u64 = 1_000;

fn header() -> BlockHeader {
    BlockHeader {
        number: 77,
        timestamp: GENESIS + 12 * 50,
        state_root: H256::repeat_byte(3),
        base_fee_per_gas: Some(7),
        ..Default::default()
    }
}

/// A beacon node that serves `blocks` by slot, as (body, finalized, is full block only).
fn beacon(blocks: Vec<(u64, serde_json::Value, serde_json::Value, bool)>) -> BeaconNode {
    let address = serve(move |path, _, stream| {
        let block = |full: bool| {
            let slot: u64 = path.rsplit('/').next().unwrap().parse().unwrap();
            blocks
                .iter()
                .find(|(number, _, _, only_full)| *number == slot && (full || !only_full))
                .map(|(_, body, finalized, _)| {
                    let mut answer = json!({
                        "data": {"message": {"slot": slot.to_string(), "body": body}}
                    });
                    if !finalized.is_null() {
                        answer["finalized"] = finalized.clone();
                    }
                    answer
                })
        };
        let answer = match path {
            "/key/eth/v1/beacon/genesis" => {
                Some(json!({"data": {"genesis_time": GENESIS.to_string()}}))
            }
            "/key/eth/v1/beacon/headers/finalized" => blocks.last().map(
                |(slot, ..)| json!({"data": {"header": {"message": {"slot": slot.to_string()}}}}),
            ),
            "/key/eth/v1/config/spec" => Some(json!({"data": {"SLOT_DURATION_MS": "12000"}})),
            p if p.starts_with("/key/eth/v1/beacon/blinded_blocks/") => block(false),
            p if p.starts_with("/key/eth/v2/beacon/blocks/") => block(true),
            _ => None,
        };
        match answer {
            Some(answer) => reply(stream, "200 OK", answer.to_string().as_bytes()),
            None => reply(stream, "404 Not Found", b"{}"),
        }
    });
    BeaconNode::new(&format!("{address}/key"), false).unwrap()
}

fn payload(header: &BlockHeader, hash: H256) -> serde_json::Value {
    json!({"execution_payload_header": {
        "block_hash": format!("{hash:#x}"),
        "block_number": header.number.to_string(),
        "state_root": format!("{:#x}", header.state_root),
    }})
}

fn bid(parent: H256, block: H256) -> serde_json::Value {
    json!({"signed_execution_payload_bid": {"message": {
        "parent_block_hash": format!("{parent:#x}"),
        "block_hash": format!("{block:#x}"),
    }}})
}

#[test]
fn payload_blocks_confirm_only_the_same_finalized_hash() -> Result<()> {
    let header = header();
    let hash = header.compute_block_hash(&NativeCrypto);
    let other = H256::repeat_byte(9);
    let ask = |body, finalized| beacon(vec![(50, body, finalized, false)]).ask(&header, hash);
    assert_eq!(ask(payload(&header, hash), json!(true))?, Answer::Finalized);
    for unfinished in [json!(false), json!(null), json!("true")] {
        assert_eq!(
            ask(payload(&header, hash), unfinished)?,
            Answer::NotFinalized
        );
    }
    assert!(matches!(
        ask(payload(&header, other), json!(true))?,
        Answer::Wrong(_)
    ));
    // The hash fixes the state root, so a contradiction is a broken node, not an answer.
    let mut lying = payload(&header, hash);
    lying["execution_payload_header"]["state_root"] = json!(format!("{other:#x}"));
    assert!(ask(lying, json!(true)).is_err());
    assert!(ask(json!({}), json!(true)).is_err());
    assert_eq!(beacon(vec![]).ask(&header, hash)?, Answer::Unknown);

    let mut between = header.clone();
    between.timestamp += 1;
    let node = beacon(vec![(50, payload(&header, hash), json!(true), false)]);
    assert!(matches!(node.ask(&between, hash)?, Answer::Wrong(_)));
    between.timestamp = GENESIS - 12;
    assert!(matches!(node.ask(&between, hash)?, Answer::Wrong(_)));
    Ok(())
}

#[test]
fn bids_need_a_finalized_successor_that_built_on_them() -> Result<()> {
    let header = header();
    let hash = header.compute_block_hash(&NativeCrypto);
    let (before, after) = (H256::repeat_byte(1), H256::repeat_byte(2));
    let yes = || json!(true);
    let ask = |blocks| beacon(blocks).ask(&header, hash);
    let own = || (50, bid(before, hash), json!(true), true);
    // Slots 51 and 52 were missed.
    assert_eq!(
        ask(vec![own(), (53, bid(hash, after), yes(), true)])?,
        Answer::Finalized
    );
    // The payload was promised but withheld.
    assert!(matches!(
        ask(vec![
            own(),
            (51, bid(before, after), yes(), true),
            (52, bid(hash, after), yes(), true)
        ])?,
        Answer::Wrong(_)
    ));
    assert_eq!(
        ask(vec![own(), (51, bid(hash, after), json!(false), true)])?,
        Answer::NotFinalized
    );
    assert_eq!(ask(vec![own()])?, Answer::NotFinalized);
    assert_eq!(
        ask(vec![(50, bid(before, hash), json!(false), true)])?,
        Answer::NotFinalized
    );
    assert!(matches!(
        ask(vec![(50, bid(hash, after), yes(), true)])?,
        Answer::Wrong(_)
    ));
    Ok(())
}

#[test]
fn several_beacon_nodes_must_agree() -> Result<()> {
    let header = header();
    let hash = header.compute_block_hash(&NativeCrypto);
    let good = || beacon(vec![(50, payload(&header, hash), json!(true), false)]);
    let other = || {
        let body = payload(&header, H256::repeat_byte(9));
        beacon(vec![(50, body, json!(true), false)])
    };
    assert_eq!(
        ask_all(&[good(), good()], &header, hash)?,
        Answer::Finalized
    );
    assert!(ask_all(&[good(), other()], &header, hash).is_err());
    assert!(ask_all(&[other(), good()], &header, hash).is_err());
    assert_eq!(
        ask_all(&[good(), beacon(vec![])], &header, hash)?,
        Answer::Unknown
    );
    // An alarm is not hidden by a node that knows less, in any order, and neither is a
    // contradiction.
    let early = || beacon(vec![(50, payload(&header, hash), json!(false), false)]);
    for nodes in [
        [early(), other()],
        [other(), early()],
        [beacon(vec![]), other()],
    ] {
        let answer = ask_all(&nodes, &header, hash)?;
        assert!(matches!(answer, Answer::Wrong(_)), "{answer:?}");
    }
    assert!(ask_all(&[early(), good(), other()], &header, hash).is_err());
    assert_eq!(good().finalized_time()?, GENESIS + 50 * 12);
    assert!(beacon(vec![]).finalized_time().is_err());
    for (url, allowed) in [
        ("https://node.example", true),
        ("http://127.0.0.1:5052", true),
        ("http://[::1]:5052", true),
        ("http://10.0.0.1:5052", false),
        ("http://localhost.example", false),
        ("file:///etc/passwd", false),
    ] {
        assert_eq!(BeaconNode::new(url, false).is_ok(), allowed, "{url}");
    }
    assert!(BeaconNode::new("http://10.0.0.1:5052", true).is_ok());
    Ok(())
}

#[test]
fn indexes_are_bounded_and_sorted() -> Result<()> {
    let entry = |number| {
        let header = BlockHeader { number, ..header() };
        json!({
            "manifest": "ab".repeat(32),
            "header": format!("0x{}", hex::encode(header.encode_to_vec())),
            "bytes": 1,
        })
    };
    let parse = |value: serde_json::Value| parse_index(value.to_string().as_bytes());
    let mut path = entry(9);
    path["manifest"] = json!("../../etc/passwd");
    let index = json!({"version": 1, "snapshots": [entry(5), path, entry(8), entry(6)]});
    let numbers: Vec<_> = parse(index)?.iter().map(|c| c.header.number).collect();
    assert_eq!(numbers, [8, 6, 5]);
    for bad in [
        json!({"version": 2, "snapshots": []}),
        json!({"version": 1, "snapshots": [], "extra": 1}),
        json!({"version": 1, "snapshots": vec![entry(1); MAX_ENTRIES + 1]}),
    ] {
        assert!(parse(bad).is_err());
    }
    Ok(())
}

#[test]
fn staging_is_private_and_exclusive() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = Staging::path_for(&tmp.path().join("mainnet"))?;
    let staging = Staging::open(path.clone())?;
    assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o700);
    assert!(Staging::open(path.clone()).is_err());
    staging.write("manifest", "abc")?;
    drop(staging);
    let staging = Staging::open(path.clone())?;
    assert_eq!(staging.read("manifest")?.as_deref(), Some("abc"));
    staging.discard()?;
    assert_eq!(staging.read("manifest")?, None);
    staging.delete()?;
    assert!(!path.exists());
    std::os::unix::fs::symlink(tmp.path(), &path)?;
    assert!(Staging::open(path).is_err());
    assert!(Staging::path_for(Path::new("..")).is_err());
    Ok(())
}
