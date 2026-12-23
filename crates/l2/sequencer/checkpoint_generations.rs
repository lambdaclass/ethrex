//! On-disk layout of the batch checkpoints.
//!
//! ```text
//! checkpoint_batch_{N}/
//!   current_generation      name of the generation to use
//!   generation_1/store/     a checkpoint of the batch
//!   generation_2/store/     another one, written later
//! ```
//!
//! A checkpoint is replaced by writing a new generation next to it and then renaming a new
//! `current_generation` over the old one. That file always names a complete checkpoint: the
//! previous one until the rename is on disk, the new one from then on, whenever the process
//! or the machine stops. Generations are never moved or written over, so whoever has one open
//! can go on using it. They are deleted together with the directory of their batch.
//!
//! A database directly in `checkpoint_batch_{N}` is a checkpoint too, the only one there could
//! be before generations. It is the one to use until `current_generation` exists.

use ethrex_storage::STORE_METADATA_FILENAME;
use std::{
    fs::{self, File},
    io::{Error, ErrorKind, Result},
    path::{Path, PathBuf},
};
use tempfile::TempDir;

const CURRENT_GENERATION: &str = "current_generation";
const NEW_CURRENT_GENERATION: &str = "current_generation.tmp";
const GENERATION_PREFIX: &str = "generation_";
const STORE_DIR: &str = "store";

/// Path of the checkpoint to use among the ones in the directory of a batch, `None` if there
/// isn't any.
pub(super) fn current_checkpoint(batch_dir: &Path) -> Result<Option<PathBuf>> {
    let generation = match fs::read_to_string(batch_dir.join(CURRENT_GENERATION)) {
        Ok(generation) => generation,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // The metadata file is the last one that `Store::create_checkpoint` writes.
            let has_database = batch_dir.join(STORE_METADATA_FILENAME).try_exists()?;
            return Ok(has_database.then(|| batch_dir.to_path_buf()));
        }
        Err(e) => return Err(e),
    };
    if generation_number(&generation).is_none() {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("{CURRENT_GENERATION} has {generation:?}, which isn't a generation"),
        ));
    }
    let checkpoint = batch_dir.join(&generation).join(STORE_DIR);
    // Opening a database that isn't there would create an empty one.
    if !checkpoint.try_exists()? {
        return Err(Error::new(
            ErrorKind::NotFound,
            format!("{CURRENT_GENERATION} has {generation}, which doesn't exist"),
        ));
    }
    Ok(Some(checkpoint))
}

/// A checkpoint being written. It is deleted when this is dropped, unless it was published.
pub(super) struct NewGeneration {
    batch_dir: PathBuf,
    dir: TempDir,
}

impl NewGeneration {
    /// Creates the generation after the last one in the directory of a batch.
    pub(super) fn create(batch_dir: &Path) -> Result<Self> {
        fs::create_dir_all(batch_dir)?;
        let mut last = 0_u64;
        for entry in fs::read_dir(batch_dir)? {
            if let Some(number) = entry?.file_name().to_str().and_then(generation_number) {
                last = last.max(number);
            }
        }
        let number = last
            .checked_add(1)
            .ok_or_else(|| Error::other("there are no generation numbers left"))?;
        let dir = tempfile::Builder::new()
            .prefix(&format!("{GENERATION_PREFIX}{number}"))
            .rand_bytes(0)
            .tempdir_in(batch_dir)?;
        Ok(Self {
            batch_dir: batch_dir.to_path_buf(),
            dir,
        })
    }

    /// Where the checkpoint has to be written. Nothing exists there yet.
    pub(super) fn checkpoint(&self) -> PathBuf {
        self.dir.path().join(STORE_DIR)
    }

    /// Writes everything in this generation through to disk. Nothing can be using it.
    pub(super) fn sync(&self) -> Result<()> {
        sync_tree(self.dir.path())
    }

    /// Makes this generation, already on disk, the one to use.
    pub(super) fn publish(self) -> Result<()> {
        let name = self
            .dir
            .path()
            .file_name()
            .ok_or_else(|| Error::other("the generation has no name"))?
            .to_owned();
        // Even if something fails below, the current generation can end up being this one.
        let _ = self.dir.keep();

        let new_current = self.batch_dir.join(NEW_CURRENT_GENERATION);
        fs::write(&new_current, name.as_encoded_bytes())?;
        sync(&new_current)?;
        sync(&self.batch_dir)?;
        fs::rename(&new_current, self.batch_dir.join(CURRENT_GENERATION))?;
        sync(&self.batch_dir)?;
        // The batch's directory can be new as well.
        self.batch_dir.parent().map_or(Ok(()), sync)
    }
}

fn generation_number(name: &str) -> Option<u64> {
    let digits = name.strip_prefix(GENERATION_PREFIX)?;
    if !digits.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn sync_tree(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        for entry in fs::read_dir(path)? {
            sync_tree(&entry?.path())?;
        }
    }
    sync(path)
}

/// Writes a file, or the names in a directory, through to disk.
fn sync(path: &Path) -> Result<()> {
    #[cfg(test)]
    tests::SYNCED.with_borrow_mut(|synced| synced.push(path.to_path_buf()));
    // Other systems can't open a directory, nor sync a file that isn't open for writing.
    if cfg!(unix) {
        File::open(path)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        /// Every path synced by the current test, in order.
        pub(super) static SYNCED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    }

    fn write_checkpoint(path: &Path, contents: &str) {
        fs::create_dir(path).unwrap();
        fs::write(path.join("data"), contents).unwrap();
    }

    fn publish(batch_dir: &Path, contents: &str) -> PathBuf {
        let generation = NewGeneration::create(batch_dir).unwrap();
        let checkpoint = generation.checkpoint();
        write_checkpoint(&checkpoint, contents);
        generation.sync().unwrap();
        generation.publish().unwrap();
        checkpoint
    }

    fn current_contents(batch_dir: &Path) -> Option<String> {
        let checkpoint = current_checkpoint(batch_dir).unwrap()?;
        Some(fs::read_to_string(checkpoint.join("data")).unwrap())
    }

    #[test]
    fn the_last_published_generation_is_the_current_one() {
        let dir = tempfile::tempdir().unwrap();
        let batch_dir = dir.path().join("checkpoint_batch_1");
        assert_eq!(current_checkpoint(&batch_dir).unwrap(), None);

        let first = publish(&batch_dir, "first");
        assert_eq!(current_checkpoint(&batch_dir).unwrap(), Some(first.clone()));

        let second = publish(&batch_dir, "second");
        assert_eq!(current_checkpoint(&batch_dir).unwrap(), Some(second));
        assert!(first.join("data").exists(), "it can still be in use");
    }

    #[test]
    fn a_generation_that_is_not_published_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        publish(dir.path(), "first");

        let generation = NewGeneration::create(dir.path()).unwrap();
        let checkpoint = generation.checkpoint();
        write_checkpoint(&checkpoint, "second");
        drop(generation);

        assert!(!checkpoint.exists());
        assert_eq!(current_contents(dir.path()).as_deref(), Some("first"));
    }

    /// Goes through what is on disk when the process dies at each step of a replacement.
    #[test]
    fn an_interrupted_replacement_leaves_the_previous_generation_current() {
        let dir = tempfile::tempdir().unwrap();
        let batch_dir = dir.path();
        publish(batch_dir, "first");
        let is_first = || assert_eq!(current_contents(batch_dir).as_deref(), Some("first"));

        let interrupted = batch_dir.join("generation_2");
        fs::create_dir(&interrupted).unwrap();
        is_first();
        write_checkpoint(&interrupted.join(STORE_DIR), "interrupted");
        is_first();
        fs::write(batch_dir.join(NEW_CURRENT_GENERATION), "gener").unwrap();
        is_first();
        fs::write(batch_dir.join(NEW_CURRENT_GENERATION), "generation_2").unwrap();
        is_first();

        // What was left behind doesn't get in the way of the next one.
        let replacement = publish(batch_dir, "replacement");
        assert!(replacement.starts_with(batch_dir.join("generation_3")));
        assert_eq!(current_contents(batch_dir).as_deref(), Some("replacement"));
    }

    /// Without a previous generation there is no checkpoint, whatever was left behind.
    #[test]
    fn an_interrupted_first_generation_is_not_a_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let interrupted = dir.path().join("generation_1");
        fs::create_dir(&interrupted).unwrap();
        write_checkpoint(&interrupted.join(STORE_DIR), "interrupted");
        fs::write(dir.path().join(NEW_CURRENT_GENERATION), "generation_1").unwrap();

        assert_eq!(current_checkpoint(dir.path()).unwrap(), None);
    }

    /// The checkpoint has to be on disk before the file that names it, and that file before
    /// the caller goes on.
    #[test]
    fn a_generation_is_synced_before_it_becomes_current() {
        let dir = tempfile::tempdir().unwrap();
        let batch_dir = dir.path().join("checkpoint_batch_1");
        SYNCED.with_borrow_mut(Vec::clear);

        let checkpoint = publish(&batch_dir, "first");

        assert_eq!(
            SYNCED.with_borrow(Clone::clone),
            [
                checkpoint.join("data"),
                checkpoint.clone(),
                batch_dir.join("generation_1"),
                batch_dir.join(NEW_CURRENT_GENERATION),
                batch_dir.clone(),
                batch_dir,
                dir.path().to_path_buf(),
            ]
        );
    }

    #[test]
    fn a_database_in_the_batch_directory_is_current_until_a_generation_is() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("data"), "database").unwrap();
        assert_eq!(current_checkpoint(dir.path()).unwrap(), None);

        fs::write(dir.path().join(STORE_METADATA_FILENAME), "{}").unwrap();
        assert_eq!(current_contents(dir.path()).as_deref(), Some("database"));

        publish(dir.path(), "first");
        assert_eq!(current_contents(dir.path()).as_deref(), Some("first"));
        assert!(dir.path().join("data").exists(), "it can still be in use");
    }

    #[test]
    fn an_unusable_current_generation_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        publish(dir.path(), "first");

        for contents in ["", "generation_", "generation_x", "../1", "generation_7"] {
            fs::write(dir.path().join(CURRENT_GENERATION), contents).unwrap();
            assert!(current_checkpoint(dir.path()).is_err(), "{contents:?}");
        }
        assert!(!dir.path().join("generation_7").exists());
    }
}
