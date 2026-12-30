//! The differential fuzzer: generated cases run on the guest's EVM and on three oracles: the
//! node's LEVM (this tree's, through its block execution entry points) and revm in process, and
//! geth's `evm t8n` as a subprocess. Any difference with one of them is a crasher, and when the
//! oracles disagree among themselves the execution spec's own t8n decides. Host only.

pub mod bal;
pub mod case;
pub mod crasher;
pub mod diagnose;
pub mod exclusions;
pub mod generate;
pub mod json;
pub mod minimize;
pub mod oracle;
pub mod outcome;
pub mod precompile_inputs;
pub mod rng;
pub mod run;
pub mod sweep;

use std::path::PathBuf;

/// The workspace this crate belongs to: the parent of its manifest directory.
pub fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().map(PathBuf::from).unwrap_or(manifest)
}

/// The geth release whose `evm t8n` is oracle 3. `oracle::geth::Geth::locate` refuses any other.
pub const GETH_VERSION: &str = "v1.17.8";

/// The revm release of oracle 2, the version `Cargo.toml` pins.
pub const REVM_VERSION: &str = "43.0.1";

#[cfg(test)]
mod tests {
    #[test]
    fn the_geth_and_revm_pins_are_the_releases_the_oracles_run() {
        assert_eq!(super::GETH_VERSION, "v1.17.8");
        let manifest = include_str!("../Cargo.toml");
        let revm = format!("revm = {{ version = \"={}\"", super::REVM_VERSION);
        assert!(
            manifest.contains(&revm),
            "Cargo.toml pins revm other than {revm}"
        );
    }
}
