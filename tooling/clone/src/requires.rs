//! What a client has to know to use the files of a snapshot, beyond the format of the manifest.
//!
//! Database files change their own formats, which Clone only passes on. A manifest names every
//! such change that its files need. A client that does not know a name can then say so before it
//! downloads anything. Clients from before this field refuse any manifest that has it, for the same
//! effect. Files that every client can read need nothing, and their manifests are as before.
use anyhow::{Context, Result, bail, ensure};
use ethrex_storage::{
    CHAIN_HISTORY_SUBDIR, ETHREXDB_CODE_FILENAME, ETHREXDB_STATE_FILENAME,
    store::read_store_schema_version,
};
use ethrexdb::{
    AnchorDensity,
    code_slab::Encoding,
    page::{AlignedPage, RootPage},
};
use std::{
    fs::File,
    io::{ErrorKind, Read},
    path::Path,
};

/// The bytecode file has version 3 and holds compressed bytecode.
const CODE_SLAB_3: &str = "code-slab-3";
/// The chain history has version 5 and holds old headers in compact files.
const HISTORY_5: &str = "history-5";
/// The state file keeps fewer Merkle anchors.
const SPARSE_ANCHORS: &str = "sparse-anchors";
/// The database has schema version 6, with or without compact files so far.
const SCHEMA_6: &str = "schema-6";
const KNOWN: &[&str] = &[CODE_SLAB_3, HISTORY_5, SPARSE_ANCHORS, SCHEMA_6];

/// What a client has to know to use a datadir.
pub(crate) fn of_datadir(dir: &Path) -> Result<Vec<String>> {
    let mut needs = of_files(dir)?;
    // A node that stopped right before its first compact file leaves only the version.
    if read_store_schema_version(dir)?.is_some_and(|version| version >= 6) {
        needs.push(SCHEMA_6.to_owned());
    }
    Ok(needs)
}

/// What the files in a datadir need, apart from its schema version.
pub(crate) fn of_files(dir: &Path) -> Result<Vec<String>> {
    let mut needs = Vec::new();
    if let Some([.., a, b, c, d]) = start::<12>(&dir.join(ETHREXDB_CODE_FILENAME))? {
        let version = u32::from_le_bytes([a, b, c, d]);
        match Encoding::from_version(version) {
            Some(Encoding::Raw) => {}
            Some(Encoding::Tagged) => needs.push(CODE_SLAB_3.to_owned()),
            None => bail!("the bytecode file has the unknown version {version}"),
        }
    }
    let manifest = dir.join(CHAIN_HISTORY_SUBDIR).join("manifest.bin");
    if let Some([.., a, b, c, d]) = start::<8>(&manifest)? {
        match u32::from_le_bytes([a, b, c, d]) {
            ..=4 => {}
            5 => needs.push(HISTORY_5.to_owned()),
            version => bail!("the chain history has the unknown version {version}"),
        }
    }
    if has_sparse_anchors(&dir.join(ETHREXDB_STATE_FILENAME))? {
        needs.push(SPARSE_ANCHORS.to_owned());
    }
    Ok(needs)
}

/// Whether a valid one of the two root pages says so. A crash can leave the other one torn, and a file that
/// was just created may have only the first.
fn has_sparse_anchors(path: &Path) -> Result<bool> {
    let mut file = match File::open(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        file => file?,
    };
    let mut valid = false;
    for slot in 0..2 {
        let mut page = AlignedPage::zeroed();
        match file.read_exact(&mut page.0) {
            Err(err) if err.kind() == ErrorKind::UnexpectedEof => break,
            read => read?,
        }
        if RootPage::decode_with_major(&page, slot).is_ok() {
            valid = true;
            if RootPage::anchor_density(&page) != AnchorDensity::Dense {
                return Ok(true);
            }
        }
    }
    ensure!(valid, "{} has no valid root page", path.display());
    Ok(false)
}

/// The first bytes of a file, if it exists.
fn start<const N: usize>(path: &Path) -> Result<Option<[u8; N]>> {
    let mut file = match File::open(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        file => file?,
    };
    let mut header = [0; N];
    file.read_exact(&mut header)
        .with_context(|| format!("{} has no header", path.display()))?;
    Ok(Some(header))
}

/// Fail if a manifest names something that this program does not know.
pub(crate) fn check(requires: &[String]) -> Result<()> {
    match requires.iter().find(|name| !KNOWN.contains(&name.as_str())) {
        None => Ok(()),
        Some(unknown) => {
            let start: String = unknown.chars().take(40).collect();
            bail!("the snapshot needs {start:?}, which this version does not know. Update ethrex")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrexdb::CodeSlab;

    #[test]
    fn the_bytecode_file_says_what_it_needs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(of_files(dir.path())?.is_empty());
        for (name, compressed, needs) in [("one", false, vec![]), ("two", true, vec![CODE_SLAB_3])]
        {
            let dir = dir.path().join(name);
            std::fs::create_dir(&dir)?;
            let path = dir.join(ETHREXDB_CODE_FILENAME);
            match compressed {
                true => CodeSlab::open_or_create_compressed(&path, 4096)?,
                false => CodeSlab::open_or_create(&path, 4096)?,
            };
            let found = of_files(&dir)?;
            assert_eq!(found, needs);
            check(&found)?;
        }
        let path = dir.path().join(ETHREXDB_CODE_FILENAME);
        std::fs::write(&path, b"EDBCODE1\x02\0\0\0")?;
        assert!(of_files(dir.path()).is_err());
        std::fs::write(&path, b"EDB")?;
        assert!(of_files(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn the_version_alone_is_a_need() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(of_datadir(dir.path())?.is_empty());
        for (version, needs) in [(5, vec![]), (6, vec![SCHEMA_6])] {
            let metadata = format!("{{\"schema_version\":{version}}}");
            std::fs::write(dir.path().join("metadata.json"), metadata)?;
            assert_eq!(of_datadir(dir.path())?, needs);
            assert!(of_files(dir.path())?.is_empty());
        }
        check(&of_datadir(dir.path())?)
    }

    #[test]
    fn the_history_says_what_it_needs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let history = dir.path().join(CHAIN_HISTORY_SUBDIR);
        std::fs::create_dir(&history)?;
        let version = |version: &[u8]| {
            std::fs::write(history.join("manifest.bin"), [b"EDBM", version].concat())?;
            of_files(dir.path())
        };
        assert!(version(&[4, 0, 0, 0])?.is_empty());
        let needs = version(&[5, 0, 0, 0])?;
        assert_eq!(needs, [HISTORY_5]);
        check(&needs)?;
        assert!(version(&[6, 0, 0, 0]).is_err());
        assert!(version(&[4]).is_err());
        Ok(())
    }

    #[test]
    fn the_state_says_what_it_needs() -> Result<()> {
        use ethrexdb::{AnchorDensity, BlockId, Config, Database, EMPTY_TRIE_HASH, H256};
        for (density, expected) in [
            (AnchorDensity::Dense, vec![]),
            (AnchorDensity::Sparse, vec![SPARSE_ANCHORS]),
        ] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join(ETHREXDB_STATE_FILENAME);
            let store = std::sync::Arc::new(ethrexdb::PosixFileStore::create_new(&path)?);
            let genesis = BlockId {
                number: 0,
                hash: H256([1; 32]),
                state_root: EMPTY_TRIE_HASH,
            };
            let config = Config::default().cache_bytes(1 << 20);
            drop(Database::create_v6_with_anchor_density(
                store, config, genesis, density,
            )?);
            let needs = of_files(dir.path())?;
            assert_eq!(needs, expected);
            check(&needs)?;
            // A crash in the middle of a commit can leave anything in the other root page.
            let page = ethrexdb::page::PAGE_SIZE;
            let mut bytes = std::fs::read(&path)?;
            bytes.resize(bytes.len().max(2 * page), 0);
            bytes[page..2 * page].fill(0xff);
            std::fs::write(&path, &bytes)?;
            assert_eq!(of_files(dir.path())?, expected);
            bytes[..page].fill(0xff);
            std::fs::write(&path, &bytes)?;
            assert!(of_files(dir.path()).is_err());
        }
        Ok(())
    }

    #[test]
    fn unknown_needs_are_named_and_harmless_to_print() {
        let err = check(&[CODE_SLAB_3.into(), "state-7\u{1b}[2J".into()]).unwrap_err();
        let err = err.to_string();
        assert!(err.contains("state-7") && err.contains("Update ethrex"));
        assert!(!err.contains('\u{1b}'));
        assert!(
            check(&["x".repeat(1_000_000)])
                .unwrap_err()
                .to_string()
                .len()
                < 200
        );
    }
}
