//! Publish to a small S3 server that can refuse writes at any point.
use super::*;
use crate::{digest, download::Index};
use ethrex_common::types::BlockHeader;
use ethrex_rlp::encode::RLPEncode;
use serde_json::json;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
};

const HOUR: u64 = 3_600;
const START: u64 = 1_798_761_600;

#[derive(Default)]
struct State {
    /// Contents and time of the last change, by name below the prefix.
    objects: BTreeMap<String, (Vec<u8>, u64)>,
    now: u64,
    /// Successful writes, as method and name.
    writes: Vec<(String, String)>,
    /// Refuse every write after this many.
    writes_left: Option<usize>,
    /// Seconds that pass with each write.
    seconds_per_write: u64,
    /// Refuse reads of this object.
    unreadable: Option<String>,
}

#[derive(Clone)]
struct FakeS3 {
    address: String,
    state: Arc<Mutex<State>>,
}

impl FakeS3 {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/bucket/chain", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State {
            now: START,
            ..Default::default()
        }));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (stream, state) = (stream.unwrap(), shared.clone());
                std::thread::spawn(move || answer(stream, &state));
            }
        });
        Self { address, state }
    }

    fn bucket(&self) -> Bucket {
        Bucket::new(HttpSource::for_tests(&self.address).unwrap()).unwrap()
    }

    fn with<T>(&self, work: impl FnOnce(&mut State) -> T) -> T {
        work(&mut self.state.lock().unwrap())
    }

    fn put(&self, name: &str, data: &[u8]) {
        self.with(|state| {
            let now = state.now;
            state.objects.insert(name.into(), (data.to_vec(), now));
        });
    }

    fn has(&self, name: &str) -> bool {
        self.with(|state| state.objects.contains_key(name))
    }

    /// The listed snapshots. Whatever happened, all their objects have to be there.
    fn listed(&self) -> Vec<String> {
        self.with(|state| {
            let Some((raw, _)) = state.objects.get(INDEX) else {
                return vec![];
            };
            let index: Index = serde_json::from_slice(raw).unwrap();
            for entry in &index.snapshots {
                complete(state, &entry.manifest);
            }
            index.snapshots.into_iter().map(|e| e.manifest).collect()
        })
    }

    fn is_complete(&self, manifest: &str) {
        self.with(|state| complete(state, manifest));
    }
}

fn complete(state: &State, manifest: &str) {
    let read = |id: &str| Ok(state.objects.get(id).context("missing manifest")?.0.clone());
    for (name, bytes) in objects_of(manifest, read).unwrap() {
        let (data, _) = state.objects.get(&name).expect("missing object");
        assert_eq!((data.len() as u64, digest(data)), (bytes, name));
    }
    assert!(state.objects.contains_key(&format!("{manifest}.sig")));
}

fn answer(mut stream: TcpStream, state: &Mutex<State>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut words = line.split(' ');
    let (method, target) = (words.next().unwrap(), words.next().unwrap().to_owned());
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        headers.insert(name.to_lowercase(), value.trim().to_owned());
    }
    let length = headers
        .get("content-length")
        .map_or(0, |n| n.parse().unwrap());
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    assert!(headers["authorization"].contains("x-amz-content-sha256"));
    assert_eq!(headers["x-amz-content-sha256"], digest(&body));

    let mut state = state.lock().unwrap();
    let (status, body) = if let Some(query) = target.strip_prefix("/bucket?") {
        ("200 OK", list(&state, query).into_bytes())
    } else {
        let name = target.strip_prefix("/bucket/chain/").unwrap().to_owned();
        if method == "GET" {
            match state.objects.get(&name) {
                _ if state.unreadable.as_ref() == Some(&name) => ("403 Forbidden", vec![]),
                Some((data, _)) => ("200 OK", data.clone()),
                None => ("404 Not Found", vec![]),
            }
        } else if state.writes_left == Some(0) {
            ("403 Forbidden", vec![])
        } else {
            state.writes_left = state.writes_left.map(|left| left - 1);
            state.writes.push((method.to_owned(), name.clone()));
            state.now += state.seconds_per_write;
            if method == "PUT" {
                let cache = match name.as_str() {
                    RETIRED => NO_CACHE,
                    name if object(Path::new(""), name).is_ok() => FOREVER,
                    _ => BRIEFLY,
                };
                assert_eq!(headers["cache-control"], cache);
                let now = state.now;
                state.objects.insert(name, (body, now));
                ("200 OK", vec![])
            } else {
                assert_eq!(method, "DELETE");
                state.objects.remove(&name);
                ("204 No Content", vec![])
            }
        }
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
}

/// Three objects per page. Tokens hold characters that have to be encoded.
fn list(state: &State, query: &str) -> String {
    assert!(query.ends_with("list-type=2&prefix=chain%2F"), "{query}");
    let after = query
        .strip_prefix("continuation-token=")
        .map(|rest| rest.split('&').next().unwrap())
        .map(|token| token.strip_prefix("%2B%2F").unwrap().to_owned());
    let mut rest = state
        .objects
        .iter()
        .filter(|(name, _)| after.as_ref().is_none_or(|after| *name > after));
    let page: Vec<_> = rest.by_ref().take(3).collect();
    let more = rest.next().is_some();
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Name>bucket</Name><IsTruncated>{more}</IsTruncated>"
    );
    for (name, (data, modified)) in &page {
        let t = timestamp(*modified);
        let modified = format!(
            "{}-{}-{}T{}:{}:{}.000Z",
            &t[..4],
            &t[4..6],
            &t[6..8],
            &t[9..11],
            &t[11..13],
            &t[13..15]
        );
        xml += &format!(
            "<Contents><Key>chain/{name}</Key><LastModified>{modified}</LastModified><ETag>\"x\"</ETag><Size>{}</Size><StorageClass>STANDARD</StorageClass></Contents>",
            data.len()
        );
    }
    if more {
        xml += &format!(
            "<NextContinuationToken>+/{}</NextContinuationToken>",
            page.last().unwrap().0
        );
    }
    xml + "</ListBucketResult>"
}

fn put_signature(objects: &Path, id: &str) {
    let statement = sign::Statement {
        manifest: id.to_owned(),
        history_from: 0,
        chain_config: Default::default(),
        data_epoch: None,
        finalized: Default::default(),
    };
    sign::Signer::for_tests().sign(objects, &statement).unwrap();
}

/// What `pack-dir --index --signing-key` leaves behind for a database with these files.
fn pack(number: u64, contents: &[&str]) -> (tempfile::TempDir, String) {
    pack_chain(1, number, contents)
}

fn pack_chain(chain: u64, number: u64, contents: &[&str]) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let put = |data: &[u8]| {
        fs::write(dir.path().join(digest(data)), data).unwrap();
        digest(data)
    };
    let checkpoint = json!({"block_number": number, "block_hash": "0x", "state_root": "0x"});
    let files: Vec<_> = contents
        .iter()
        .enumerate()
        .map(|(index, text)| {
            json!({"name": index.to_string(), "bytes": text.len(), "chunks": [put(text.as_bytes())]})
        })
        .collect();
    let state = format!("state {number}");
    let state = json!({"version": 1, "checkpoint": checkpoint, "bytes": state.len(),
        "chunks": [put(state.as_bytes())]});
    let bundle = json!({
        "version": 3,
        "anchor": {"chain_id": chain, "genesis_hash": "0x", "checkpoint": checkpoint},
        "state_manifest": put(state.to_string().as_bytes()),
        "files": files,
    });
    let id = put(bundle.to_string().as_bytes());
    put_signature(dir.path(), &id);
    let header = BlockHeader {
        number,
        base_fee_per_gas: Some(7),
        ..Default::default()
    };
    let header = format!("0x{}", hex::encode(header.encode_to_vec()));
    let index =
        json!({"version": 1, "snapshots": [{"manifest": id, "header": header, "bytes": 1}]});
    fs::write(dir.path().join(INDEX), index.to_string()).unwrap();
    (dir, id)
}

fn args(objects: &Path) -> Publish {
    Publish {
        objects: objects.to_owned(),
        bucket: String::new(),
        keep: 2,
        grace_hours: 24,
        jobs: 4,
        trusted_key: None,
        allow_unsigned: false,
        dry_run: false,
    }
}

fn at(server: &FakeS3, now: u64, args: &Publish) -> Result<serde_json::Value> {
    server.with(|state| state.now = now);
    publish(args, &server.bucket(), &|| {
        Ok(server.with(|state| state.now))
    })
}

/// Clients would refuse it, and it would take the place of one that they accept.
#[test]
fn a_snapshot_with_a_bad_signature_changes_nothing() -> Result<()> {
    let server = FakeS3::start();
    let (good, first) = pack(100, &["same"]);
    let mut one = args(good.path());
    one.keep = 1;
    one.trusted_key = Some(sign::Signer::for_tests().public_key().parse().unwrap());
    at(&server, START, &one)?;
    let before = server.with(|state| state.objects.clone());

    let (dir, id) = pack(101, &["same", "new"]);
    let path = dir.path().join(format!("{id}.sig"));
    let whole = fs::read(&path)?;
    let of_another = fs::read(good.path().join(format!("{first}.sig")))?;
    let mut next = args(dir.path());
    next.keep = 1;
    for bad in [
        &b""[..],
        b"signature",
        &whole[..100],
        &whole[..whole.len() - 1],
        &of_another,
    ] {
        fs::write(&path, bad)?;
        let err = at(&server, START + HOUR, &next).unwrap_err().to_string();
        assert!(err.contains("is damaged or of another"), "{err}");
    }
    fs::write(&path, &whole)?;
    next.trusted_key = Some("11".repeat(32).parse().unwrap());
    let err = at(&server, START + HOUR, &next).unwrap_err().to_string();
    assert!(err.contains("not signed with --trusted-key"), "{err}");
    assert!(server.with(|state| state.objects == before));
    assert_eq!(server.listed(), [first]);
    next.trusted_key = one.trusted_key;
    at(&server, START + HOUR, &next)?;
    assert_eq!(server.listed(), [id]);
    Ok(())
}

#[test]
fn snapshots_come_and_go() -> Result<()> {
    let server = FakeS3::start();
    let mut published = Vec::new();
    server.put("notes.txt", b"not a snapshot object");
    server.put(&format!("other/{}", digest(b"x")), b"x");
    for round in 0..8u64 {
        let now = START + round * 12 * HOUR;
        // One file never changes, one changes in every round, and one in every other round.
        let (dir, id) = pack(
            100 + round,
            &[
                "same",
                &format!("new {round}"),
                &format!("some {}", round / 2),
            ],
        );
        let before = server.with(|state| {
            state.writes.clear();
            state.objects.clone()
        });
        let mut args = args(dir.path());
        args.dry_run = true;
        let planned = at(&server, now, &args)?;
        assert!(server.with(|state| state.writes.is_empty() && state.objects == before));
        args.dry_run = false;
        let result = at(&server, now, &args)?;
        for field in ["uploaded_objects", "deleted_objects", "deleted_bytes"] {
            assert_eq!(planned[field], result[field], "{field}");
        }
        published.push(id);

        // Only what changed is uploaded: the state, two manifests and one or two files.
        let expected = match round {
            0 => 6,
            odd if odd % 2 == 1 => 4,
            _ => 5,
        };
        assert_eq!(result["uploaded_objects"], expected);
        let newest: Vec<_> = published.iter().rev().take(2).cloned().collect();
        assert_eq!(server.listed(), newest);
        // Everything is uploaded before the index, and the index is written before any deletion.
        let writes = server.with(|state| state.writes.clone());
        let index = writes.iter().position(|(_, name)| name == INDEX).unwrap();
        let last_upload = writes
            .iter()
            .rposition(|(method, name)| method == "PUT" && is_ours(name));
        assert!(last_upload.unwrap() < index);
        let first_delete = writes.iter().position(|(method, _)| method == "DELETE");
        assert!(first_delete.is_none_or(|at| at > index));

        // A snapshot leaves the index two rounds after it came and stays for another 24 hours.
        for (age, id) in published.iter().rev().enumerate() {
            if age < 4 {
                server.is_complete(id);
            } else {
                assert!(!server.has(id) && !server.has(&format!("{id}.sig")));
            }
        }
        assert_eq!(result["deleted_objects"] != 0, round >= 4);
        assert!(server.has(&digest(b"same")));
        assert!(!server.has(&digest(b"new 0")) || round < 4);
        assert!(server.has("notes.txt") && server.has(&format!("other/{}", digest(b"x"))));

        // Doing it again changes nothing.
        let again = at(&server, now, &args)?;
        assert_eq!(
            (&again["uploaded_objects"], &again["deleted_objects"]),
            (&json!(0), &json!(0))
        );
    }
    Ok(())
}

/// A snapshot in smaller objects needs those, and not the chunks they stand for.
#[test]
fn packed_snapshots_are_published_whole() -> Result<()> {
    use crate::packing::{Format, Packer, Packing};
    let server = FakeS3::start();
    let mut ids = Vec::new();
    let database = tempfile::tempdir()?;
    let database = {
        let path = database.path().join("ethrexdb.dat");
        crate::packing::tests::database(&path)?;
        fs::File::open(path)?
    };
    for round in 0..2u64 {
        let (dir, raw) = pack(100 + round, &["same", &format!("new {round}")]);
        let read = |id: &str| fs::read(dir.path().join(id));
        let put = |data: &[u8]| -> Result<String> {
            fs::write(dir.path().join(digest(data)), data)?;
            Ok(digest(data))
        };
        let mut bundle: Bundle = serde_json::from_slice(&read(&raw)?)?;
        let mut state: Manifest = serde_json::from_slice(&read(&bundle.state_manifest)?)?;
        let packer = Packer::new(dir.path(), Format::Columns, &database)?;
        let mut packed_state =
            packer.file("ethrexdb.dat", &database, Some(&|page, _| page % 2 == 0))?;
        assert!(!packed_state.hashes.is_empty());
        state.chunks = std::mem::take(&mut packed_state.chunks);
        state.bytes = database.metadata()?.len();
        bundle.state_manifest = put(&serde_json::to_vec(&state)?)?;
        let open = |id: &str| fs::File::open(dir.path().join(id));
        let files = bundle.files.iter();
        let files = files
            .map(|file| {
                let file = packer.file(&file.name, &open(&file.chunks[0])?, None)?;
                Ok(file.objects)
            })
            .collect::<Result<_>>()?;
        let packing = Packing::new(packer.finish()?, packed_state, files);
        bundle.version = 4;
        bundle.packing = Some(put(&serde_json::to_vec(&packing)?)?);
        let id = put(&serde_json::to_vec(&bundle)?)?;
        put_signature(dir.path(), &id);
        let index = fs::read_to_string(dir.path().join(INDEX))?.replace(&raw, &id);
        fs::write(dir.path().join(INDEX), index)?;

        let mut args = args(dir.path());
        args.keep = 1;
        at(&server, START + round * HOUR, &args)?;
        assert_eq!(server.listed(), [id.as_str()]);
        assert!(server.has(bundle.packing.as_ref().unwrap()));
        assert!(packing.slots_file().bytes > 0);
        assert!(packing.objects().all(|(id, _)| server.has(id)));
        assert!(!server.has(&state.chunks[0]) && !server.has(&bundle.files[1].chunks[0]));
        ids.push((id, bundle.files[1].chunks[0].clone(), packing));

        // A version that does not go with the contents is refused.
        bundle.version = 3;
        let wrong = put(&serde_json::to_vec(&bundle)?)?;
        assert!(objects_of(&wrong, |id| Ok(read(id)?)).is_err());
    }
    // The first snapshot goes away after the grace period, except for what the second needs.
    let (dir, _) = pack(200, &["same"]);
    let mut args = args(dir.path());
    args.keep = 1;
    at(&server, START + 26 * HOUR, &args)?;
    assert!(!server.has(&ids[0].0));
    server.is_complete(&ids[1].0);
    Ok(())
}

/// Rewrite the packed snapshot of [`pack`] so that its files need something.
fn require(dir: &Path, id: &str, need: &str) -> String {
    let mut bundle: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join(id)).unwrap()).unwrap();
    bundle["requires"] = json!([need]);
    let data = bundle.to_string();
    let new = digest(data.as_bytes());
    fs::write(dir.join(&new), data).unwrap();
    put_signature(dir, &new);
    let index = fs::read_to_string(dir.join(INDEX)).unwrap();
    fs::write(dir.join(INDEX), index.replace(id, &new)).unwrap();
    new
}

/// An old publisher neither publishes, replaces nor deletes what it does not understand.
#[test]
fn snapshots_for_newer_versions_are_left_alone() -> Result<()> {
    let server = FakeS3::start();
    let (dir, id) = pack(100, &["one"]);
    let id = require(dir.path(), &id, "code-slab-2");
    at(&server, START, &args(dir.path()))?;
    assert_eq!(server.listed(), [id]);

    let unchanged = |result: Result<serde_json::Value>, before: State| {
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("state-7") && err.contains("Update"), "{err}");
        server.with(|state| {
            assert!(state.writes.is_empty(), "{:?}", state.writes);
            assert!(state.objects == before.objects);
        });
    };
    let clear = || {
        server.with(|state| {
            state.writes.clear();
            State {
                objects: state.objects.clone(),
                ..Default::default()
            }
        })
    };
    // Its own snapshot.
    let (newer, id) = pack(101, &["two"]);
    let id = require(newer.path(), &id, "state-7");
    let before = clear();
    unchanged(at(&server, START + HOUR, &args(newer.path())), before);

    // One that a newer publisher has listed.
    for entry in fs::read_dir(newer.path())? {
        let entry = entry?;
        let name = entry.file_name().into_string().unwrap();
        server.put(&name, &fs::read(entry.path())?);
    }
    let (dir, _) = pack(102, &["three"]);
    let before = clear();
    unchanged(at(&server, START + 2 * HOUR, &args(dir.path())), before);
    assert!(server.has(&id));
    Ok(())
}

#[test]
fn unknown_objects_go_only_when_old() -> Result<()> {
    let server = FakeS3::start();
    let (dir, _) = pack(1, &["a"]);
    at(&server, START, &args(dir.path()))?;
    let (old, young) = (digest(b"old"), digest(b"young"));
    server.put(&old, b"old");
    server.with(|state| state.now += 20 * HOUR);
    server.put(&young, b"young");
    at(&server, START + 25 * HOUR, &args(dir.path()))?;
    assert!(!server.has(&old) && server.has(&young));
    // A leftover that a new snapshot needs is used and stays.
    let (dir, _) = pack(2, &["young"]);
    let result = at(&server, START + 60 * HOUR, &args(dir.path()))?;
    assert_eq!(result["uploaded_objects"], 3);
    assert!(server.has(&young));
    server.listed();
    Ok(())
}

/// Stop after every possible number of writes. Clients must always find complete snapshots, and
/// the next run must finish the work.
#[test]
fn an_interruption_never_breaks_a_listed_snapshot() -> Result<()> {
    let packs: Vec<_> = (0..5)
        .map(|n| pack(n, &["same", &format!("new {n}")]))
        .collect();
    for writes in 0.. {
        let server = FakeS3::start();
        for (round, (dir, _)) in packs[..4].iter().enumerate() {
            at(&server, START + round as u64 * 12 * HOUR, &args(dir.path()))?;
        }
        let args = args(packs[4].0.path());
        let now = START + 48 * HOUR;
        server.with(|state| state.writes_left = Some(writes));
        let result = at(&server, now, &args);
        let listed = server.listed();
        assert_eq!(listed.len(), 2);
        // The one that just left the index may still be downloading.
        for (_, id) in &packs[1..4] {
            server.is_complete(id);
        }
        let done = result.is_ok();
        server.with(|state| state.writes_left = None);
        at(&server, now + HOUR, &args)?;
        assert_eq!(server.listed(), [packs[4].1.clone(), packs[3].1.clone()]);
        assert!(!server.has(&packs[0].1) && !server.has(&digest(b"new 0")));
        let later = now + 23 * HOUR;
        at(&server, later, &args)?;
        // Leaving the index is dated by the run that succeeded, never earlier.
        server.is_complete(&packs[2].1);
        if done {
            assert!(writes > 10, "{writes}");
            return Ok(());
        }
    }
    Ok(())
}

#[test]
fn doubt_stops_publishing_or_deleting() -> Result<()> {
    let server = FakeS3::start();
    let packs: Vec<_> = (0..3).map(|n| pack(n, &[&format!("new {n}")])).collect();
    for (round, (dir, _)) in packs[..2].iter().enumerate() {
        at(&server, START + round as u64 * HOUR, &args(dir.path()))?;
    }
    let orphan = digest(b"orphan");
    server.put(&orphan, b"orphan");
    let now = START + 100 * HOUR;
    let newest = args(packs[2].0.path());
    let refused = |reason: &str, args: &Publish| {
        let before = server.with(|state| state.objects.clone());
        let err = format!("{:#}", at(&server, now, args).unwrap_err());
        assert!(err.contains(reason), "{err}");
        assert!(server.with(|state| state.objects == before), "{reason}");
    };

    // Not being allowed to read the index is not the same as there being none.
    for name in [INDEX, RETIRED] {
        server.with(|state| state.unreadable = Some(name.into()));
        refused("403", &newest);
    }
    server.with(|state| state.unreadable = None);
    let index = server.with(|state| state.objects[INDEX].0.clone());
    server.put(INDEX, b"{}");
    refused("malformed", &newest);
    server.put(INDEX, &index);

    let signature = packs[2].0.path().join(format!("{}.sig", packs[2].1));
    fs::rename(&signature, signature.with_extension("away"))?;
    refused("--signing-key", &newest);
    fs::rename(signature.with_extension("away"), &signature)?;
    // A damaged local object is noticed before anything refers to it.
    let object = packs[2].0.path().join(digest(b"new 2"));
    fs::write(&object, b"new X")?;
    let err = at(&server, now, &newest).unwrap_err();
    assert!(format!("{err:#}").contains("corrupt object"), "{err:#}");
    assert_eq!(server.with(|state| state.objects[INDEX].0.clone()), index);
    fs::write(&object, b"new 2")?;

    // What is listed has to be of the same chain, so it has to be readable.
    server.with(|state| state.unreadable = Some(packs[1].1.clone()));
    refused("403", &newest);
    server.with(|state| state.unreadable = None);
    refused(
        "another chain",
        &args(pack_chain(2, 9, &["other chain"]).0.path()),
    );

    // If a kept manifest is lost, its chunks are unknown and nothing may go.
    let lost = server.with(|state| state.objects.remove(&packs[1].1).unwrap());
    let err = format!("{:#}", at(&server, now, &newest).unwrap_err());
    assert!(err.contains("Nothing was deleted"), "{err}");
    assert!(server.has(&orphan) && server.has(&packs[0].1));
    server.with(|state| state.objects.insert(packs[1].1.clone(), lost));
    assert_eq!(server.listed(), [packs[2].1.clone(), packs[1].1.clone()]);
    at(&server, now, &newest)?;
    assert!(!server.has(&orphan) && server.has(&packs[0].1));

    // An older snapshot than those listed would never be offered to anyone.
    refused("newer snapshots", &args(packs[0].0.path()));
    Ok(())
}

#[test]
fn the_grace_period_starts_when_a_snapshot_leaves() -> Result<()> {
    let server = FakeS3::start();
    let packs: Vec<_> = (0..4).map(|n| pack(n, &[&format!("new {n}")])).collect();
    let mut args: Vec<_> = packs.iter().map(|(dir, _)| args(dir.path())).collect();
    for args in &mut args {
        args.keep = 1;
    }
    at(&server, START, &args[0])?;
    // The upload takes hours. The first snapshot is listed until its end.
    server.with(|state| state.seconds_per_write = 3 * HOUR);
    at(&server, START + 12 * HOUR, &args[1])?;
    server.with(|state| state.seconds_per_write = 0);
    at(&server, START + 40 * HOUR, &args[1])?;
    server.is_complete(&packs[0].1);

    // Listed again, but the index could not be written: the old protection still holds.
    args[0].keep = 2;
    let writes = server.with(|state| {
        state.writes.clear();
        state.objects[RETIRED].0.clone()
    });
    at(&server, START + 41 * HOUR, &args[0])?;
    let until_index = server.with(|state| {
        let index = state.writes.iter().position(|(_, name)| name == INDEX);
        state.objects.insert(RETIRED.into(), (writes, state.now));
        index.unwrap()
    });
    let only_new = fs::read(packs[1].0.path().join(INDEX))?;
    server.put(INDEX, &only_new);
    server.with(|state| state.writes_left = Some(until_index));
    assert!(at(&server, START + 41 * HOUR, &args[0]).is_err());
    server.with(|state| state.writes_left = None);
    at(&server, START + 42 * HOUR, &args[2])?;
    server.is_complete(&packs[0].1);
    server.is_complete(&packs[1].1);
    Ok(())
}

/// Both reproduced by reviewers: neither a lost record nor slow writes may shorten the period.
#[test]
fn a_lost_record_or_slow_writes_keep_the_grace_period() -> Result<()> {
    let server = FakeS3::start();
    let packs: Vec<_> = (0..3).map(|n| pack(n, &[&format!("new {n}")])).collect();
    for (round, (dir, _)) in packs.iter().enumerate() {
        at(&server, START + round as u64 * 12 * HOUR, &args(dir.path()))?;
    }
    server.with(|state| state.objects.remove(RETIRED));
    let newest = args(packs[2].0.path());
    at(&server, START + 25 * HOUR, &newest)?;
    at(&server, START + 48 * HOUR, &newest)?;
    server.is_complete(&packs[0].1);
    at(&server, START + 49 * HOUR, &newest)?;
    assert!(!server.has(&packs[0].1));

    let server = FakeS3::start();
    let mut slow = args(packs[1].0.path());
    slow.keep = 1;
    at(&server, START, &args(packs[0].0.path()))?;
    server.with(|state| state.seconds_per_write = 30);
    at(&server, START + 12 * HOUR, &slow)?;
    server.with(|state| state.seconds_per_write = 0);
    let record = server.with(|state| {
        let writes = state.writes.iter().rev();
        assert!(writes.clone().take(2).any(|(_, name)| name == INDEX));
        serde_json::from_slice::<Retired>(&state.objects[RETIRED].0).unwrap()
    });
    // The index was the last write but one.
    let left = server.with(|state| state.now) - 30;
    assert_eq!(record.snapshots[&packs[0].1], Some(left));
    at(&server, left + 24 * HOUR - 1, &slow)?;
    server.is_complete(&packs[0].1);
    at(&server, left + 24 * HOUR, &slow)?;
    assert!(!server.has(&packs[0].1));
    Ok(())
}

#[test]
fn a_lost_index_deletes_nothing_at_once() -> Result<()> {
    let server = FakeS3::start();
    let packs: Vec<_> = (0..3).map(|n| pack(n, &[&format!("new {n}")])).collect();
    at(&server, START, &args(packs[0].0.path()))?;
    at(&server, START + 12 * HOUR, &args(packs[1].0.path()))?;
    server.with(|state| state.objects.remove(INDEX));
    let lost = START + 100 * HOUR;
    let newest = args(packs[2].0.path());
    for now in [lost, lost + 23 * HOUR] {
        at(&server, now, &newest)?;
        server.is_complete(&packs[0].1);
        server.is_complete(&packs[1].1);
    }
    at(&server, lost + 24 * HOUR, &newest)?;
    assert!(!server.has(&packs[0].1) && !server.has(&packs[1].1));
    assert_eq!(server.listed(), [packs[2].1.clone()]);
    Ok(())
}

#[test]
fn times_and_addresses_are_read_strictly() {
    let time = compact_time("2026-12-28T03:04:05.678Z");
    assert_eq!(time.as_deref(), Some("20261228T030405"));
    for wrong in [
        "",
        "yesterday",
        "Mon, 28 Dec 2026 03:04:05 GMT",
        "2026-12-28 03:04:05",
    ] {
        assert_eq!(compact_time(wrong), None);
    }
    for (address, valid) in [
        ("http://127.0.0.1/bucket", true),
        ("http://127.0.0.1/bucket/a/b/", true),
        ("http://127.0.0.1", false),
        ("http://127.0.0.1/bucket//a", false),
        ("http://127.0.0.1/bucket/a%20b", false),
    ] {
        let bucket = Bucket::new(HttpSource::for_tests(address).unwrap());
        assert_eq!(bucket.is_ok(), valid, "{address}");
    }
}
