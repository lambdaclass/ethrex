use super::*;
use crate::hashes::Known;
use anyhow::Context;
use ethrexdb::{
    AccountHash, AccountState, BlockId, Config, Database, EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH,
    FlatBlockUpdate, H256, PosixFileStore, SlotHash as DbSlotHash, U256, keccak256,
};
use std::{fs, sync::Arc};

fn hash(kind: &str, number: usize) -> H256 {
    keccak256(format!("{kind} {number}").as_bytes())
}

/// Contracts of all sizes, whose slots partly have the same hashes, and plain accounts.
pub(crate) fn database(path: &Path) -> Result<()> {
    database_of(path, 3_000, 20_000)
}

/// With so many accounts, and so many slots in the largest contract.
pub(crate) fn database_of(path: &Path, size: usize, most_slots: usize) -> Result<()> {
    let genesis = BlockId {
        number: 0,
        hash: H256([1; 32]),
        state_root: EMPTY_TRIE_HASH,
    };
    let config = Config::default()
        .cache_bytes(16 << 20)
        .async_checkpoint(false);
    let store = Arc::new(PosixFileStore::create_new(path)?);
    let db = Database::create_v6(store, config, genesis)?;
    let mut parent = genesis;
    for round in 1..=3 {
        let (mut accounts, mut storage) = (Vec::new(), Vec::new());
        for number in 0..size {
            let account = AccountHash(hash("account", number));
            let is_contract = number % 3 == 0;
            accounts.push((
                account,
                Some(AccountState {
                    nonce: (number * round) as u64,
                    balance: U256::from_u64((number as u64) << (number % 40)),
                    storage_root: EMPTY_TRIE_HASH,
                    code_hash: match is_contract {
                        true => hash("code", number % 7),
                        false => EMPTY_KECCAK_HASH,
                    },
                }),
            ));
            if is_contract {
                let slots = match number {
                    0 => most_slots,
                    _ if number % 30 == 0 => 400,
                    _ => number % 25,
                };
                let slots = (0..slots).map(|slot| {
                    let common = slot % 2 == 0;
                    let key = match common {
                        true => hash("common", slot),
                        false => hash("own", number * 100_000 + slot),
                    };
                    let mut value = [0; 32];
                    let len = 1 + (slot * 7 + number) % 32;
                    value[32 - len..].copy_from_slice(&hash("value", slot % 90 + round).0[..len]);
                    if slot % 5 == 0 {
                        value[20..].fill(0);
                    }
                    value[8] = 1;
                    (DbSlotHash(key), Some(U256(value)))
                });
                storage.push((account, slots.collect()));
            }
        }
        let update = FlatBlockUpdate {
            parent,
            block_number: round as u64,
            block_hash: hash("block", round),
            accounts,
            storage,
            // Later generations of the storage of some contracts.
            wiped_storages: match round {
                1 => vec![],
                _ => (0..size)
                    .step_by(33)
                    .map(|number| AccountHash(hash("account", number)))
                    .collect(),
            },
        };
        parent = db.commit_flat_v2(update)?.visible.block;
        db.checkpoint_through(parent.hash)?;
    }
    Ok(())
}

fn rlp_header(number: u64, parent: H256, fields: usize) -> Vec<u8> {
    // Strings only, as in all headers so far.
    let mut out = Vec::new();
    let mut add = |bytes: &[u8]| {
        match bytes {
            [byte] if *byte < 0x80 => {}
            _ if bytes.len() < 56 => out.push(0x80 + bytes.len() as u8),
            _ => out.extend([0xb9, (bytes.len() >> 8) as u8, bytes.len() as u8]),
        }
        out.extend_from_slice(bytes);
    };
    let short = |value: u64| {
        let bytes = value.to_be_bytes();
        bytes[value.leading_zeros() as usize / 8..].to_vec()
    };
    for index in 0..fields {
        match index {
            0 => add(&parent.0),
            6 => add(&[number as u8; 256]),
            7 => add(&short(0)),
            8 => add(&short(number)),
            9 => add(&short(30_000_000 - number * 7)),
            10 => add(&short(number * 99)),
            11 => add(&short(1_700_000_000 + number * 12)),
            12 => add(&b"extra data"[..(number % 11) as usize]),
            _ => add(&hash("field", index + number as usize).0),
        }
    }
    let mut list = vec![0xf9, (out.len() >> 8) as u8, out.len() as u8];
    list.extend(out);
    list
}

/// Records of a history segment, mostly headers.
fn segment(len: usize) -> Vec<u8> {
    let (mut out, mut parent) = (Vec::new(), H256([0; 32]));
    let mut number = 0;
    while out.len() < len {
        let value = match number % 1_000 {
            7 => vec![number as u8; 100_000],
            8 => Vec::new(),
            // Two bytes that a shorter encoding would hold in one.
            9 => vec![0xc2, 0x81, 0x05],
            _ => rlp_header(number, parent, 15 + (number % 8) as usize),
        };
        parent = keccak256(&value);
        out.extend_from_slice(b"EDBH");
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
        out.extend_from_slice(&crc32c::crc32c(&value).to_le_bytes());
        out.extend(value);
        number += 1;
    }
    out
}

struct Files {
    dir: tempfile::TempDir,
    names: Vec<&'static str>,
}

fn files() -> Result<Files> {
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join(CHAIN_HISTORY_SUBDIR))?;
    database(&dir.path().join(ETHREXDB_STATE_FILENAME))?;
    let names = vec![
        ETHREXDB_STATE_FILENAME,
        "chain_history/seg-000000.dat",
        "chain_history/seg-000001.dat",
        "ethrexdb.code",
        "metadata.json",
    ];
    let write = |name: &str, data: &[u8]| fs::write(dir.path().join(name), data);
    write(names[1], &segment(2 * CHUNK + 12_345))?;
    // Ends inside a record, holds garbage, and starts again.
    let mut damaged = segment(CHUNK / 2);
    damaged.truncate(CHUNK / 2 - 100);
    damaged.extend_from_slice(&segment(1_000)[..900]);
    write(names[2], &damaged)?;
    write(names[3], &hash("bytecode", 0).0.repeat(10_000))?;
    write(names[4], b"")?;
    Ok(Files { dir, names })
}

type Done = (Packing, Vec<Vec<u8>>, Vec<Sidecar>);

fn pack(files: &Files, objects: &Path, format: Format, known: Option<&Known>) -> Result<Done> {
    let open = |name: &str| File::open(files.dir.path().join(name));
    let packer = Packer::new(objects, format, &open(files.names[0])?)?;
    let (mut contents, mut chunks, mut packed) = (vec![], vec![], vec![]);
    let mut hashes = vec![];
    for name in &files.names {
        let can_be_apart = known.map(|known| |page: u64, count: usize| known.all_of(page, count));
        let can_be_apart = can_be_apart.as_ref().filter(|_| *name == files.names[0]);
        let done = packer.file(name, &open(name)?, can_be_apart.map(|known| known as _))?;
        if can_be_apart.is_some() {
            hashes = done.hashes;
        }
        let content = fs::read(files.dir.path().join(name))?;
        chunks.push(Sidecar {
            name: (*name).into(),
            bytes: content.len() as u64,
            chunks: done.chunks,
        });
        packed.push(done.objects);
        contents.push(content);
    }
    let state = PackedFile {
        chunks: vec![],
        objects: packed.remove(0),
        hashes,
    };
    let packing = Packing::new(packer.finish()?, state, packed);
    Ok((packing, contents, chunks))
}

#[test]
fn every_format_gives_back_every_file() -> Result<()> {
    let files = files()?;
    let (mut sizes, mut whole) = (Vec::new(), Vec::new());
    let known = Known::find(&files.dir.path().join(files.names[0]))?;
    let formats = [
        (Format::Zstd, None),
        (Format::Columns, None),
        (Format::Columns, Some(&known)),
    ];
    for (format, known) in formats {
        let objects = tempfile::tempdir()?;
        let (packing, contents, chunks) = pack(&files, objects.path(), format, known)?;
        packing.check(chunks[0].bytes, &chunks[1..])?;
        let unpacker = Unpacker::new(objects.path(), &packing)?;
        let packed =
            std::iter::once(packing.state()).chain(packing.files().iter().map(Vec::as_slice));
        for (number, ((content, file), packed)) in
            contents.iter().zip(&chunks).zip(packed).enumerate()
        {
            for (index, chunk) in content.chunks(CHUNK).enumerate() {
                let offset = (index * CHUNK) as u64;
                let hashes = packing.state_hashes().get(index).filter(|_| number == 0);
                let (packed, id) = (&packed[index], &file.chunks[index]);
                let back = unpacker.chunk(packed, hashes, id, offset, chunk.len())?;
                assert!(back == chunk, "{} {index}", file.name);
            }
        }
        let Packed(id, size) = &packing.state()[0];
        let longer = Packed(id.clone(), size + 1);
        let chunk = unpacker.chunk(
            &longer,
            packing.state_hashes().first(),
            &chunks[0].chunks[0],
            0,
            contents[0].len().min(CHUNK),
        );
        assert!(chunk.is_err());
        assert_eq!(packing.slots_file().bytes > 0, format == Format::Columns);
        // Every object is listed, and nothing else was written.
        let mut listed: Vec<_> = packing.objects().map(|(id, _)| id.to_owned()).collect();
        listed.sort();
        listed.dedup();
        assert_eq!(listed.len(), fs::read_dir(objects.path())?.count());
        let state: u64 = packing.state().iter().map(|Packed(_, size)| size).sum();
        let hashes: u64 = packing.state_hashes().iter().map(|packed| packed.1).sum();
        assert_eq!(hashes > 0, known.is_some());
        sizes.push(state + packing.slots_file().bytes);
        whole.push(sizes[sizes.len() - 1] + hashes);

        // Packing again gives the same objects.
        let again = tempfile::tempdir()?;
        let (second, ..) = pack(&files, again.path(), format, known)?;
        assert_eq!(
            serde_json::to_string(&packing)?,
            serde_json::to_string(&second)?
        );
    }
    assert!(sizes[1] < sizes[0] * 95 / 100, "{sizes:?}");
    assert!(sizes[2] < sizes[1] * 90 / 100, "{sizes:?}");
    assert!(whole[2] < whole[1] * 101 / 100, "{whole:?}");
    Ok(())
}

#[test]
fn pages_and_records_are_recognized() -> Result<()> {
    let files = files()?;
    let state = File::open(files.dir.path().join(files.names[0]))?;
    let slots = SlotIndex::build(&state)?;
    let bytes = fs::read(files.dir.path().join(files.names[0]))?;
    let (mut leaves, mut common) = (0, 0);
    for (index, chunk) in bytes.chunks(CHUNK).enumerate() {
        let first = (index * CHUNK / PAGE_SIZE) as u64;
        let (columns, _) = pages::split(chunk, first, &slots, None);
        // Kinds of page, and whether a slot is a common one.
        leaves += columns[0].iter().filter(|kind| **kind == 2).count();
        common += columns[29].iter().filter(|kind| **kind == 1).count();
    }
    let all = bytes.len() / PAGE_SIZE;
    assert!(leaves > all / 2, "{leaves} of {all} pages");
    assert!(common > 1_000, "{common}");
    let table = slots.into_table();
    assert!(
        table
            .as_chunks::<32>()
            .0
            .iter()
            .all(|hash| *hash != [0; 32])
    );

    let records = segment(CHUNK / 4);
    let (columns, next) = headers::split(&records, 0);
    let follows = columns[0].iter().filter(|kind| **kind > 0x80).count();
    assert!(next == 0 && follows > columns[0].len() * 95 / 100);
    Ok(())
}

#[test]
fn records_may_cross_any_number_of_chunks() -> Result<()> {
    let whole = segment(400_000);
    for size in [13, 1_000, 99_999] {
        let (mut skip, mut back) = (0, Vec::new());
        for chunk in whole.chunks(size) {
            let (columns, next) = headers::split(chunk, skip);
            back.extend(headers::join(&columns, chunk.len()).context("not decoded")?);
            skip = next;
        }
        assert!(back == whole);
        assert_eq!(skip, 0);
    }
    Ok(())
}

/// A small generator of numbers, always the same.
fn random(seed: &mut u64) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    (*seed >> 8) as usize
}

/// Damaged objects and columns must be refused or decode to something else, without a crash.
#[test]
fn damaged_objects_do_no_harm() -> Result<()> {
    let files = files()?;
    let state = File::open(files.dir.path().join(files.names[0]))?;
    let slots = SlotIndex::build(&state)?;
    let bytes = fs::read(files.dir.path().join(files.names[0]))?;
    let chunk = &bytes[..bytes.len().min(300 * PAGE_SIZE)];
    let (pages, _) = pages::split(chunk, 0, &slots, None);
    let known_hashes = Known::find(&files.dir.path().join(files.names[0]))?;
    let apart = |page: u64, count: usize| known_hashes.all_of(page, count);
    let (bare, hashes) = pages::split(chunk, 0, &slots, Some(&apart));
    let records = segment(300_000);
    let (headers, _) = headers::split(&records, 0);
    let mut seed = 7;
    let known = |place: usize| slots.get(place);
    for round in 0..300 {
        for (kind, columns) in [&pages, &headers, &bare, &hashes].into_iter().enumerate() {
            let mut columns = columns.clone();
            for _ in 0..1 + round % 3 {
                let index = random(&mut seed) % columns.len();
                let column = &mut columns[index];
                if column.is_empty() {
                    column.push(random(&mut seed) as u8);
                    continue;
                }
                let at = random(&mut seed) % column.len();
                match random(&mut seed) % 4 {
                    0 => column.truncate(at),
                    1 => column.insert(at, random(&mut seed) as u8),
                    2 => column[at] = 255,
                    _ => column[at] ^= 1 << (random(&mut seed) % 8),
                }
            }
            let join = |columns: &[Vec<u8>], hashes| {
                let joined = pages::join(columns, hashes, 0, chunk.len(), &known);
                joined.map(|(chunk, _)| chunk)
            };
            let (len, back) = match kind {
                0 => (chunk.len(), join(&columns, None)),
                1 => (records.len(), headers::join(&columns, records.len())),
                2 if round % 2 == 0 => (chunk.len(), join(&columns, None)),
                2 => (chunk.len(), join(&columns, Some(&hashes))),
                _ => (chunk.len(), join(&bare, Some(&columns))),
            };
            assert!(back.is_none_or(|back| back.len() == len));
        }
    }
    // The outer frame.
    for (coding, columns) in [(PAGES, &pages), (HEADERS, &headers)] {
        let mut object = vec![coding];
        columns::join(&mut object, columns, |_| 1)?;
        let len = match coding {
            PAGES => chunk.len(),
            _ => records.len(),
        };
        assert!(decode(&object, None, 0, len, &known).is_ok());
        assert!(decode(&object, None, 0, len - 1, &known).is_err());
        assert!(decode(&object, None, 0, len + 1, &known).is_err());
        for _ in 0..200 {
            let mut damaged = object.clone();
            // Lengths matter most.
            let end = match random(&mut seed) % 2 {
                0 => 280,
                _ => damaged.len(),
            };
            let at = random(&mut seed) % end;
            damaged[at] ^= 1 << (random(&mut seed) % 8);
            let _ = decode(&damaged, None, 0, len, &known);
            damaged.truncate(random(&mut seed) % object.len());
            assert!(decode(&damaged, None, 0, len, &known).is_err());
        }
    }
    // References without a table, unknown codings, and a frame that unpacks to too much.
    assert!(pages::join(&pages, None, 0, chunk.len(), &|_| None).is_none());
    assert!(decode(&[], None, 0, 0, &known).is_err());
    let unknown = |object: &[u8], hashes| {
        let result = decode(object, hashes, 0, chunk.len(), &known);
        matches!(result, Err(DecodeError::UnknownCoding(99)))
    };
    assert!(unknown(&[99, 1], None));
    // The object with the hashes.
    let frame = |coding, columns: &[Vec<u8>]| -> Result<Vec<u8>> {
        let mut object = vec![coding];
        columns::join(&mut object, columns, |_| 1)?;
        Ok(object)
    };
    let (bare, hashes) = (
        frame(PAGES_WITHOUT_HASHES, &bare)?,
        frame(PAGE_HASHES, &hashes)?,
    );
    let get = |hashes: Option<&[u8]>| decode(&bare, hashes, 0, chunk.len(), &known);
    assert!(get(Some(&hashes)).is_ok_and(|whole| whole.chunk == chunk && whole.missing.is_empty()));
    assert!(get(None).is_ok_and(|part| part.chunk != chunk && !part.missing.is_empty()));
    assert!(unknown(&bare, Some(&[99])));
    assert!(get(Some(&[])).is_err() && get(Some(&hashes[..hashes.len() - 1])).is_err());
    assert!(decode(&hashes, None, 0, chunk.len(), &known).is_err());
    let bomb = [&[ZSTD], zip(&vec![0; 1 << 26], 3)?.as_slice()].concat();
    assert!(decode(&bomb, None, 0, 1_000, &known).is_err());
    Ok(())
}

#[test]
fn packings_are_checked() -> Result<()> {
    let id = digest(b"x");
    let packed = |size| Packed(id.clone(), size);
    let slots = |bytes, chunks| Sidecar {
        name: SLOTS_FILENAME.into(),
        bytes,
        chunks,
    };
    let file = Sidecar {
        name: "ethrexdb.code".into(),
        bytes: CHUNK as u64 + 5,
        chunks: vec![id.clone(), id.clone()],
    };
    let good = || {
        Packing::new(
            slots(64, vec![id.clone()]),
            PackedFile {
                chunks: vec![],
                objects: vec![packed(100)],
                hashes: vec![packed(100)],
            },
            vec![vec![packed(CHUNK as u64 + 1), packed(6)]],
        )
    };
    let state = 2 * PAGE_SIZE as u64;
    let files = [file];
    good().check(state, &files)?;
    let changes: [fn(&mut Packing); 12] = [
        |packing| packing.version = 2,
        |packing| packing.slots_bytes = 63,
        |packing| packing.slots_bytes = MAX_SLOTS_BYTES + 32,
        |packing| packing.slots.clear(),
        |packing| packing.slots[0] = "../x".into(),
        |packing| packing.state.clear(),
        |packing| packing.state[0].0 = "A".repeat(64),
        |packing| packing.files[0][1].1 = 7,
        |packing| packing.files.push(vec![]),
        |packing| packing.state_hashes.push(packing.state[0].clone()),
        |packing| packing.state_hashes[0].0 = "x".into(),
        |packing| packing.state_hashes[0].1 = 3 * PAGE_SIZE as u64,
    ];
    for (index, change) in changes.into_iter().enumerate() {
        let mut packing = good();
        change(&mut packing);
        assert!(packing.check(state, &files).is_err(), "change {index}");
    }
    Ok(())
}
