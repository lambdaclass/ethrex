mod audit;
mod format;
mod proto_anchors;
mod proto_code_headers;
mod proto_cold_tier;

use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!(
            "Usage: {} <audit|proto-anchors|proto-cold-tier|proto-code-headers|all> <datadir>",
            args[0]
        );
        std::process::exit(1);
    }
    let cmd = args[1].as_str();
    let datadir = PathBuf::from(&args[2]);
    match cmd {
        "audit" => audit::run_audit(&datadir),
        "proto-anchors" => proto_anchors::run_proto_anchors(&datadir),
        "proto-cold-tier" => proto_cold_tier::run_proto_cold_tier(&datadir),
        "proto-code-headers" => proto_code_headers::run_proto_code_headers(&datadir),
        "all" => {
            audit::run_audit(&datadir);
            proto_anchors::run_proto_anchors(&datadir);
            proto_cold_tier::run_proto_cold_tier(&datadir);
            proto_code_headers::run_proto_code_headers(&datadir);
        }
        _ => {
            eprintln!("Unknown subcommand: {cmd}");
            std::process::exit(1);
        }
    }
}
