//! Full sync from a directory of several era1 files: the window pipeline runs across the
//! files' boundary, damaged or foreign files are refused before they execute, and those past
//! the sync head are left alone.

mod common;

use std::{ops::Range, path::Path, sync::Arc};

use common::{
    extend_chain,
    full_sync::{FullSync, era1_options, write_era1},
    load_genesis, new_node,
};
use ethrex_archive::{
    ArchiveMode,
    block_source::Era1BlockSource,
    era1::{BLOCKS_PER_FILE, Era1ImportOptions},
};
use ethrex_blockchain::{
    Blockchain,
    history::{HistoricalBlockSource, HistoryError},
};
use ethrex_common::{
    Address, H256, U256,
    types::{Block, Withdrawal},
};
use ethrex_storage::{EngineType, Store};

/// Blocks in the second file.
const SECOND_FILE: u64 = 48;

/// Blocks `0..=last` on the test genesis.
async fn build_chain(last: u64) -> Vec<Block> {
    let mut store = Store::new("memory", EngineType::InMemory).expect("in-memory store");
    store
        .add_initial_state(load_genesis())
        .await
        .expect("genesis");
    let blockchain = Blockchain::default_with_store(store.clone());
    let header = store.get_block_header(0).expect("read").expect("genesis");
    let body = store.get_block_body(0).await.expect("read").expect("body");
    let mut chain = vec![Block::new(header.clone(), body)];
    chain.extend(extend_chain(&store, &blockchain, &header, last, 12));
    chain
}

/// Writes `chain` (no transactions) as the era1 files of its epochs and returns their
/// accumulators.
fn write_epochs(dir: &Path, chain: &[Block]) -> Vec<H256> {
    let per_file = usize::try_from(BLOCKS_PER_FILE).expect("size");
    let mut total_difficulty = U256::zero();
    chain
        .chunks(per_file)
        .zip(0..)
        .map(|(blocks, epoch)| {
            let blocks = blocks.iter().map(|block| (block, Vec::new()));
            let (accumulator, after) = write_era1(dir, epoch, blocks, total_difficulty);
            total_difficulty = after;
            accumulator
        })
        .collect()
}

/// A full sync to the files' last block SHALL execute every block they hold, the batches
/// running across the boundary of two files, whether trusted roots vouch for them or only the
/// sync head does.
#[tokio::test(flavor = "multi_thread")]
async fn full_sync_runs_across_the_boundary_of_two_era1_files() {
    let last = BLOCKS_PER_FILE + SECOND_FILE - 1;
    let chain = build_chain(last).await;
    let files = tempfile::tempdir().expect("temp dir");
    let accumulators = write_epochs(files.path(), &chain);
    assert_eq!(accumulators.len(), 2);

    for trusted in [Some(accumulators.as_slice()), None] {
        let dir = tempfile::tempdir().expect("temp dir");
        let (store, _archive) = new_node(dir.path(), ArchiveMode::Sparse, load_genesis()).await;
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        let sync = FullSync::start(
            &store,
            &blockchain,
            files.path(),
            trusted,
            None,
            chain[chain.len() - 1].hash(),
        )
        .await;
        let reads = sync.reads.clone();
        assert_eq!(sync.finish().await, Vec::<String>::new());
        reads.assert_cover(1, last);
        assert!(
            reads
                .all()
                .iter()
                .any(|(first, last)| *first < BLOCKS_PER_FILE && BLOCKS_PER_FILE <= *last),
            "a batch holds blocks of both files: {:?}",
            reads.all()
        );
        assert_eq!(store.get_latest_block_number().expect("head"), last);
        for block in &chain {
            let number = block.header.number;
            assert_eq!(
                store.get_canonical_block_hash(number).await.expect("read"),
                Some(block.hash()),
                "block {number}"
            );
        }
    }
}

/// A damaged file past the one that holds the sync head SHALL not keep the node from executing
/// up to it when the consensus client's block tells its height, whether trusted roots vouch
/// for the files or only the sync head does.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_era1_file_past_the_sync_head_is_not_opened() {
    const SYNC_HEAD: u64 = 3;
    let chain = build_chain(BLOCKS_PER_FILE + SECOND_FILE - 1).await;
    let files = tempfile::tempdir().expect("temp dir");
    let accumulators = write_epochs(files.path(), &chain);
    let second = std::fs::read_dir(files.path())
        .expect("list")
        .map(|entry| entry.expect("entry").path())
        .find(|path| path.to_string_lossy().contains("-00001-"))
        .expect("the second file");
    let mut damaged = std::fs::read(&second).expect("read");
    let record = body_record(&damaged, 5).start;
    damaged[record] ^= 0xff;
    std::fs::write(&second, damaged).expect("write");

    for trusted in [Some(accumulators.as_slice()), None] {
        let options = Era1ImportOptions {
            expected_accumulators: trusted.map(<[H256]>::to_vec),
            ..era1_options(&[])
        };
        let mut source = Era1BlockSource::new(files.path(), options).expect("era1 files");
        // The damage does fail whoever looks through the second file.
        let error = source.reach_from(1, None).expect_err("damaged");
        assert!(error.to_string().contains("-00001-"), "{error}");

        let dir = tempfile::tempdir().expect("temp dir");
        let (store, _archive) = new_node(dir.path(), ArchiveMode::Sparse, load_genesis()).await;
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        let sync_head = &chain[SYNC_HEAD as usize];
        store.add_pending_block(sync_head.clone()).expect("deliver");
        let sync = FullSync::start(
            &store,
            &blockchain,
            files.path(),
            trusted,
            None,
            sync_head.hash(),
        )
        .await;
        let reads = sync.reads.clone();
        assert_eq!(sync.finish().await, Vec::<String>::new());
        assert_eq!(reads.all(), [(1, SYNC_HEAD)]);
        assert_eq!(store.get_latest_block_number().expect("head"), SYNC_HEAD);
        assert_eq!(
            store
                .get_canonical_block_hash(SYNC_HEAD)
                .await
                .expect("read"),
            Some(sync_head.hash())
        );
    }
}

/// A file whose accumulator is not its epoch's trusted root, one whose bytes are damaged, and
/// one that holds another block's body SHALL be refused, the blocks before the damage still
/// read.
#[tokio::test(flavor = "multi_thread")]
async fn damaged_or_untrusted_era1_files_are_refused() {
    let chain = build_chain(40).await;
    let files = tempfile::tempdir().expect("temp dir");
    let accumulators = write_epochs(files.path(), &chain);
    let open = |roots: &[H256]| {
        Era1BlockSource::new(files.path(), era1_options(roots)).expect("era1 files")
    };
    let mut trusted = open(&accumulators);
    assert_eq!(
        trusted.reach_from(1, None).expect("verifies"),
        Some((40, chain[40].hash()))
    );
    assert!(trusted.read_verified(1, 40).is_ok());

    let refused = open(&[H256::repeat_byte(7)]).reach_from(1, None);
    assert!(
        matches!(&refused, Err(HistoryError::Source(error)) if error.contains("trusted root")),
        "{refused:?}"
    );
    let unlisted = open(&[]).reach_from(1, None);
    assert!(
        matches!(&unlisted, Err(HistoryError::Source(error)) if error.contains("no root for epoch")),
        "{unlisted:?}"
    );

    // One byte of block 30's body: the blocks before it still read.
    let file = std::fs::read_dir(files.path())
        .expect("list")
        .next()
        .expect("a file")
        .expect("entry")
        .path();
    let intact = std::fs::read(&file).expect("read");
    let mut damaged = intact.clone();
    let body = body_record(&intact, 30).end - 1;
    damaged[body] ^= 0x01;
    std::fs::write(&file, damaged).expect("write");
    let mut source = open(&accumulators);
    assert!(source.reach_from(1, None).is_ok());
    assert!(source.read_verified(1, 29).is_ok());
    let error = source.read_verified(25, 35).expect_err("damaged");
    assert!(matches!(error, HistoryError::Source(_)), "{error}");

    // A well-formed file, its accumulator right, where block 30 has a body that is not its own.
    let mut swapped = chain.clone();
    swapped[30].body.withdrawals = Some(vec![Withdrawal {
        index: 1,
        validator_index: 1,
        address: Address::repeat_byte(1),
        amount: 1,
    }]);
    let files = tempfile::tempdir().expect("temp dir");
    assert_eq!(write_epochs(files.path(), &swapped), accumulators);
    let mut source =
        Era1BlockSource::new(files.path(), era1_options(&accumulators)).expect("era1 files");
    assert!(source.read_verified(1, 29).is_ok());
    let error = source.read_verified(25, 35).expect_err("another body");
    assert!(error.to_string().contains("block 30"), "{error}");
}

/// Where the body record of the block at `position` is in an era1 file, its header included.
fn body_record(bytes: &[u8], position: usize) -> Range<usize> {
    const BODY: u16 = 0x0004;
    let mut offset = 0;
    let mut seen = 0;
    loop {
        let kind = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
        let length = u32::from_le_bytes([
            bytes[offset + 2],
            bytes[offset + 3],
            bytes[offset + 4],
            bytes[offset + 5],
        ]) as usize;
        let end = offset + 8 + length;
        if kind == BODY {
            if seen == position {
                return offset..end;
            }
            seen += 1;
        }
        offset = end;
    }
}
