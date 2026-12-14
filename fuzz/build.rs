//! Reads the JSON-RPC method table out of the node's router, so the RPC fuzz target, its
//! seeds and its coverage test follow the router instead of a copy of it.
//!
//! Every `map_<namespace>_requests*` function in `crates/networking/rpc/rpc.rs` (public or
//! not) is either a `match` on the method name with one string-literal arm per method and an
//! `unknown_*` fallback, or a wrapper that only forwards to another `map_*` function. Each
//! literal becomes an entry of `RPC_METHODS` (in `OUT_DIR/rpc_methods.rs`). Anything else
//! fails the build: an arm in another shape, a router whose `match` this reader does not
//! find, or one that yields no method. A router that changes shape must not quietly drop
//! methods (or a whole namespace) from the fuzz coverage.

use std::{env, fs, path::Path};

const ROUTER: &str = "../crates/networking/rpc/rpc.rs";

fn main() {
    println!("cargo:rerun-if-changed={ROUTER}");
    let source = fs::read_to_string(ROUTER).unwrap_or_else(|err| panic!("{ROUTER}: {err}"));
    let mut methods = Vec::new();
    let mut routers = 0;
    let mut lines = source.lines();
    while let Some(line) = lines.next() {
        let Some(name) = router_name(line) else {
            continue;
        };
        routers += 1;
        let before = methods.len();
        let mut arm_indent = None;
        let mut in_match = false;
        let mut forwards = false;
        for line in lines.by_ref() {
            if line == "}" {
                break;
            }
            let trimmed = line.trim_start();
            if !in_match {
                in_match = trimmed.starts_with("match req.method.as_str() {");
                forwards |= trimmed.starts_with("map_") && trimmed.contains("_requests");
                continue;
            }
            let indent = line.len() - trimmed.len();
            let arm_indent = *arm_indent.get_or_insert(indent);
            if indent != arm_indent || trimmed.starts_with("//") {
                continue;
            }
            if !trimmed.contains("=>") {
                // The closing line of a multi-line arm body (`}`, `))`, `.await,`).
                assert!(
                    trimmed.starts_with(['}', ')', ']', '.']),
                    "{ROUTER}: `{name}` has an arm this reader does not understand: \
                     `{trimmed}`. Teach fuzz/build.rs the new shape."
                );
                continue;
            }
            let pattern = trimmed
                .split("=>")
                .next()
                .unwrap_or_default()
                .trim()
                .trim_start_matches('|')
                .trim();
            if pattern.starts_with("unknown_") {
                continue;
            }
            let literals: Vec<&str> = pattern
                .split('|')
                .map(|alternative| alternative.trim())
                .collect();
            for literal in &literals {
                let method = literal
                    .strip_prefix('"')
                    .and_then(|rest| rest.strip_suffix('"'))
                    .unwrap_or_else(|| {
                        panic!(
                            "{ROUTER}: `{name}` has an arm this reader does not understand: \
                             `{trimmed}`. Teach fuzz/build.rs the new shape."
                        )
                    });
                methods.push(method.to_string());
            }
        }
        let found = methods.len() - before;
        assert!(
            if in_match { found > 0 } else { forwards },
            "{ROUTER}: `{name}` is neither a `match req.method.as_str()` with string-literal \
             arms (found {found} methods) nor a wrapper forwarding to another `map_*` \
             function. Teach fuzz/build.rs the new shape."
        );
    }
    assert!(
        routers >= 8 && methods.len() > 50,
        "{ROUTER}: found {routers} routers and {} methods; the router changed shape, \
         update fuzz/build.rs",
        methods.len()
    );
    methods.sort();
    methods.dedup();

    let mut out = String::from(
        "/// Every JSON-RPC method the node's router serves, read from \
         `crates/networking/rpc/rpc.rs` by `fuzz/build.rs`.\npub const RPC_METHODS: &[&str] = &[\n",
    );
    for method in &methods {
        out.push_str(&format!("    {method:?},\n"));
    }
    out.push_str("];\n");
    let dest = Path::new(&env::var("OUT_DIR").expect("OUT_DIR")).join("rpc_methods.rs");
    fs::write(&dest, out).unwrap_or_else(|err| panic!("{}: {err}", dest.display()));
}

/// `Some(name)` when `line` opens one of the router's per-namespace dispatch functions.
fn router_name(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("pub ").unwrap_or(line);
    let rest = rest.strip_prefix("async ").unwrap_or(rest);
    let rest = rest.strip_prefix("fn ")?;
    let name = rest.split(['(', '<']).next()?;
    // The per-port routers dispatch on the namespace, not the method name.
    let port_router =
        name.starts_with("map_http_requests") || name.starts_with("map_authrpc_requests");
    (name.starts_with("map_") && name.contains("_requests") && !port_router).then_some(name)
}
