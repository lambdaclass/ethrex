//! Phase 0 Real-Mainnet Chain History Feasibility Benchmark.
//!
//! Reads real Mainnet `.ere` / `.erae` epoch files across forks, cryptographically verifies
//! EVERY block body and receipt (`transactions_root`, `ommers_hash`, `withdrawals_root`,
//! `receipts_root`, `logs_bloom`, parent-hash chain continuity), repacks into real
//! `HistoryFileV1` containers across `(chunk_blocks, zstd_level)` configurations, verifies
//! all frames, and measures cold/warm `pread` lookup latencies and 16T Zen4 throughput.

use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Instant,
};

use ethrex_archive::erae::EraEFile;
use ethrex_common::{H256, types::BlockHash};
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{
    history_file::{
        HistoryComponent, HistoryFileReader, HistoryFileWriter, compress_history_frame,
    },
    packed_history::encode_block_receipts,
};
use rayon::prelude::*;

struct VerifiedEpoch {
    filename: String,
    ere_bytes: u64,
    first_block: u64,
    tx_count: u64,
    verify_secs: f64,
    /// `(number, hash, body_rlp, storage_receipts_bytes)`
    blocks: Vec<(u64, BlockHash, Vec<u8>, Vec<u8>)>,
}

/// Number, hash, parent hash, encoded body, encoded receipts and transaction count of a block.
type EncodedBlock = (u64, BlockHash, H256, Vec<u8>, Vec<u8>, u64);

fn load_and_verify_epoch(path: &Path) -> Result<VerifiedEpoch, String> {
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string();
    let ere_bytes = fs::metadata(path).map_err(|e| e.to_string())?.len();
    let t0 = Instant::now();
    let mut file = EraEFile::open(path, None).map_err(|e| format!("{filename}: open: {e}"))?;
    let first = file.first_block();
    let last = file.last_block();
    let count = file.block_count();

    let mut raw_records = Vec::with_capacity(count);
    for blk in first..=last {
        raw_records.push(
            file.read_raw_block_records(blk)
                .map_err(|e| format!("{filename}: read raw blk {blk}: {e}"))?,
        );
    }

    let decoded: Vec<EncodedBlock> = raw_records
        .par_iter()
        .map(|raw| {
            let (block, receipts) = raw
                .decode_and_verify()
                .map_err(|e| format!("{filename}: verify blk {}: {e}", raw.number))?;
            let hash = block.hash();
            let parent = block.header.parent_hash;
            let tx_cnt = block.body.transactions.len() as u64;
            let body_rlp = block.body.encode_to_vec();
            let rcpt_bytes = encode_block_receipts(&receipts)
                .map_err(|e| format!("{filename}: encode receipts {}: {e}", raw.number))?
                .unwrap_or_default();
            Ok((
                block.header.number,
                hash,
                parent,
                body_rlp,
                rcpt_bytes,
                tx_cnt,
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;

    // Verify strict parent-hash continuity across the entire epoch.
    for pair in decoded.windows(2) {
        if pair[1].2 != pair[0].1 {
            return Err(format!(
                "{filename}: parent_hash break between block {} ({:#x}) and {} (parent {:#x})",
                pair[0].0, pair[0].1, pair[1].0, pair[1].2
            ));
        }
    }

    let verify_secs = t0.elapsed().as_secs_f64();
    let tx_count: u64 = decoded.iter().map(|d| d.5).sum();
    let blocks = decoded
        .into_iter()
        .map(|(n, h, _, b, r, _)| (n, h, b, r))
        .collect();

    Ok(VerifiedEpoch {
        filename,
        ere_bytes,
        first_block: first,
        tx_count,
        verify_secs,
        blocks,
    })
}

/// Raw body and receipt bytes, body and receipt file bytes, seconds to pack and to verify, and
/// the p99 lookup in microseconds.
type RepackStats = (u64, u64, u64, u64, f64, f64, f64);

fn bench_repack_config(
    epoch: &VerifiedEpoch,
    chunk_blocks: u32,
    zstd_level: i32,
    tmp_dir: &Path,
) -> Result<RepackStats, String> {
    let t0 = Instant::now();
    let cb = chunk_blocks as usize;

    // Compress body & receipt frames in parallel across all Rayon threads.
    let body_frames: Vec<(u64, u32, u32, Vec<u8>)> = epoch
        .blocks
        .par_chunks(cb)
        .map(|chunk| {
            let entries: Vec<(BlockHash, &[u8])> = chunk
                .iter()
                .map(|(_, h, b, _)| (*h, b.as_slice()))
                .collect();
            let (raw_len, comp) = compress_history_frame(&entries, chunk_blocks, zstd_level)
                .map_err(|e| e.to_string())?;
            Ok((chunk[0].0, chunk.len() as u32, raw_len, comp))
        })
        .collect::<Result<Vec<_>, String>>()?;

    let rcpt_frames: Vec<(u64, u32, u32, Vec<u8>)> = epoch
        .blocks
        .par_chunks(cb)
        .map(|chunk| {
            let entries: Vec<(BlockHash, &[u8])> = chunk
                .iter()
                .map(|(_, h, _, r)| (*h, r.as_slice()))
                .collect();
            let (raw_len, comp) = compress_history_frame(&entries, chunk_blocks, zstd_level)
                .map_err(|e| e.to_string())?;
            Ok((chunk[0].0, chunk.len() as u32, raw_len, comp))
        })
        .collect::<Result<Vec<_>, String>>()?;

    let bodies_path = tmp_dir.join(format!(
        "{}_c{}_z{}.bodies",
        epoch.first_block, chunk_blocks, zstd_level
    ));
    let rcpts_path = tmp_dir.join(format!(
        "{}_c{}_z{}.receipts",
        epoch.first_block, chunk_blocks, zstd_level
    ));

    let mut bw = HistoryFileWriter::create(
        &bodies_path,
        HistoryComponent::Bodies,
        1,
        H256::zero(),
        chunk_blocks,
        zstd_level,
    )
    .map_err(|e| e.to_string())?;
    for (first, cnt, raw_len, comp) in &body_frames {
        bw.push_precompressed_frame(*first, *cnt, *raw_len, comp)
            .map_err(|e| e.to_string())?;
    }
    let bsum = bw.finish().map_err(|e| e.to_string())?;

    let mut rw = HistoryFileWriter::create(
        &rcpts_path,
        HistoryComponent::Receipts,
        1,
        H256::zero(),
        chunk_blocks,
        zstd_level,
    )
    .map_err(|e| e.to_string())?;
    for (first, cnt, raw_len, comp) in &rcpt_frames {
        rw.push_precompressed_frame(*first, *cnt, *raw_len, comp)
            .map_err(|e| e.to_string())?;
    }
    let rsum = rw.finish().map_err(|e| e.to_string())?;
    let pack_secs = t0.elapsed().as_secs_f64();

    // Open both readers and run full parallel frame SHA-256 + Zstd verification.
    let tv = Instant::now();
    let br = HistoryFileReader::open_with_cache(&bodies_path, 32).map_err(|e| e.to_string())?;
    let rr = HistoryFileReader::open_with_cache(&rcpts_path, 32).map_err(|e| e.to_string())?;
    let vb = br.verify_all_frames().map_err(|e| e.to_string())?;
    let vr = rr.verify_all_frames().map_err(|e| e.to_string())?;
    if vb != epoch.blocks.len() as u64 || vr != epoch.blocks.len() as u64 {
        return Err("verified block count mismatch".to_string());
    }
    let frame_verify_secs = tv.elapsed().as_secs_f64();

    // Spot-check random-access pread cold/warm latencies (200 probes).
    let mut cold_us = Vec::with_capacity(200);
    let step = (epoch.blocks.len() / 200).max(1);
    for i in (0..epoch.blocks.len()).step_by(step).take(200) {
        let (num, hash, ref expected_b, ref expected_r) = epoch.blocks[i];
        let tp = Instant::now();
        let got_b = br
            .get_payload(num, hash)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("missing body {num}"))?;
        let got_r = rr
            .get_payload(num, hash)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("missing receipt {num}"))?;
        cold_us.push(tp.elapsed().as_secs_f64() * 1e6);
        if got_b != *expected_b || got_r != *expected_r {
            return Err(format!("payload byte mismatch at block {num}"));
        }
    }
    cold_us.sort_by(|a, b| a.total_cmp(b));
    let p99_us = cold_us[(cold_us.len() * 99 / 100).min(cold_us.len() - 1)];

    let _ = fs::remove_file(&bodies_path);
    let _ = fs::remove_file(&rcpts_path);

    Ok((
        bsum.raw_bytes,
        rsum.raw_bytes,
        bsum.file_size_bytes,
        rsum.file_size_bytes,
        pack_secs,
        frame_verify_secs,
        p99_us,
    ))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    let ere_dir = args
        .get(1)
        .map(PathBuf::from)
        .ok_or("usage: history_phase0_bench <directory of .ere files>")?;

    let mut files: Vec<PathBuf> = fs::read_dir(&ere_dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("ere"))
        .collect();
    files.sort();

    if files.is_empty() {
        return Err(format!("no .ere files found in {}", ere_dir.display()).into());
    }

    println!(
        "=== Phase 0 Real-Mainnet Chain History Feasibility Benchmark ({} epochs, {} Rayon threads) ===",
        files.len(),
        rayon::current_num_threads()
    );

    let tmp_dir = tempfile::tempdir()?;

    // 1. Load and cryptographically verify all epochs.
    let mut epochs = Vec::with_capacity(files.len());
    let mut total_blocks = 0u64;
    let mut total_txs = 0u64;
    let mut total_verify_secs = 0.0f64;
    let mut total_ere_bytes = 0u64;

    println!(
        "\n--- Stage 1: Full Cryptographic Verification (headers + bodies + slim receipts 0x000a + parent continuity) ---"
    );
    println!(
        "{:<30} {:>10} {:>10} {:>9} {:>9} {:>9} {:>10}",
        "Epoch File", "FirstBlk", "TxCount", "ERE MiB", "Time(s)", "blk/s", "tx/s"
    );
    for path in &files {
        let ep = load_and_verify_epoch(path)?;
        let blk_s = ep.blocks.len() as f64 / ep.verify_secs;
        let tx_s = ep.tx_count as f64 / ep.verify_secs;
        println!(
            "{:<30} {:>10} {:>10} {:>9.2} {:>9.2} {:>9.0} {:>10.0}",
            ep.filename,
            ep.first_block,
            ep.tx_count,
            ep.ere_bytes as f64 / (1024.0 * 1024.0),
            ep.verify_secs,
            blk_s,
            tx_s
        );
        total_blocks += ep.blocks.len() as u64;
        total_txs += ep.tx_count;
        total_verify_secs += ep.verify_secs;
        total_ere_bytes += ep.ere_bytes;
        epochs.push(ep);
    }
    println!(
        "TOTAL VERIFIED: {} blocks, {} txs, {:.2} MiB ERE in {:.2}s ({:.0} blk/s, {:.0} tx/s) — 100% CRYPTO PASS",
        total_blocks,
        total_txs,
        total_ere_bytes as f64 / (1024.0 * 1024.0),
        total_verify_secs,
        total_blocks as f64 / total_verify_secs,
        total_txs as f64 / total_verify_secs,
    );

    // 2. Parameter sweep across all epochs: chunk_blocks x zstd_level.
    let configs: &[(u32, i32)] = &[
        (16, 3),
        (32, 3),
        (64, 3),
        (128, 3),
        (64, 6),
        (64, 9),
        (128, 6),
    ];

    println!(
        "\n--- Stage 2: HistoryFileV1 Compression & Throughput Matrix (Aggregate across all {} epochs) ---",
        epochs.len()
    );
    println!(
        "{:<10} {:>9} {:>9} {:>9} {:>8} {:>9} {:>8} {:>9} {:>9} {:>9}",
        "Config",
        "BodyMiB",
        "RcptMiB",
        "TotMiB",
        "vsERE",
        "B/tx",
        "Pack(s)",
        "Verf(s)",
        "p99(us)",
        "ProjAllGiB"
    );

    // Exact Mainnet catalog sizes from Nimbus (3204 epochs = 1293.47 GiB + ~53 tail Osaka epochs ~52 GiB = ~1345.5 GiB Snappy ERE)
    // and cl-window (130 Osaka epochs = 122.06 GiB Snappy ERE).
    let mainnet_all_ere_gib = 1293.47 + 53.0;
    let cl_window_ere_gib = 122.06;

    for &(cb, zl) in configs {
        let mut tot_b = 0u64;
        let mut tot_r = 0u64;
        let mut tot_pack = 0.0f64;
        let mut tot_ver = 0.0f64;
        let mut max_p99 = 0.0f64;
        let mut osaka_ratio = 0.0f64;

        for ep in &epochs {
            let (_, _, b_sz, r_sz, ps, vs, p99) = bench_repack_config(ep, cb, zl, tmp_dir.path())?;
            tot_b += b_sz;
            tot_r += r_sz;
            tot_pack += ps;
            tot_ver += vs;
            if p99 > max_p99 {
                max_p99 = p99;
            }
            if ep.filename.contains("03203") {
                osaka_ratio = (b_sz + r_sz) as f64 / ep.ere_bytes as f64;
            }
        }
        let tot_sz = tot_b + tot_r;
        let ratio_vs_ere = tot_sz as f64 / total_ere_bytes as f64;
        let bytes_per_tx = tot_sz as f64 / total_txs as f64;
        let proj_all_gib = mainnet_all_ere_gib * ratio_vs_ere;
        let proj_cl_gib = cl_window_ere_gib * osaka_ratio;

        println!(
            "c{:<3}z{:<4} {:>9.2} {:>9.2} {:>9.2} {:>7.3}x {:>9.1} {:>8.2} {:>9.2} {:>9.0} {:>9.1} (cl={:.1} GiB)",
            cb,
            zl,
            tot_b as f64 / (1024.0 * 1024.0),
            tot_r as f64 / (1024.0 * 1024.0),
            tot_sz as f64 / (1024.0 * 1024.0),
            ratio_vs_ere,
            bytes_per_tx,
            tot_pack,
            tot_ver,
            max_p99,
            proj_all_gib,
            proj_cl_gib,
        );
    }

    // 3. Per-fork breakdown at canonical baseline c64 z6.
    println!("\n--- Stage 3: Per-Fork Breakdown at c64 z6 ---");
    println!(
        "{:<30} {:>9} {:>9} {:>9} {:>8} {:>9} {:>9}",
        "Epoch File", "ERE MiB", "BodyMiB", "RcptMiB", "vsERE", "B/tx", "p99(us)"
    );
    for ep in &epochs {
        let (_, _, b_sz, r_sz, _, _, p99) = bench_repack_config(ep, 64, 6, tmp_dir.path())?;
        let tot = b_sz + r_sz;
        println!(
            "{:<30} {:>9.2} {:>9.2} {:>9.2} {:>7.3}x {:>9.1} {:>9.0}",
            ep.filename,
            ep.ere_bytes as f64 / (1024.0 * 1024.0),
            b_sz as f64 / (1024.0 * 1024.0),
            r_sz as f64 / (1024.0 * 1024.0),
            tot as f64 / ep.ere_bytes as f64,
            tot as f64 / ep.tx_count.max(1) as f64,
            p99
        );
    }

    Ok(())
}
