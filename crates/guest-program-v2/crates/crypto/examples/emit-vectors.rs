//! Writes the `crypto-test` ZisK guest's inputs: `<name>.bin` is one `crypto::ops` call,
//! `<name>.out` the host arm's output for it, and `manifest.tsv` lists them.
//!
//!   cargo run --release -p crypto --example emit-vectors -- --out <dir>
//!
//! The calls are `support::crypto_test_calls()`, which `tests/zisk_vector_coverage.rs` checks
//! against the branches of the ZisK arm. The guest (`bin/zisk` with its `crypto-test` feature)
//! writes `crypto::ops::run`'s output, so each `.bin` run under ziskemu must give `.out` byte for
//! byte.

#[path = "../tests/support/mod.rs"]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crypto::HostCrypto;
use crypto::ops::{Op, run};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let out = match args.as_slice() {
        [flag, dir] if flag == "--out" => PathBuf::from(dir),
        _ => {
            eprintln!("usage: emit-vectors --out <dir>");
            return ExitCode::from(2);
        }
    };
    match emit(&out) {
        Ok(count) => {
            println!("wrote {count} vectors to {}", out.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("emit-vectors: {error}");
            ExitCode::FAILURE
        }
    }
}

fn emit(out: &Path) -> std::io::Result<usize> {
    fs::create_dir_all(out)?;
    // A vector dropped since the last run must not linger: every .bin here is read as a vector.
    for entry in fs::read_dir(out)? {
        let path = entry?.path();
        if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("bin" | "out")
        ) {
            fs::remove_file(path)?;
        }
    }

    let calls = support::crypto_test_calls();
    let mut manifest = String::from("name\top\tsource\tvector\tinput_len\toutput_len\n");
    for (index, (source, vector, call)) in calls.iter().enumerate() {
        let op = call
            .first()
            .and_then(|byte| Op::from_byte(*byte))
            .map_or("unknown", Op::name);
        let name = format!("{index:04}-{op}");
        let output = run(&HostCrypto, call);
        fs::write(out.join(format!("{name}.bin")), call)?;
        fs::write(out.join(format!("{name}.out")), &output)?;
        manifest.push_str(&format!(
            "{name}\t{op}\t{source}\t{}\t{}\t{}\n",
            vector.replace('\t', " "),
            call.len(),
            output.len()
        ));
    }
    fs::write(out.join("manifest.tsv"), manifest)?;
    Ok(calls.len())
}
