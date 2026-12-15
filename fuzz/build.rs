//! Reads the JSON-RPC method table out of the node's router, so the RPC fuzz target, its
//! seeds and its coverage test follow the router instead of a copy of it.
//!
//! Every `map_<namespace>_requests*` function in `crates/networking/rpc/rpc.rs` (public or
//! not) is either a `match` on the method name with one string-literal arm per method and an
//! `unknown_*` fallback, or a wrapper that only forwards to another `map_*` function. Each
//! literal becomes an entry of `RPC_METHODS` (in `OUT_DIR/rpc_methods.rs`), and so does
//! each literal arm of any other function's `match req.method.as_str()` (the ports' fast
//! paths), so a method served only there is in the table too. Anything else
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
        let Some((name, required)) = router_name(line) else {
            continue;
        };
        routers += usize::from(required);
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
            // The first line of a pattern that goes on below (`"a"` then `| "b" => ...`).
            let continues = !trimmed.contains("=>") && trimmed.starts_with('"');
            if !trimmed.contains("=>") && !continues {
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
                .trim_end_matches('|')
                .trim();
            // The fallback: `unknown_*` in a namespace router, `_` in a port's fast path.
            if pattern.starts_with("unknown_") || pattern == "_" {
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
            !required || if in_match { found > 0 } else { forwards },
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
    check_every_method_literal_is_listed(&source, &methods);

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

/// `Some((name, required))` when `line` opens a function whose `match req.method.as_str()`
/// arms, if it has one, dispatch methods. `required` for the per-namespace routers, which
/// must match or forward; the other functions are the ports' fast paths (a method served
/// only there is still in the table) and the dispatch of their namespaces. The WebSocket
/// subscription methods are not served over HTTP or Auth-RPC, so the WebSocket
/// functions are left out.
fn router_name(line: &str) -> Option<(&str, bool)> {
    let rest = ["pub ", "pub(crate) ", "pub(super) "]
        .iter()
        .find_map(|visibility| line.strip_prefix(visibility))
        .unwrap_or(line);
    let rest = rest.strip_prefix("async ").unwrap_or(rest);
    let rest = rest.strip_prefix("fn ")?;
    let name = rest.split(['(', '<']).next()?;
    // The per-port routers dispatch on the namespace, not the method name.
    let port_router =
        name.starts_with("map_http_requests") || name.starts_with("map_authrpc_requests");
    if name.contains("ws") {
        return None;
    }
    Some((
        name,
        name.starts_with("map_") && name.contains("_requests") && !port_router,
    ))
}

/// Method-like string literals in the router's code (tests aside) that are not methods it
/// serves over HTTP or Auth-RPC, each with the reason.
const NOT_METHODS: &[(&str, &str)] = &[
    (
        "engine_newPayload",
        "a prefix the router matches the versions by",
    ),
    (
        "engine_forkchoiceUpdated",
        "a prefix the router matches the versions by",
    ),
    (
        "eth_sendTransaction",
        "listed as order-sensitive in batches, not served",
    ),
    ("eth_subscribe", "WebSocket only"),
    ("eth_unsubscribe", "WebSocket only"),
    ("eth_subscription", "the WebSocket notification method"),
];

/// Every string literal in the router's non-test code that looks like a method name
/// (`<namespace>_<name>`, comments aside) must be in the table or in [`NOT_METHODS`]: a method dispatched in
/// a shape this reader does not parse (a `matches!`, a `match` on `as_ref()`) then fails
/// the build instead of going unseeded.
fn check_every_method_literal_is_listed(source: &str, methods: &[String]) {
    const NAMESPACES: &[&str] = &[
        "eth", "engine", "debug", "admin", "net", "web3", "txpool", "mempool", "testing", "ethrex",
    ];
    // The unit tests, whose requests name made-up methods, are the file's last item.
    let code = match source.split_once("\n#[cfg(test)]\nmod tests {\n") {
        Some((code, tests)) => {
            assert!(
                tests
                    .split_once("\n}\n")
                    .is_none_or(|(_, after)| after.trim().is_empty()),
                "{ROUTER}: code follows the unit-test module; teach fuzz/build.rs where the \
                 router's code ends"
            );
            code
        }
        None => source,
    };
    let mut unlisted = Vec::new();
    for literal in string_literals(code) {
        let Some((namespace, name)) = literal.split_once('_') else {
            continue;
        };
        let method_like = NAMESPACES.contains(&namespace)
            && name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if method_like
            && !methods.contains(&literal)
            && !NOT_METHODS.iter().any(|(name, _)| *name == literal)
        {
            unlisted.push(literal);
        }
    }
    unlisted.sort();
    unlisted.dedup();
    assert!(
        unlisted.is_empty(),
        "{ROUTER}: {unlisted:?} look like methods but are not in the method table: \
         teach fuzz/build.rs how they are dispatched, or add them to NOT_METHODS with a reason"
    );
}

/// The contents of the string literals in Rust `code`, skipping comments and character
/// literals; escapes are kept as written. Raw strings are read as plain ones, which is
/// enough for the router's code (it has none with a `"` inside).
fn string_literals(code: &str) -> Vec<String> {
    let mut literals = Vec::new();
    let mut chars = code.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            // Block comments nest in Rust.
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut depth = 1;
                let mut previous = ' ';
                for c in chars.by_ref() {
                    match (previous, c) {
                        ('*', '/') => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                            previous = ' ';
                            continue;
                        }
                        ('/', '*') => {
                            depth += 1;
                            previous = ' ';
                            continue;
                        }
                        _ => {}
                    }
                    previous = c;
                }
            }
            // A character literal (`'"'`, `'\''`); a lifetime (`'a`) is left as is.
            '\'' => {
                let mut ahead = chars.clone();
                let first = ahead.next();
                let literal_end = match first {
                    Some('\\') => {
                        ahead.next();
                        ahead.next() == Some('\'')
                    }
                    Some(_) => ahead.next() == Some('\''),
                    None => false,
                };
                if literal_end {
                    chars = ahead;
                }
            }
            '"' => {
                let mut literal = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => {
                            literal.push(c);
                            if let Some(escaped) = chars.next() {
                                literal.push(escaped);
                            }
                        }
                        '"' => break,
                        _ => literal.push(c),
                    }
                }
                literals.push(literal);
            }
            _ => {}
        }
    }
    literals
}
