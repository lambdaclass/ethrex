//! Re-derives transaction roots, ommers hashes, withdrawals roots, receipts roots, and logs
//! blooms of every stored block in `[first..=last]` from the bodies and receipts on disk
//! (including mounted immutable `HistoryFileV1` segments), and compares them against the
//! canonical headers. Exits with non-zero status on ANY missing or mismatched block.

use std::{
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use clap::Parser;
use ethrex_common::{
    H256,
    types::{compute_receipts_root_and_logs_bloom, validate_block_body},
};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{EngineType, Store};

#[derive(Parser)]
#[command(
    about = "Re-derive tx/ommers/withdrawals/receipt roots and logs blooms and fail closed on any mismatch"
)]
struct Args {
    /// Datadir to validate (use a snapshot or cleanly stopped node).
    #[arg(long)]
    datadir: String,
    /// Storage backend (`ethrexdb` or `rocksdb`).
    #[arg(long = "storage-backend", default_value = "ethrexdb")]
    storage_backend: String,
    #[arg(long)]
    first: u64,
    #[arg(long)]
    last: u64,
    /// Parallel workers. Each opens its own read path over the same store.
    #[arg(long, default_value_t = 12)]
    workers: u64,
}

#[derive(Default)]
struct Counts {
    checked: AtomicU64,
    missing_body: AtomicU64,
    missing_header: AtomicU64,
    bad_body: AtomicU64,
    bad_receipts: AtomicU64,
    bad_bloom: AtomicU64,
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    if args.last < args.first || args.workers == 0 {
        eprintln!(
            "invalid range {}..={} or workers={}",
            args.first, args.last, args.workers
        );
        return ExitCode::FAILURE;
    }
    let engine = match args.storage_backend.trim().to_ascii_lowercase().as_str() {
        "ethrexdb" => EngineType::EthrexDbHybrid,
        "rocksdb" => EngineType::RocksDB,
        other => {
            eprintln!("unsupported --storage-backend `{other}` (expected `ethrexdb` or `rocksdb`)");
            return ExitCode::FAILURE;
        }
    };
    let store = match Store::new(&args.datadir, engine) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("failed to open store at {}: {e}", args.datadir);
            return ExitCode::FAILURE;
        }
    };

    let counts = Arc::new(Counts::default());
    let total = args.last - args.first + 1;
    let started = Instant::now();

    let per = total.div_ceil(args.workers);
    let mut tasks = Vec::new();
    for w in 0..args.workers {
        let lo = args.first + w * per;
        if lo > args.last {
            break;
        }
        let hi = (lo + per - 1).min(args.last);
        let store = store.clone();
        let counts = counts.clone();
        tasks.push(tokio::spawn(async move {
            let crypto = NativeCrypto;
            for n in lo..=hi {
                let Ok(Some(header)) = store.get_block_header(n) else {
                    counts.missing_header.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                let Ok(Some(body)) = store.get_block_body(n).await else {
                    counts.missing_body.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                let ommers_hash = H256(crypto.keccak256(&body.ommers.encode_to_vec()));
                if ommers_hash != header.ommers_hash
                    || validate_block_body(&header, &body, &crypto).is_err()
                {
                    counts.bad_body.fetch_add(1, Ordering::Relaxed);
                    eprintln!("BAD BODY block {n}");
                }
                let receipts = match store.get_receipts_for_block(&header.hash()).await {
                    Ok(r) => r,
                    Err(e) => {
                        counts.bad_receipts.fetch_add(1, Ordering::Relaxed);
                        eprintln!("RECEIPT READ ERROR block {n}: {e}");
                        continue;
                    }
                };
                if receipts.len() != body.transactions.len() {
                    counts.bad_receipts.fetch_add(1, Ordering::Relaxed);
                    eprintln!(
                        "BAD RECEIPT COUNT block {n} (stored {} receipts, {} txs)",
                        receipts.len(),
                        body.transactions.len()
                    );
                } else {
                    let (receipts_root, logs_bloom) =
                        compute_receipts_root_and_logs_bloom(&receipts, &crypto);
                    if receipts_root != header.receipts_root {
                        counts.bad_receipts.fetch_add(1, Ordering::Relaxed);
                        eprintln!("BAD RECEIPT ROOT block {n}");
                    }
                    if logs_bloom != header.logs_bloom {
                        counts.bad_bloom.fetch_add(1, Ordering::Relaxed);
                        eprintln!("BAD LOGS BLOOM block {n}");
                    }
                }
                let done = counts.checked.fetch_add(1, Ordering::Relaxed) + 1;
                if done.is_multiple_of(250_000) {
                    let rate = done as f64 / started.elapsed().as_secs_f64();
                    println!(
                        "  {done}/{total} checked  {rate:.0} blk/s  eta {:.0} min",
                        (total - done) as f64 / rate / 60.0
                    );
                }
            }
        }));
    }

    let mut worker_failed = false;
    for t in tasks {
        if let Err(e) = t.await {
            eprintln!("validator worker panicked: {e}");
            worker_failed = true;
        }
    }

    let checked = counts.checked.load(Ordering::Relaxed);
    let missing_header = counts.missing_header.load(Ordering::Relaxed);
    let missing_body = counts.missing_body.load(Ordering::Relaxed);
    let bad_body = counts.bad_body.load(Ordering::Relaxed);
    let bad_receipts = counts.bad_receipts.load(Ordering::Relaxed);
    let bad_bloom = counts.bad_bloom.load(Ordering::Relaxed);
    let secs = started.elapsed().as_secs_f64();

    println!("\n===== RESULT =====");
    println!("backend            {}", args.storage_backend);
    println!("range              {}..={}", args.first, args.last);
    println!("blocks checked     {checked}/{total}");
    println!("missing header     {missing_header}");
    println!("missing body       {missing_body}");
    println!("BAD BODY ROOTS     {bad_body}");
    println!("BAD RECEIPT ROOTS  {bad_receipts}");
    println!("BAD LOGS BLOOMS    {bad_bloom}");
    println!("elapsed            {:.1}s ({:.1} min)", secs, secs / 60.0);

    if worker_failed
        || checked != total
        || missing_header > 0
        || missing_body > 0
        || bad_body > 0
        || bad_receipts > 0
        || bad_bloom > 0
    {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
