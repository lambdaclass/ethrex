//! What a client has to know to use the files of a snapshot, beyond the format of the manifest.
//!
//! Database files change their own formats, which Clone only passes on. A manifest names every
//! such change that its files need. A client that does not know a name can then say so before it
//! downloads anything. Clients from before this field refuse any manifest that has it, for the same
//! effect. Files that every client can read need nothing, and their manifests are as before.
use anyhow::{Context, Result, bail};
use ethrex_storage::ETHREXDB_CODE_FILENAME;
use ethrexdb::code_slab::Encoding;
use std::{
    fs::File,
    io::{ErrorKind, Read},
    path::Path,
};

/// The bytecode file has version 2 and holds compressed bytecode.
const CODE_SLAB_2: &str = "code-slab-2";
const KNOWN: &[&str] = &[CODE_SLAB_2];

/// What the files in a datadir need.
pub(crate) fn of_files(dir: &Path) -> Result<Vec<String>> {
    let mut file = match File::open(dir.join(ETHREXDB_CODE_FILENAME)) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        file => file?,
    };
    let mut header = [0; 12];
    file.read_exact(&mut header)
        .context("the bytecode file has no header")?;
    let [.., a, b, c, d] = header;
    let version = u32::from_le_bytes([a, b, c, d]);
    Ok(match Encoding::from_version(version) {
        Some(Encoding::Raw) => Vec::new(),
        Some(Encoding::Tagged) => vec![CODE_SLAB_2.to_owned()],
        None => bail!("the bytecode file has the unknown version {version}"),
    })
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
        for (name, compressed, needs) in [("one", false, vec![]), ("two", true, vec![CODE_SLAB_2])]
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
        std::fs::write(&path, b"EDBCODE1\x03\0\0\0")?;
        assert!(of_files(dir.path()).is_err());
        std::fs::write(&path, b"EDB")?;
        assert!(of_files(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn unknown_needs_are_named_and_harmless_to_print() {
        let err = check(&[CODE_SLAB_2.into(), "state-7\u{1b}[2J".into()]).unwrap_err();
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
