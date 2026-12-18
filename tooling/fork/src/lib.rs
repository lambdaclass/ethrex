#![forbid(unsafe_code)]

//! `ethrex-fork` — Zero-copy, cryptographically verified Ethereum fork and local development
//! simulator built on EthrexDB + LEVM.

pub mod accounts;
pub mod backend;
pub mod engine;
pub mod error;
pub mod predeploys;
pub mod rpc;
pub mod security;
pub mod state;
pub mod verify;

pub use accounts::{DEFAULT_DERIVATION_PATH_PREFIX, DEFAULT_MNEMONIC, DevAccount};
pub use engine::{
    BranchSimulationResult, DEFAULT_BRANCH_NAME, ForkConfig, ForkEngine, ProfileReport,
    validate_branch_name,
};
pub use error::ForkError;
pub use rpc::{ForkServerHandle, build_router, dispatch_json_payload, start_rpc_server};
pub use security::SecurityConfig;
pub use state::{
    AccountDiffStatus, BranchStateDiff, DetailedAccountBranchDiff, MAX_DIFF_ACCOUNTS,
    MAX_DIFF_SLOTS_PER_ACCOUNT, MAX_DIFF_TOTAL_SLOTS, ValueDelta,
};

/// Render an Anvil-compatible startup banner (so scripts parsing `Listening on <addr>` and
/// default accounts/private keys work with zero friction).
pub fn format_startup_banner(engine: &ForkEngine, local_addr: std::net::SocketAddr) -> String {
    let mut out = String::new();
    out.push('\n');
    out.push_str(r#"        _   _                         __            _    "#);
    out.push('\n');
    out.push_str(r#"   ___ | |_| |__  _ __ _____  __     / _| ___  _ __| | __"#);
    out.push('\n');
    out.push_str(r#"  / _ \| __| '_ \| '__/ _ \ \/ /    | |_ / _ \| '__| |/ /"#);
    out.push('\n');
    out.push_str(r#" |  __/| |_| | | | | |  __/>  <     |  _| (_) | |  |   < "#);
    out.push('\n');
    out.push_str(r#"  \___| \__|_| |_|_|  \___/_/\_\    |_|  \___/|_|  |_|\_\"#);
    out.push_str("\n\n");
    out.push_str(&format!(
        "  Backend:      {} (booted in {:.2} ms)\n",
        engine.backend_kind(),
        engine.boot_elapsed.as_secs_f64() * 1000.0
    ));
    out.push_str(&format!(
        "  Chain ID:     {}  |  Head Block: #{}  |  Hardfork: {}\n",
        engine.chain_id(),
        engine.block_number(),
        engine.config.hardfork
    ));
    out.push_str(&format!(
        "  Security:     DNS-rebinding guard ON | Strict CORS {} | Auth {} | RPC Proof Verify {}\n\n",
        if engine.config.security.allowed_cors_origins.is_empty() {
            "ON"
        } else {
            "CUSTOM"
        },
        if engine.config.security.auth_token.is_some() {
            "BEARER"
        } else {
            "LOOPBACK-ONLY"
        },
        if engine.config.verify_rpc { "ON" } else { "OFF" }
    ));

    out.push_str("Available Accounts\n==================\n");
    let eth_div = ethrex_common::U256::exp10(18);
    let balance_eth = engine.config.initial_balance / eth_div;
    for (i, acct) in engine.dev_accounts.iter().enumerate() {
        out.push_str(&format!("({i}) {:#x} ({balance_eth} ETH)\n", acct.address));
    }

    out.push_str("\nPrivate Keys\n==================\n");
    for (i, acct) in engine.dev_accounts.iter().enumerate() {
        out.push_str(&format!("({i}) {}\n", acct.private_key_hex()));
    }

    out.push_str("\nWallet\n==================\n");
    out.push_str(&format!("Mnemonic:          {}\n", engine.config.mnemonic));
    out.push_str(&format!(
        "Derivation path:   {}\n\n",
        engine.config.derivation_path
    ));
    if let Some(ref ipc) = engine.config.ipc_path {
        out.push_str(&format!(
            "IPC socket:        {} (mode 0600)\n",
            ipc.display()
        ));
    }
    out.push_str(&format!("Listening on {local_addr}\n"));
    out
}
