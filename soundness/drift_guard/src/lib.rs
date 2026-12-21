#![forbid(unsafe_code)]

//! Helper utilities for ethrex's Model-Code Drift Guard (`soundness/drift_guard/`):
//! - Standard bytewise FNV-1a 64-bit protocol-constant fingerprinting.
//! - Syntax-aware `syn::parse_file` Rust function, `if`-branch, and `match`-arm
//!   extraction (unique `(impl_type, fn_name)` and branch scoping — never crosses
//!   control-flow boundaries!).
//! - Strict TLA+ `.tla` and `.cfg` parsers (exact typed constants, duplicate
//!   rejection, strict `CHECK_DEADLOCK`, `SPECIFICATION`, `Fairness` conjunctions,
//!   and domain-checked `Next` disjunct grammar).

use proc_macro2::{TokenStream, TokenTree};
use quote::ToTokens;
use std::collections::{BTreeMap, BTreeSet};
use syn::{Attribute, Block, Expr, ExprCall, Item, Stmt, Type};

/// Standard bytewise FNV-1a 64-bit hash (offset basis `0xcbf29ce484222325`,
/// prime `0x00000100000001b3`) for deterministic protocol-constant fingerprints.
#[derive(Clone, Copy, Debug)]
pub struct Fnv1a64(u64);

impl Default for Fnv1a64 {
    fn default() -> Self {
        Self::new()
    }
}

impl Fnv1a64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    pub const fn new() -> Self {
        Self(Self::OFFSET_BASIS)
    }

    pub fn update_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    pub fn update_u64(&mut self, value: u64) {
        self.update_bytes(&value.to_le_bytes());
    }

    pub fn update_str(&mut self, value: &str) {
        self.update_u64(value.len() as u64);
        self.update_bytes(value.as_bytes());
    }

    pub fn update_named_u64(&mut self, name: &str, value: u64) {
        self.update_str(name);
        self.update_u64(value);
    }

    pub const fn finish(self) -> u64 {
        self.0
    }
}

/// Remove all ASCII whitespace so token-sequence anchor comparisons are immune
/// to rustfmt wrapping while preserving exact receiver, method, and argument tokens.
pub fn compact_rust_tokens(src: &str) -> String {
    src.chars().filter(|c| !c.is_ascii_whitespace()).collect()
}

fn impl_self_type_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(tp) => tp.path.segments.last().map(|seg| seg.ident.to_string()),
        Type::Reference(r) => impl_self_type_name(&r.elem),
        Type::Group(g) => impl_self_type_name(&g.elem),
        Type::Paren(p) => impl_self_type_name(&p.elem),
        _ => None,
    }
}

fn collect_matching_fn_blocks(
    items: &[Item],
    impl_type: Option<&str>,
    fn_name: &str,
    out: &mut Vec<(String, Block)>,
) {
    for item in items {
        match item {
            Item::Fn(item_fn) => {
                if impl_type.is_none() && item_fn.sig.ident == fn_name {
                    out.push((format!("fn {fn_name}"), (*item_fn.block).clone()));
                }
            }
            Item::Impl(item_impl) => {
                let self_name = impl_self_type_name(&item_impl.self_ty);
                let type_matches = match impl_type {
                    Some(expected) => self_name.as_deref() == Some(expected),
                    None => false,
                };
                if type_matches {
                    for impl_item in &item_impl.items {
                        if let syn::ImplItem::Fn(method) = impl_item
                            && method.sig.ident == fn_name
                        {
                            let label = format!(
                                "impl {}::{}",
                                self_name.as_deref().unwrap_or("<unknown>"),
                                fn_name
                            );
                            out.push((label, method.block.clone()));
                        }
                    }
                }
            }
            Item::Mod(item_mod) => {
                if let Some((_, mod_items)) = &item_mod.content {
                    collect_matching_fn_blocks(mod_items, impl_type, fn_name, out);
                }
            }
            _ => {}
        }
    }
}

fn extract_unique_fn_block(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
) -> Result<Block, String> {
    let parsed = syn::parse_file(src).map_err(|e| format!("syn::parse_file failed: {e}"))?;
    let mut matches = Vec::new();
    collect_matching_fn_blocks(&parsed.items, impl_type, fn_name, &mut matches);
    match matches.len() {
        0 => Err(format!(
            "no matching function found for ({impl_type:?}, `{fn_name}`)"
        )),
        1 => Ok(matches.remove(0).1),
        n => {
            let labels: Vec<&str> = matches.iter().map(|(l, _)| l.as_str()).collect();
            Err(format!(
                "ambiguous function match ({n} definitions) for ({impl_type:?}, `{fn_name}`): {labels:?}"
            ))
        }
    }
}

/// Parse `src` using `syn::parse_file`, locate the **unique** function matching
/// `(impl_type, fn_name)`, and return its comment-stripped canonical token stream.
pub fn extract_unique_fn_tokens(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
) -> Result<String, String> {
    let block = extract_unique_fn_block(src, impl_type, fn_name)?;
    Ok(block.to_token_stream().to_string())
}

/// Parse `src` using `syn::parse_file`, locate the **unique** function matching
/// `(impl_type, fn_name)`, and return its direct top-level statements.
pub fn extract_unique_fn_stmts(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
) -> Result<Vec<TopLevelStmt>, String> {
    let block = extract_unique_fn_block(src, impl_type, fn_name)?;
    Ok(block_top_level_stmts(&block))
}

/// Parsed method-call chain: `(receiver_tokens, [(method_name, [arg_tokens...]), ...])`.
pub type MethodChain = (String, Vec<(String, Vec<String>)>);

/// One direct top-level statement extracted from a `syn::Block`, recording:
/// - `unconditional`: `true` ONLY for statements that directly and unconditionally execute
///   their top-level expression (NEVER `Stmt::Item`, `Expr::If`, `Expr::Match`, `Expr::Closure`,
///   `Expr::Async`, `Expr::Block`, `Expr::Loop`, `Expr::While`, `Expr::ForLoop`, or `let ... else`).
/// - `tokens`: canonical token stream of the full statement.
/// - `direct_expr`: for unconditional statements, the direct unwrapped executed expression
///   (peeling ONLY `let <pat> = <e>;` / `(<e>)` without entering closures, blocks, or branches).
/// - `direct_if_cond`: for direct `if <cond> { ... }` statements, the exact condition tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopLevelStmt {
    pub unconditional: bool,
    pub is_direct_try_expr: bool,
    pub is_direct_try_await_expr: bool,
    pub is_terminal_expr: bool,
    pub direct_call_callee: Option<String>,
    pub direct_ok_inner_call: Option<(String, Vec<String>)>,
    pub try_await_call_callee: Option<String>,
    pub direct_try_method_chain: Option<MethodChain>,
    pub tokens: String,
    pub direct_expr: Option<String>,
    pub direct_if_cond: Option<String>,
}

fn peel_transparent_parens(mut expr: &Expr) -> &Expr {
    while let Expr::Group(g) = expr {
        expr = &g.expr;
    }
    while let Expr::Paren(p) = expr {
        expr = &p.expr;
    }
    expr
}

fn expr_is_direct_unconditional(expr: &Expr) -> bool {
    let e = peel_transparent_parens(expr);
    !matches!(
        e,
        Expr::If(_)
            | Expr::Match(_)
            | Expr::Closure(_)
            | Expr::Async(_)
            | Expr::Block(_)
            | Expr::Loop(_)
            | Expr::While(_)
            | Expr::ForLoop(_)
            | Expr::Unsafe(_)
            | Expr::TryBlock(_)
    )
}

fn extract_method_chain(expr: &Expr) -> Option<MethodChain> {
    let mut cur = peel_transparent_parens(expr);
    let mut rev_methods = Vec::new();
    while let Expr::MethodCall(mc) = cur {
        let args = mc
            .args
            .iter()
            .map(|a| compact_rust_tokens(&a.to_token_stream().to_string()))
            .collect();
        rev_methods.push((mc.method.to_string(), args));
        cur = peel_transparent_parens(&mc.receiver);
    }
    if rev_methods.is_empty() {
        return None;
    }
    rev_methods.reverse();
    Some((
        compact_rust_tokens(&cur.to_token_stream().to_string()),
        rev_methods,
    ))
}

fn build_top_level_stmt(stmt: &Stmt) -> TopLevelStmt {
    let tokens = stmt.to_token_stream().to_string();
    match stmt {
        Stmt::Expr(expr, semi) => {
            let e = peel_transparent_parens(expr);
            let is_direct_try_expr = matches!(e, Expr::Try(_));
            let is_direct_try_await_expr = matches!(
                e,
                Expr::Try(t) if matches!(peel_transparent_parens(&t.expr), Expr::Await(_))
            );
            let is_terminal_expr = semi.is_none();
            let direct_call_callee = match e {
                Expr::Call(call) => Some(compact_rust_tokens(
                    &call.func.to_token_stream().to_string(),
                )),
                _ => None,
            };
            let direct_ok_inner_call = match e {
                Expr::Call(outer)
                    if compact_rust_tokens(&outer.func.to_token_stream().to_string()) == "Ok"
                        && outer.args.len() == 1 =>
                {
                    match peel_transparent_parens(&outer.args[0]) {
                        Expr::Call(inner) => Some((
                            compact_rust_tokens(&inner.func.to_token_stream().to_string()),
                            inner
                                .args
                                .iter()
                                .map(|a| compact_rust_tokens(&a.to_token_stream().to_string()))
                                .collect(),
                        )),
                        _ => None,
                    }
                }
                _ => None,
            };
            let try_await_call_callee = match e {
                Expr::Try(t) => match peel_transparent_parens(&t.expr) {
                    Expr::Await(a) => match peel_transparent_parens(&a.base) {
                        Expr::Call(call) => Some(compact_rust_tokens(
                            &call.func.to_token_stream().to_string(),
                        )),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            };
            let direct_try_method_chain = match e {
                Expr::Try(t) => extract_method_chain(&t.expr),
                _ => None,
            };
            let direct_if_cond = match e {
                Expr::If(ei) => Some(ei.cond.to_token_stream().to_string()),
                _ => None,
            };
            let unconditional = expr_is_direct_unconditional(e);
            TopLevelStmt {
                unconditional,
                is_direct_try_expr,
                is_direct_try_await_expr,
                is_terminal_expr,
                direct_call_callee,
                direct_ok_inner_call,
                try_await_call_callee,
                direct_try_method_chain,
                tokens,
                direct_expr: unconditional.then(|| e.to_token_stream().to_string()),
                direct_if_cond,
            }
        }
        Stmt::Local(local) => {
            let Some(init) = local.init.as_ref() else {
                return TopLevelStmt {
                    unconditional: true,
                    is_direct_try_expr: false,
                    is_direct_try_await_expr: false,
                    is_terminal_expr: false,
                    direct_call_callee: None,
                    direct_ok_inner_call: None,
                    try_await_call_callee: None,
                    direct_try_method_chain: None,
                    tokens,
                    direct_expr: None,
                    direct_if_cond: None,
                };
            };
            if init.diverge.is_some() {
                return TopLevelStmt {
                    unconditional: false,
                    is_direct_try_expr: false,
                    is_direct_try_await_expr: false,
                    is_terminal_expr: false,
                    direct_call_callee: None,
                    direct_ok_inner_call: None,
                    try_await_call_callee: None,
                    direct_try_method_chain: None,
                    tokens,
                    direct_expr: None,
                    direct_if_cond: None,
                };
            }
            let e = peel_transparent_parens(&init.expr);
            let unconditional = expr_is_direct_unconditional(e);
            TopLevelStmt {
                unconditional,
                is_direct_try_expr: false,
                is_direct_try_await_expr: false,
                is_terminal_expr: false,
                direct_call_callee: None,
                direct_ok_inner_call: None,
                try_await_call_callee: None,
                direct_try_method_chain: None,
                tokens,
                direct_expr: unconditional.then(|| e.to_token_stream().to_string()),
                direct_if_cond: None,
            }
        }
        Stmt::Macro(_) => TopLevelStmt {
            unconditional: true,
            is_direct_try_expr: false,
            is_direct_try_await_expr: false,
            is_terminal_expr: false,
            direct_call_callee: None,
            direct_ok_inner_call: None,
            try_await_call_callee: None,
            direct_try_method_chain: None,
            tokens,
            direct_expr: None,
            direct_if_cond: None,
        },
        Stmt::Item(_) => TopLevelStmt {
            unconditional: false,
            is_direct_try_expr: false,
            is_direct_try_await_expr: false,
            is_terminal_expr: false,
            direct_call_callee: None,
            direct_ok_inner_call: None,
            try_await_call_callee: None,
            direct_try_method_chain: None,
            tokens,
            direct_expr: None,
            direct_if_cond: None,
        },
    }
}

impl TopLevelStmt {
    /// Match a direct unconditional statement against `anchor` WITHOUT arbitrary substring
    /// matching:
    /// - Requires `self.unconditional` (rejects closures, blocks, loops, `if`/`match`, `fn` items).
    /// - If `anchor` ends with `(` or `,` (a call/return prefix such as `return Err(` or
    ///   `mutate_block_buffer(&self.block_data_buffer,`), requires a direct **prefix** match on
    ///   either the statement or its direct unwrapped `let`-initializer expression.
    /// - Otherwise requires an **exact** match against the statement or its direct unwrapped
    ///   expression (with or without trailing `;`).
    pub fn matches_unconditional_anchor(&self, anchor: &str) -> bool {
        if !self.unconditional {
            return false;
        }
        let compact_anchor = compact_rust_tokens(anchor);
        let compact_stmt = compact_rust_tokens(&self.tokens);
        let compact_expr = self.direct_expr.as_deref().map(compact_rust_tokens);
        let is_prefix_anchor = compact_anchor.ends_with('(') || compact_anchor.ends_with(',');

        if is_prefix_anchor {
            compact_stmt.starts_with(&compact_anchor)
                || compact_expr
                    .as_deref()
                    .is_some_and(|e| e.starts_with(&compact_anchor))
        } else {
            let anchor_no_semi = compact_anchor.strip_suffix(';').unwrap_or(&compact_anchor);
            compact_stmt == compact_anchor
                || compact_stmt.strip_suffix(';') == Some(anchor_no_semi)
                || compact_expr.as_deref() == Some(anchor_no_semi)
        }
    }

    /// Match a direct top-level `if <cond> { ... }` statement by its exact condition tokens.
    pub fn matches_direct_if_cond(&self, cond_exact: &str) -> bool {
        let Some(cond) = self.direct_if_cond.as_deref() else {
            return false;
        };
        compact_rust_tokens(cond) == compact_rust_tokens(cond_exact)
    }

    /// Match a direct top-level error-propagating expression statement (`<call>(...)?;`) —
    /// NEVER satisfied by `let _ = <call>(...);` discarding the `Result`!
    pub fn matches_direct_try_anchor(&self, anchor: &str) -> bool {
        self.is_direct_try_expr && self.matches_unconditional_anchor(anchor)
    }

    /// Match a direct top-level awaited & error-propagating expression statement
    /// (`<call>(...).await?;`) — rejects constructing/discarding an un-awaited future or
    /// discarding the `Result` via `let _ = ...`!
    pub fn matches_direct_try_await_anchor(&self, anchor: &str) -> bool {
        self.is_direct_try_await_expr && self.matches_unconditional_anchor(anchor)
    }

    /// Match a direct top-level `callee(...).await?;` AST node strictly (no intermediate
    /// error-recovering methods between `callee(...)` and `.await?`!).
    pub fn matches_direct_try_await_call(&self, callee_exact: &str) -> bool {
        self.try_await_call_callee.as_deref() == Some(compact_rust_tokens(callee_exact).as_str())
    }

    /// Match a direct top-level `<receiver>.<method>(...)[.<allowed_wrapper>(...)]*?;` AST node
    /// strictly (rejecting `.or_else(...)`, `.ok()`, `let _ = ...`, and when `args_exact` is
    /// `Some`, verifying every positional argument token-for-token!).
    pub fn matches_direct_try_method_call(
        &self,
        receiver_exact: &str,
        method_exact: &str,
        args_exact: Option<&[&str]>,
        allowed_wrappers: &[&str],
    ) -> bool {
        let Some((recv, methods)) = &self.direct_try_method_chain else {
            return false;
        };
        let Some((first_method, first_args)) = methods.first() else {
            return false;
        };
        if recv != &compact_rust_tokens(receiver_exact) || first_method != method_exact {
            return false;
        }
        if let Some(expected_args) = args_exact {
            if first_args.len() != expected_args.len() {
                return false;
            }
            for (actual, expected) in first_args.iter().zip(expected_args.iter()) {
                if actual != &compact_rust_tokens(expected) {
                    return false;
                }
            }
        }
        methods[1..]
            .iter()
            .all(|(m, _)| allowed_wrappers.contains(&m.as_str()))
    }

    /// Match a direct **terminal** expression (no trailing `;`, NOT `let _ = ...;`) that
    /// directly returns its value from the enclosing block, arm, or closure!
    pub fn matches_terminal_expr_anchor(&self, anchor: &str) -> bool {
        self.is_terminal_expr && self.matches_unconditional_anchor(anchor)
    }

    /// Match a direct **terminal** `callee(...)` call expression with ZERO trailing method calls
    /// (rejecting `callee(...).or(Ok(()))`, `callee(...).map(...)`, `let _ = ...`, or `;`!).
    pub fn matches_terminal_direct_call(&self, callee_exact: &str) -> bool {
        self.is_terminal_expr
            && self.unconditional
            && self.direct_call_callee.as_deref()
                == Some(compact_rust_tokens(callee_exact).as_str())
    }

    /// Match a direct **terminal** `Ok(inner_callee(...))` expression with ZERO trailing method
    /// calls on either `Ok(...)` or `inner_callee(...)`, and when `args_exact` is `Some`, verifying
    /// every positional AST argument (immune to trailing-comma formatting!).
    pub fn matches_terminal_ok_call(
        &self,
        inner_callee_exact: &str,
        args_exact: Option<&[&str]>,
    ) -> bool {
        if !(self.is_terminal_expr && self.unconditional) {
            return false;
        }
        let Some((callee, args)) = &self.direct_ok_inner_call else {
            return false;
        };
        if callee != &compact_rust_tokens(inner_callee_exact) {
            return false;
        }
        if let Some(expected) = args_exact {
            if args.len() != expected.len() {
                return false;
            }
            for (actual, exp) in args.iter().zip(expected.iter()) {
                if actual != &compact_rust_tokens(exp) {
                    return false;
                }
            }
        }
        true
    }
}

fn block_top_level_stmts(block: &Block) -> Vec<TopLevelStmt> {
    block.stmts.iter().map(build_top_level_stmt).collect()
}

fn expr_top_level_stmts(expr: &Expr) -> Vec<TopLevelStmt> {
    match peel_transparent_parens(expr) {
        Expr::Block(eb) => block_top_level_stmts(&eb.block),
        other => vec![build_top_level_stmt(&Stmt::Expr(other.clone(), None))],
    }
}

/// Find the **unique** direct top-level `if <cond> { ... }` statement inside `block`
/// (NEVER recursing into nested `if` bodies, `match` arms, blocks, or closures!).
fn find_unique_direct_if_in_block(
    block: &Block,
    impl_type: Option<&str>,
    fn_name: &str,
    cond_exact: &str,
) -> Result<Block, String> {
    let needle = compact_rust_tokens(cond_exact);
    let mut matches = Vec::new();
    for stmt in &block.stmts {
        if let Stmt::Expr(expr, _) = stmt
            && let Expr::If(ei) = peel_transparent_parens(expr)
        {
            let cond_compact = compact_rust_tokens(&ei.cond.to_token_stream().to_string());
            if cond_compact == needle {
                matches.push(ei.then_branch.clone());
            }
        }
    }
    match matches.len() {
        0 => Err(format!(
            "no direct top-level `if` branch with condition `{cond_exact}` found in ({impl_type:?}, `{fn_name}`)"
        )),
        1 => Ok(matches.remove(0)),
        n => Err(format!(
            "ambiguous direct top-level `if` branch ({n} matches) for condition `{cond_exact}` in ({impl_type:?}, `{fn_name}`)"
        )),
    }
}

fn find_unique_if_then_block(
    start_block: &Block,
    impl_type: Option<&str>,
    fn_name: &str,
    cond_path: &[&str],
) -> Result<Block, String> {
    if cond_path.is_empty() {
        return Err("cond_path must contain at least one condition".to_string());
    }
    let mut current_block = start_block.clone();
    for &cond_exact in cond_path {
        current_block =
            find_unique_direct_if_in_block(&current_block, impl_type, fn_name, cond_exact)?;
    }
    Ok(current_block)
}

/// Walk a nested path of direct top-level `if <cond> { ... }` statements inside
/// `(impl_type, fn_name)` where each condition matches **uniquely** as a direct top-level
/// statement of the previous `if`'s `then_branch`, returning ONLY the innermost `then_branch`.
pub fn extract_unique_if_then_tokens(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    cond_path: &[&str],
) -> Result<String, String> {
    let fn_block = extract_unique_fn_block(src, impl_type, fn_name)?;
    let block = find_unique_if_then_block(&fn_block, impl_type, fn_name, cond_path)?;
    Ok(block.to_token_stream().to_string())
}

/// Same as `extract_unique_if_then_tokens`, returning the direct top-level statements
/// of the innermost `then_branch`.
pub fn extract_unique_if_then_stmts(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    cond_path: &[&str],
) -> Result<Vec<TopLevelStmt>, String> {
    let fn_block = extract_unique_fn_block(src, impl_type, fn_name)?;
    let block = find_unique_if_then_block(&fn_block, impl_type, fn_name, cond_path)?;
    Ok(block_top_level_stmts(&block))
}

/// Peel ONLY transparent wrappers (`(...)`, `?`, `.await`, `.map_err(...)`) from a
/// direct top-level statement expression to reach a direct `Expr::Match` — NEVER
/// descending into closures, `fn` items, `if`/`else`, blocks, or arbitrary calls!
fn peel_direct_match_expr(mut expr: &Expr) -> Option<&syn::ExprMatch> {
    loop {
        match peel_transparent_parens(expr) {
            Expr::Try(t) => expr = &t.expr,
            Expr::Await(a) => expr = &a.base,
            Expr::MethodCall(mc) if mc.method == "map_err" => expr = &mc.receiver,
            Expr::Match(em) => return Some(em),
            _ => return None,
        }
    }
}

/// One arm of a direct top-level `match <scrutinee> { ... }` AST node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchArmInfo {
    pub pat_compact: String,
    pub guard_compact: Option<String>,
    pub stmts: Vec<TopLevelStmt>,
}

fn find_unique_match_in_block<'a>(
    block: &'a Block,
    impl_type: Option<&str>,
    fn_name: &str,
    scrutinee_exact: &str,
) -> Result<&'a syn::ExprMatch, String> {
    let target = compact_rust_tokens(scrutinee_exact);
    let mut matches = Vec::new();
    for stmt in &block.stmts {
        let direct_expr = match stmt {
            Stmt::Expr(e, _) => Some(e),
            Stmt::Local(local) => local
                .init
                .as_ref()
                .filter(|init| init.diverge.is_none())
                .map(|init| &*init.expr),
            Stmt::Item(_) | Stmt::Macro(_) => None,
        };
        if let Some(expr) = direct_expr
            && let Some(em) = peel_direct_match_expr(expr)
        {
            let scrutinee = compact_rust_tokens(&em.expr.to_token_stream().to_string());
            if scrutinee == target {
                matches.push(em);
            }
        }
    }
    match matches.len() {
        0 => Err(format!(
            "no direct top-level `match {scrutinee_exact}` found in ({impl_type:?}, `{fn_name}`)"
        )),
        1 => Ok(matches.remove(0)),
        n => Err(format!(
            "ambiguous direct top-level `match {scrutinee_exact}` ({n} matches) in ({impl_type:?}, `{fn_name}`)"
        )),
    }
}

/// Locate the **terminal** (returned!) `match <scrutinee_exact> { ... }` AST node of
/// `(impl_type, fn_name)` — MUST be the last statement as `Stmt::Expr(_, None)` (NEVER
/// `;`-terminated and NEVER `let _ = match ...;`!), peeling ONLY `allowed_trailing_methods`
/// (e.g., `&["map_err"]` or `&[]`) — and return ALL its arms in source order!
pub fn extract_unique_terminal_match_by_scrutinee(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    scrutinee_exact: &str,
    allowed_trailing_methods: &[&str],
) -> Result<Vec<MatchArmInfo>, String> {
    let block = extract_unique_fn_block(src, impl_type, fn_name)?;
    let Some(Stmt::Expr(last_expr, None)) = block.stmts.last() else {
        return Err(format!(
            "last statement of ({impl_type:?}, `{fn_name}`) is not a terminal expression (expected returned `match {scrutinee_exact}`)"
        ));
    };
    let mut cur = peel_transparent_parens(last_expr);
    while let Expr::MethodCall(mc) = cur {
        let method = mc.method.to_string();
        if !allowed_trailing_methods.contains(&method.as_str()) {
            return Err(format!(
                "disallowed trailing method `.{method}` on terminal match in ({impl_type:?}, `{fn_name}`)"
            ));
        }
        cur = peel_transparent_parens(&mc.receiver);
    }
    let Expr::Match(em) = cur else {
        return Err(format!(
            "terminal expression of ({impl_type:?}, `{fn_name}`) is not `match {scrutinee_exact}`"
        ));
    };
    let scrutinee = compact_rust_tokens(&em.expr.to_token_stream().to_string());
    if scrutinee != compact_rust_tokens(scrutinee_exact) {
        return Err(format!(
            "terminal match in ({impl_type:?}, `{fn_name}`) scrutinizes `{scrutinee}`, expected `{scrutinee_exact}`"
        ));
    }
    Ok(em
        .arms
        .iter()
        .map(|arm| MatchArmInfo {
            pat_compact: compact_rust_tokens(&arm.pat.to_token_stream().to_string()),
            guard_compact: arm
                .guard
                .as_ref()
                .map(|(_, g)| compact_rust_tokens(&g.to_token_stream().to_string())),
            stmts: expr_top_level_stmts(&arm.body),
        })
        .collect())
}

/// Locate the **unique** direct top-level `match <scrutinee_exact> { ... }` AST node
/// inside `(impl_type, fn_name)` and return ALL its arms in source order (binding both
/// the scrutinee AND the complete arm list to that single `match` expression!).
pub fn extract_unique_match_by_scrutinee(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    scrutinee_exact: &str,
) -> Result<Vec<MatchArmInfo>, String> {
    let block = extract_unique_fn_block(src, impl_type, fn_name)?;
    let em = find_unique_match_in_block(&block, impl_type, fn_name, scrutinee_exact)?;
    Ok(em
        .arms
        .iter()
        .map(|arm| MatchArmInfo {
            pat_compact: compact_rust_tokens(&arm.pat.to_token_stream().to_string()),
            guard_compact: arm
                .guard
                .as_ref()
                .map(|(_, g)| compact_rust_tokens(&g.to_token_stream().to_string())),
            stmts: expr_top_level_stmts(&arm.body),
        })
        .collect())
}

/// Locate the **unique** arm `(pat_exact, guard_exact)` belonging to the **unique**
/// direct top-level `match <scrutinee_exact>` of `(impl_type, fn_name)`.
fn find_unique_match_arm_expr(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    scrutinee_exact: &str,
    pat_exact: &str,
    guard_exact: Option<&str>,
) -> Result<Expr, String> {
    let block = extract_unique_fn_block(src, impl_type, fn_name)?;
    let em = find_unique_match_in_block(&block, impl_type, fn_name, scrutinee_exact)?;
    let pat_target = compact_rust_tokens(pat_exact);
    let guard_target = guard_exact.map(compact_rust_tokens);
    let mut matches = Vec::new();
    for arm in &em.arms {
        let pat_compact = compact_rust_tokens(&arm.pat.to_token_stream().to_string());
        let guard_compact = arm
            .guard
            .as_ref()
            .map(|(_, g)| compact_rust_tokens(&g.to_token_stream().to_string()));
        if pat_compact == pat_target && guard_compact == guard_target {
            matches.push((*arm.body).clone());
        }
    }
    match matches.len() {
        0 => Err(format!(
            "no arm `{pat_exact}` (guard={guard_exact:?}) in `match {scrutinee_exact}` of ({impl_type:?}, `{fn_name}`)"
        )),
        1 => Ok(matches.remove(0)),
        n => Err(format!(
            "ambiguous arm ({n} matches) for `{pat_exact}` (guard={guard_exact:?}) in `match {scrutinee_exact}` of ({impl_type:?}, `{fn_name}`)"
        )),
    }
}

/// Locate the **unique** `match` arm inside `(impl_type, fn_name)` for `scrutinee_exact`
/// and return its direct top-level statements (cannot match code moved inside conditional `if`/`else`!).
pub fn extract_unique_match_arm_stmts(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    scrutinee_exact: &str,
    pat_exact: &str,
    guard_exact: Option<&str>,
) -> Result<Vec<TopLevelStmt>, String> {
    let expr = find_unique_match_arm_expr(
        src,
        impl_type,
        fn_name,
        scrutinee_exact,
        pat_exact,
        guard_exact,
    )?;
    Ok(expr_top_level_stmts(&expr))
}

fn extract_direct_call(stmt: &Stmt) -> Option<&ExprCall> {
    let mut expr = match stmt {
        Stmt::Expr(e, _) => e,
        Stmt::Local(local) => {
            let init = local.init.as_ref()?;
            if init.diverge.is_some() {
                return None;
            }
            &init.expr
        }
        Stmt::Item(_) | Stmt::Macro(_) => return None,
    };
    loop {
        match peel_transparent_parens(expr) {
            Expr::Try(t) => expr = &t.expr,
            Expr::Await(a) => expr = &a.base,
            Expr::Call(call) => return Some(call),
            _ => return None,
        }
    }
}

/// Locate the **unique** direct unconditional top-level call to `callee_name(...)` inside
/// the innermost direct `if` branch (`cond_path`), and return its unique closure argument's
/// direct top-level statements (rejecting calls hidden inside inner `if`s, blocks, or
/// deferred closures!).
pub fn extract_unique_closure_stmts_in_if(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    cond_path: &[&str],
    callee_name: &str,
) -> Result<Vec<TopLevelStmt>, String> {
    let fn_block = extract_unique_fn_block(src, impl_type, fn_name)?;
    let branch = find_unique_if_then_block(&fn_block, impl_type, fn_name, cond_path)?;
    let suffix = format!("::{callee_name}");
    let mut closures = Vec::new();
    for stmt in &branch.stmts {
        if let Some(call) = extract_direct_call(stmt) {
            let func_compact = compact_rust_tokens(&call.func.to_token_stream().to_string());
            if func_compact == callee_name || func_compact.ends_with(&suffix) {
                for arg in &call.args {
                    if let Expr::Closure(cl) = peel_transparent_parens(arg) {
                        closures.push(cl.clone());
                    }
                }
            }
        }
    }
    match closures.len() {
        0 => Err(format!(
            "no direct unconditional call `{callee_name}(|...|)` found inside ({impl_type:?}, `{fn_name}`)"
        )),
        1 => Ok(expr_top_level_stmts(&closures.remove(0).body)),
        n => Err(format!(
            "ambiguous direct closure ({n} matches) in call `{callee_name}(...)` inside ({impl_type:?}, `{fn_name}`)"
        )),
    }
}

/// Locate the **unique** direct top-level error-propagating call (`<scope_callee>(|...|)?;`)
/// inside `(impl_type, fn_name)` — MUST be a `Stmt::Expr` wrapped in `Expr::Try` (`?`),
/// NEVER a discarded `let _ = ...` or nested inside `if`/`match`/closures! Then require its
/// direct scope closure's terminal expression to be the exact panic-resuming & error-propagating
/// chain `.{spawn_method}(..., || { ... })[.map_err(...)]?.join().unwrap_or_else(|p| std::panic::resume_unwind(p))`
/// and return the spawned closure's direct top-level statements!
pub fn extract_unique_fn_scoped_spawn_stmts(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    scope_callee: &str,
    spawn_method: &str,
) -> Result<Vec<TopLevelStmt>, String> {
    let fn_block = extract_unique_fn_block(src, impl_type, fn_name)?;
    let scope_compact = compact_rust_tokens(scope_callee);
    let mut scope_closures = Vec::new();
    for stmt in &fn_block.stmts {
        // Strictly require an error-propagating expression statement (`scope(...)?;`),
        // rejecting `let _ = scope(...);` or non-`?` discarding statements!
        let Stmt::Expr(stmt_expr, _) = stmt else {
            continue;
        };
        let Expr::Try(try_expr) = peel_transparent_parens(stmt_expr) else {
            continue;
        };
        let mut inner = &*try_expr.expr;
        while let Expr::Await(a) = peel_transparent_parens(inner) {
            inner = &a.base;
        }
        if let Expr::Call(call) = peel_transparent_parens(inner) {
            let func_compact = compact_rust_tokens(&call.func.to_token_stream().to_string());
            if func_compact == scope_compact {
                for arg in &call.args {
                    if let Expr::Closure(cl) = peel_transparent_parens(arg) {
                        scope_closures.push(cl.clone());
                    }
                }
            }
        }
    }
    let scope_closure = match scope_closures.len() {
        0 => {
            return Err(format!(
                "no direct top-level error-propagating `{scope_callee}(|...|)?;` found in ({impl_type:?}, `{fn_name}`)"
            ));
        }
        1 => scope_closures.remove(0),
        n => {
            return Err(format!(
                "ambiguous direct top-level `{scope_callee}(|...|)?;` ({n} matches) in ({impl_type:?}, `{fn_name}`)"
            ));
        }
    };

    let scope_stmts: Vec<Stmt> = match peel_transparent_parens(&scope_closure.body) {
        Expr::Block(eb) => eb.block.stmts.clone(),
        other => vec![Stmt::Expr(other.clone(), None)],
    };

    if scope_stmts.len() != 1 {
        return Err(format!(
            "`{scope_callee}` closure in ({impl_type:?}, `{fn_name}`) must contain exactly 1 statement (the terminal scoped spawn chain), found {}",
            scope_stmts.len()
        ));
    }
    let Some(Stmt::Expr(last_expr, None)) = scope_stmts.last() else {
        return Err(format!(
            "last statement of `{scope_callee}` closure in ({impl_type:?}, `{fn_name}`) is not a terminal expression"
        ));
    };
    // Strictly require the exact panic-resuming & error-propagating scoped-thread chain:
    //   Builder::...spawn_scoped(scope, move || { ... })[.map_err(...)]?.join().unwrap_or_else(|p| std::panic::resume_unwind(p))
    // Rejecting `.ok()`, `.unwrap_or_else(|_| Ok(()))`, reordered/swallowed chains, or `;`!
    let Expr::MethodCall(unwrap_mc) = peel_transparent_parens(last_expr) else {
        return Err(format!(
            "terminal expression of `{scope_callee}` in ({impl_type:?}, `{fn_name}`) must end with `.unwrap_or_else(|p| std::panic::resume_unwind(p))`"
        ));
    };
    if unwrap_mc.method != "unwrap_or_else" || unwrap_mc.args.len() != 1 {
        return Err(format!(
            "expected terminal `.unwrap_or_else(|p| std::panic::resume_unwind(p))` inside `{scope_callee}` of ({impl_type:?}, `{fn_name}`), found `.{}`",
            unwrap_mc.method
        ));
    }
    let Expr::Closure(panic_cl) = peel_transparent_parens(&unwrap_mc.args[0]) else {
        return Err(format!(
            "`.unwrap_or_else` argument inside `{scope_callee}` of ({impl_type:?}, `{fn_name}`) must be a closure resuming unwind"
        ));
    };
    if panic_cl.inputs.len() != 1 {
        return Err(format!(
            "`.unwrap_or_else` closure inside `{scope_callee}` of ({impl_type:?}, `{fn_name}`) must take exactly 1 panic payload parameter"
        ));
    }
    let raw_pat = match &panic_cl.inputs[0] {
        syn::Pat::Type(pt) => &*pt.pat,
        other => other,
    };
    let syn::Pat::Ident(pat_ident) = raw_pat else {
        return Err(format!(
            "`.unwrap_or_else` closure parameter inside `{scope_callee}` of ({impl_type:?}, `{fn_name}`) must be a `syn::Pat::Ident` binding the panic payload"
        ));
    };
    if pat_ident.subpat.is_some() {
        return Err(format!(
            "`.unwrap_or_else` closure parameter `{}` inside `{scope_callee}` of ({impl_type:?}, `{fn_name}`) must be a plain identifier binding",
            pat_ident.ident
        ));
    }
    let payload_ident = pat_ident.ident.to_string();
    if payload_ident == "_" {
        return Err(format!(
            "`.unwrap_or_else` closure parameter `_` inside `{scope_callee}` of ({impl_type:?}, `{fn_name}`) must bind the panic payload"
        ));
    }
    let panic_body_stmts = expr_top_level_stmts(&panic_cl.body);
    let expected_resume = format!("std::panic::resume_unwind({payload_ident})");
    if !(panic_body_stmts.len() == 1
        && panic_body_stmts[0].matches_terminal_expr_anchor(&expected_resume))
    {
        return Err(format!(
            "`.unwrap_or_else` closure inside `{scope_callee}` of ({impl_type:?}, `{fn_name}`) must return `{expected_resume}` (never swallow panics!)"
        ));
    }
    let Expr::MethodCall(join_mc) = peel_transparent_parens(&unwrap_mc.receiver) else {
        return Err(format!(
            "expected `.join()` directly before `.unwrap_or_else(...)` inside `{scope_callee}` of ({impl_type:?}, `{fn_name}`)"
        ));
    };
    if join_mc.method != "join" || !join_mc.args.is_empty() {
        return Err(format!(
            "expected `.join()` directly before `.unwrap_or_else(...)` inside `{scope_callee}` of ({impl_type:?}, `{fn_name}`)"
        ));
    }
    let Expr::Try(spawn_try) = peel_transparent_parens(&join_mc.receiver) else {
        return Err(format!(
            "expected `?` propagating spawn error directly before `.join()` inside `{scope_callee}` of ({impl_type:?}, `{fn_name}`)"
        ));
    };
    let mut spawn_cur = peel_transparent_parens(&spawn_try.expr);
    if let Expr::MethodCall(mc) = spawn_cur
        && mc.method == "map_err"
    {
        spawn_cur = peel_transparent_parens(&mc.receiver);
    }
    let Expr::MethodCall(spawn_mc) = spawn_cur else {
        return Err(format!(
            "expected `.{spawn_method}(..., || {{ ... }})` directly inside `?` of `{scope_callee}` in ({impl_type:?}, `{fn_name}`)"
        ));
    };
    if spawn_mc.method != spawn_method {
        return Err(format!(
            "expected `.{spawn_method}(...)` inside `?` of `{scope_callee}` in ({impl_type:?}, `{fn_name}`), found `.{}`",
            spawn_mc.method
        ));
    }
    let mut spawn_closures = Vec::new();
    for arg in &spawn_mc.args {
        if let Expr::Closure(cl) = peel_transparent_parens(arg) {
            spawn_closures.push(cl.clone());
        }
    }
    match spawn_closures.len() {
        0 => Err(format!(
            "no closure argument passed to `.{spawn_method}` inside `{scope_callee}` of ({impl_type:?}, `{fn_name}`)"
        )),
        1 => Ok(expr_top_level_stmts(&spawn_closures.remove(0).body)),
        n => Err(format!(
            "ambiguous `.{spawn_method}` closures ({n} matches) inside direct `{scope_callee}` of ({impl_type:?}, `{fn_name}`)"
        )),
    }
}

fn find_unique_spawn_loop_match_arm_expr(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    scrutinee_exact: &str,
    pat_exact: &str,
) -> Result<Expr, String> {
    let fn_block = extract_unique_fn_block(src, impl_type, fn_name)?;
    let scrut_target = compact_rust_tokens(scrutinee_exact);
    let pat_target = compact_rust_tokens(pat_exact);
    let mut found_arms = Vec::new();

    for stmt in &fn_block.stmts {
        let direct_expr = match stmt {
            Stmt::Expr(e, _) => e,
            Stmt::Local(local) => {
                let Some(init) = local.init.as_ref().filter(|i| i.diverge.is_none()) else {
                    continue;
                };
                &init.expr
            }
            Stmt::Item(_) | Stmt::Macro(_) => continue,
        };
        // Accept direct `std::thread::spawn(move || ...)` OR `<vec>.push(std::thread::spawn(move || ...))`
        let spawn_call = match peel_transparent_parens(direct_expr) {
            Expr::Call(call) => Some(call),
            Expr::MethodCall(mc) if mc.method == "push" && mc.args.len() == 1 => {
                match peel_transparent_parens(&mc.args[0]) {
                    Expr::Call(call) => Some(call),
                    _ => None,
                }
            }
            _ => None,
        };
        let Some(call) = spawn_call else {
            continue;
        };
        let callee = compact_rust_tokens(&call.func.to_token_stream().to_string());
        if callee != "std::thread::spawn" && !callee.ends_with("::spawn") {
            continue;
        }
        for arg in &call.args {
            let Expr::Closure(cl) = peel_transparent_parens(arg) else {
                continue;
            };
            let Expr::Block(eb) = peel_transparent_parens(&cl.body) else {
                continue;
            };
            for inner_stmt in &eb.block.stmts {
                let Stmt::Expr(loop_expr, _) = inner_stmt else {
                    continue;
                };
                let Expr::Loop(el) = peel_transparent_parens(loop_expr) else {
                    continue;
                };
                for loop_stmt in &el.body.stmts {
                    let Stmt::Expr(match_expr, _) = loop_stmt else {
                        continue;
                    };
                    let Some(em) = peel_direct_match_expr(match_expr) else {
                        continue;
                    };
                    if compact_rust_tokens(&em.expr.to_token_stream().to_string()) != scrut_target {
                        continue;
                    }
                    for arm in &em.arms {
                        if compact_rust_tokens(&arm.pat.to_token_stream().to_string()) == pat_target
                            && arm.guard.is_none()
                        {
                            found_arms.push((*arm.body).clone());
                        }
                    }
                }
            }
        }
    }

    match found_arms.len() {
        0 => Err(format!(
            "no direct spawn->loop->match `{scrutinee_exact}` arm `{pat_exact}` found in ({impl_type:?}, `{fn_name}`)"
        )),
        1 => Ok(found_arms.remove(0)),
        n => Err(format!(
            "ambiguous ({n}) spawn->loop->match `{scrutinee_exact}` arm `{pat_exact}` in ({impl_type:?}, `{fn_name}`)"
        )),
    }
}

/// Locate the **unique** direct top-level `std::thread::spawn(move || { ... loop { match <scrutinee> { <pat> => { ... } } } })`
/// (including `background_threads.push(std::thread::spawn(...))`) inside `(impl_type, fn_name)`,
/// returning the match arm's direct top-level statements AND any chained `.and_then(|_| { ... })`
/// closure bodies of a named local (`local_chain_ident`, e.g., `"flushed"`).
pub fn extract_unique_spawn_loop_match_arm_with_chain(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    scrutinee_exact: &str,
    pat_exact: &str,
    local_chain_ident: Option<&str>,
) -> Result<(Vec<TopLevelStmt>, Vec<Vec<TopLevelStmt>>), String> {
    let arm_expr =
        find_unique_spawn_loop_match_arm_expr(src, impl_type, fn_name, scrutinee_exact, pat_exact)?;

    let arm_stmts = expr_top_level_stmts(&arm_expr);
    let mut chain_closures = Vec::new();
    if let Some(ident) = local_chain_ident
        && let Expr::Block(eb) = peel_transparent_parens(&arm_expr)
    {
        const ALLOWED_RESULT_CHAIN_METHODS: &[&str] = &["and_then", "inspect_err", "map_err"];
        let mut found_local = 0usize;
        let mut local_idx = None;
        for (idx, stmt) in eb.block.stmts.iter().enumerate() {
            if let Stmt::Local(local) = stmt
                && pat_binds_ident(&local.pat, ident)
            {
                let Some(init) = local.init.as_ref().filter(|i| i.diverge.is_none()) else {
                    return Err(format!(
                        "`let {ident}` in arm `{pat_exact}` of ({impl_type:?}, `{fn_name}`) must have a non-diverging initializer"
                    ));
                };
                found_local += 1;
                local_idx = Some(idx);
                let mut cur = &*init.expr;
                let mut rev = Vec::new();
                while let Expr::MethodCall(mc) = peel_transparent_parens(cur) {
                    let method_name = mc.method.to_string();
                    if !ALLOWED_RESULT_CHAIN_METHODS.contains(&method_name.as_str()) {
                        return Err(format!(
                            "disallowed error-recovering/non-propagating method `.{method_name}` in `let {ident} = ...` chain of ({impl_type:?}, `{fn_name}`)"
                        ));
                    }
                    if method_name == "and_then" {
                        if mc.args.len() != 1 {
                            return Err(format!(
                                "`.and_then` in `let {ident} = ...` of ({impl_type:?}, `{fn_name}`) must take exactly 1 closure argument"
                            ));
                        }
                        let Expr::Closure(cl) = peel_transparent_parens(&mc.args[0]) else {
                            return Err(format!(
                                "`.and_then` argument in `let {ident} = ...` of ({impl_type:?}, `{fn_name}`) must be a direct closure (non-closure arguments are rejected!)"
                            ));
                        };
                        rev.push(expr_top_level_stmts(&cl.body));
                    }
                    cur = &mc.receiver;
                }
                if !matches!(peel_transparent_parens(cur), Expr::Call(_)) {
                    return Err(format!(
                        "`let {ident} = ...` chain root is not a direct function call in ({impl_type:?}, `{fn_name}`)"
                    ));
                }
                rev.reverse();
                chain_closures = rev;
            }
        }
        if found_local != 1 {
            return Err(format!(
                "expected unique `let {ident} = ...` binding in arm `{pat_exact}` of ({impl_type:?}, `{fn_name}`), found {found_local}"
            ));
        }
        if let Some(idx) = local_idx {
            for tail_stmt in &eb.block.stmts[idx + 1..] {
                if stmt_assigns_or_mut_borrows_ident(tail_stmt, ident, false) {
                    return Err(format!(
                        "`{ident}` was mutated or mutably borrowed after `let {ident} = ...` in arm `{pat_exact}` of ({impl_type:?}, `{fn_name}`)"
                    ));
                }
            }
        }
    }
    Ok((arm_stmts, chain_closures))
}

/// Locate the **unique** direct `if <if_cond_exact> { ... } else if <else_if_cond_exact> { ... }`
/// statement inside the unique `spawn -> loop -> match <scrutinee_exact>` arm `<pat_exact>`, and
/// return `(then_stmts, else_if_then_stmts)`!
#[allow(clippy::too_many_arguments)]
pub fn extract_unique_spawn_loop_arm_if_else_stmts(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    scrutinee_exact: &str,
    pat_exact: &str,
    if_cond_exact: &str,
    else_if_cond_exact: &str,
) -> Result<(Vec<TopLevelStmt>, Vec<TopLevelStmt>), String> {
    let arm_expr =
        find_unique_spawn_loop_match_arm_expr(src, impl_type, fn_name, scrutinee_exact, pat_exact)?;
    let if_target = compact_rust_tokens(if_cond_exact);
    let else_if_target = compact_rust_tokens(else_if_cond_exact);
    let Expr::Block(eb) = peel_transparent_parens(&arm_expr) else {
        return Err(format!(
            "arm `{pat_exact}` in ({impl_type:?}, `{fn_name}`) is not a block expression"
        ));
    };
    let mut matches = Vec::new();
    for stmt in &eb.block.stmts {
        let Stmt::Expr(e, _) = stmt else {
            continue;
        };
        if let Expr::If(ei) = peel_transparent_parens(e)
            && compact_rust_tokens(&ei.cond.to_token_stream().to_string()) == if_target
            && let Some((_, else_expr)) = &ei.else_branch
            && let Expr::If(else_if) = peel_transparent_parens(else_expr)
            && compact_rust_tokens(&else_if.cond.to_token_stream().to_string()) == else_if_target
        {
            matches.push((
                block_top_level_stmts(&ei.then_branch),
                block_top_level_stmts(&else_if.then_branch),
            ));
        }
    }
    match matches.len() {
        0 => Err(format!(
            "no direct `if {if_cond_exact} {{ ... }} else if {else_if_cond_exact} {{ ... }}` found in arm `{pat_exact}` of ({impl_type:?}, `{fn_name}`)"
        )),
        1 => Ok(matches.remove(0)),
        n => Err(format!(
            "ambiguous ({n}) `if {if_cond_exact} ... else if {else_if_cond_exact}` in arm `{pat_exact}` of ({impl_type:?}, `{fn_name}`)"
        )),
    }
}

fn norm_ident(s: &str) -> &str {
    s.strip_prefix("r#").unwrap_or(s)
}

fn expr_is_ident(expr: &Expr, ident: &str) -> bool {
    let target = norm_ident(ident);
    match peel_transparent_parens(expr) {
        Expr::Path(ep) if ep.qself.is_none() && ep.path.segments.len() == 1 => {
            norm_ident(&ep.path.segments[0].ident.to_string()) == target
        }
        _ => false,
    }
}

/// Fail-closed pattern identifier binding check (normalizes `r#ident`, returns `true` on any
/// unknown/macro pattern so an attacker cannot hide a binding inside an unhandled `syn::Pat`).
fn pat_binds_ident(pat: &syn::Pat, ident: &str) -> bool {
    let target = norm_ident(ident);
    match pat {
        syn::Pat::Ident(pi) => {
            norm_ident(&pi.ident.to_string()) == target
                || pi
                    .subpat
                    .as_ref()
                    .is_some_and(|(_, sub)| pat_binds_ident(sub, target))
        }
        syn::Pat::Tuple(pt) => pt.elems.iter().any(|p| pat_binds_ident(p, target)),
        syn::Pat::TupleStruct(pts) => pts.elems.iter().any(|p| pat_binds_ident(p, target)),
        syn::Pat::Struct(ps) => ps.fields.iter().any(|f| pat_binds_ident(&f.pat, target)),
        syn::Pat::Slice(ps) => ps.elems.iter().any(|p| pat_binds_ident(p, target)),
        syn::Pat::Or(po) => po.cases.iter().any(|p| pat_binds_ident(p, target)),
        syn::Pat::Reference(pr) => pat_binds_ident(&pr.pat, target),
        syn::Pat::Type(pt) => pat_binds_ident(&pt.pat, target),
        syn::Pat::Paren(pp) => pat_binds_ident(&pp.pat, target),
        syn::Pat::Wild(_) | syn::Pat::Rest(_) | syn::Pat::Lit(_) | syn::Pat::Range(_) => false,
        syn::Pat::Path(_) | syn::Pat::Const(_) => false,
        // Fail closed on unhandled / macro / verbatim patterns!
        _ => true,
    }
}

/// Fail-closed expression traversal: returns `true` if `expr` assigns to `ident`, takes `&mut ident`,
/// contains an early `return` (when `forbid_return` is true), OR encounters an unhandled AST variant.
fn expr_assigns_or_mut_borrows_ident(expr: &Expr, ident: &str, forbid_return: bool) -> bool {
    match peel_transparent_parens(expr) {
        Expr::Lit(_) | Expr::Path(_) | Expr::Continue(_) => false,
        Expr::Break(eb) => eb
            .expr
            .as_ref()
            .is_some_and(|e| expr_assigns_or_mut_borrows_ident(e, ident, forbid_return)),
        Expr::Assign(a) => {
            expr_is_ident(&a.left, ident)
                || expr_assigns_or_mut_borrows_ident(&a.left, ident, forbid_return)
                || expr_assigns_or_mut_borrows_ident(&a.right, ident, forbid_return)
        }
        Expr::Reference(r) => {
            (r.mutability.is_some() && expr_is_ident(&r.expr, ident))
                || expr_assigns_or_mut_borrows_ident(&r.expr, ident, forbid_return)
        }
        Expr::Block(eb) => eb
            .block
            .stmts
            .iter()
            .any(|s| stmt_assigns_or_mut_borrows_ident(s, ident, forbid_return)),
        Expr::If(ei) => {
            expr_assigns_or_mut_borrows_ident(&ei.cond, ident, forbid_return)
                || ei
                    .then_branch
                    .stmts
                    .iter()
                    .any(|s| stmt_assigns_or_mut_borrows_ident(s, ident, forbid_return))
                || ei.else_branch.as_ref().is_some_and(|(_, e)| {
                    expr_assigns_or_mut_borrows_ident(e, ident, forbid_return)
                })
        }
        Expr::Match(em) => {
            expr_assigns_or_mut_borrows_ident(&em.expr, ident, forbid_return)
                || em.arms.iter().any(|arm| {
                    arm.guard.as_ref().is_some_and(|(_, g)| {
                        expr_assigns_or_mut_borrows_ident(g, ident, forbid_return)
                    }) || expr_assigns_or_mut_borrows_ident(&arm.body, ident, forbid_return)
                })
        }
        Expr::Call(ec) => {
            expr_assigns_or_mut_borrows_ident(&ec.func, ident, forbid_return)
                || ec
                    .args
                    .iter()
                    .any(|a| expr_assigns_or_mut_borrows_ident(a, ident, forbid_return))
        }
        Expr::MethodCall(mc) => {
            expr_assigns_or_mut_borrows_ident(&mc.receiver, ident, forbid_return)
                || mc
                    .args
                    .iter()
                    .any(|a| expr_assigns_or_mut_borrows_ident(a, ident, forbid_return))
        }
        Expr::Tuple(et) => et
            .elems
            .iter()
            .any(|e| expr_assigns_or_mut_borrows_ident(e, ident, forbid_return)),
        Expr::Array(ea) => ea
            .elems
            .iter()
            .any(|e| expr_assigns_or_mut_borrows_ident(e, ident, forbid_return)),
        Expr::Repeat(er) => {
            expr_assigns_or_mut_borrows_ident(&er.expr, ident, forbid_return)
                || expr_assigns_or_mut_borrows_ident(&er.len, ident, forbid_return)
        }
        Expr::Struct(es) => {
            es.fields
                .iter()
                .any(|f| expr_assigns_or_mut_borrows_ident(&f.expr, ident, forbid_return))
                || es
                    .rest
                    .as_ref()
                    .is_some_and(|r| expr_assigns_or_mut_borrows_ident(r, ident, forbid_return))
        }
        Expr::Field(ef) => expr_assigns_or_mut_borrows_ident(&ef.base, ident, forbid_return),
        Expr::Index(ei) => {
            expr_assigns_or_mut_borrows_ident(&ei.expr, ident, forbid_return)
                || expr_assigns_or_mut_borrows_ident(&ei.index, ident, forbid_return)
        }
        Expr::Cast(ec) => expr_assigns_or_mut_borrows_ident(&ec.expr, ident, forbid_return),
        Expr::Range(er) => {
            er.start
                .as_ref()
                .is_some_and(|e| expr_assigns_or_mut_borrows_ident(e, ident, forbid_return))
                || er
                    .end
                    .as_ref()
                    .is_some_and(|e| expr_assigns_or_mut_borrows_ident(e, ident, forbid_return))
        }
        // Returns inside closures only return from the closure, not the enclosing function!
        Expr::Closure(cl) => expr_assigns_or_mut_borrows_ident(&cl.body, ident, false),
        Expr::Loop(el) => el
            .body
            .stmts
            .iter()
            .any(|s| stmt_assigns_or_mut_borrows_ident(s, ident, forbid_return)),
        Expr::While(ew) => {
            expr_assigns_or_mut_borrows_ident(&ew.cond, ident, forbid_return)
                || ew
                    .body
                    .stmts
                    .iter()
                    .any(|s| stmt_assigns_or_mut_borrows_ident(s, ident, forbid_return))
        }
        Expr::ForLoop(ef) => {
            expr_assigns_or_mut_borrows_ident(&ef.expr, ident, forbid_return)
                || ef
                    .body
                    .stmts
                    .iter()
                    .any(|s| stmt_assigns_or_mut_borrows_ident(s, ident, forbid_return))
        }
        Expr::Try(et) => expr_assigns_or_mut_borrows_ident(&et.expr, ident, forbid_return),
        Expr::Await(ea) => expr_assigns_or_mut_borrows_ident(&ea.base, ident, forbid_return),
        Expr::Binary(eb) => {
            expr_assigns_or_mut_borrows_ident(&eb.left, ident, forbid_return)
                || expr_assigns_or_mut_borrows_ident(&eb.right, ident, forbid_return)
        }
        Expr::Unary(eu) => expr_assigns_or_mut_borrows_ident(&eu.expr, ident, forbid_return),
        Expr::Let(el) => expr_assigns_or_mut_borrows_ident(&el.expr, ident, forbid_return),
        Expr::Return(er) => {
            forbid_return
                || er
                    .expr
                    .as_ref()
                    .is_some_and(|e| expr_assigns_or_mut_borrows_ident(e, ident, forbid_return))
        }
        Expr::Unsafe(eu) => eu
            .block
            .stmts
            .iter()
            .any(|s| stmt_assigns_or_mut_borrows_ident(s, ident, forbid_return)),
        Expr::Macro(em) => macro_tokens_mutate_or_return(&em.mac.tokens, ident, forbid_return),
        // Fail closed on any unhandled AST variant!
        _ => true,
    }
}

fn macro_tokens_mutate_or_return(
    tokens: &proc_macro2::TokenStream,
    ident: &str,
    forbid_return: bool,
) -> bool {
    let target = norm_ident(ident);
    let compact = compact_rust_tokens(&tokens.to_token_stream().to_string());
    let has_assign = |name: &str| {
        let p = format!("{name}=");
        compact.contains(&p) && !compact.contains(&format!("{name}=="))
    };
    let raw_name = format!("r#{target}");
    has_assign(target)
        || has_assign(&raw_name)
        || compact.contains(&format!("&mut{target}"))
        || compact.contains(&format!("&mut{raw_name}"))
        || (forbid_return && compact.contains("return"))
}

fn stmt_assigns_or_mut_borrows_ident(stmt: &Stmt, ident: &str, forbid_return: bool) -> bool {
    match stmt {
        Stmt::Local(local) => local.init.as_ref().is_some_and(|init| {
            expr_assigns_or_mut_borrows_ident(&init.expr, ident, forbid_return)
                || init.diverge.as_ref().is_some_and(|(_, e)| {
                    expr_assigns_or_mut_borrows_ident(e, ident, forbid_return)
                })
        }),
        Stmt::Expr(e, _) => expr_assigns_or_mut_borrows_ident(e, ident, forbid_return),
        Stmt::Macro(m) => macro_tokens_mutate_or_return(&m.mac.tokens, ident, forbid_return),
        Stmt::Item(_) => false,
    }
}

fn stmts_rebind_or_mutate_after(
    stmts: &[Stmt],
    scope_desc: &str,
    start_stmt_exact: &str,
    ident: &str,
    forbid_early_return: bool,
) -> Result<bool, String> {
    let start_compact = compact_rust_tokens(start_stmt_exact);
    let positions: Vec<usize> = stmts
        .iter()
        .enumerate()
        .filter(|(_, s)| compact_rust_tokens(&s.to_token_stream().to_string()) == start_compact)
        .map(|(i, _)| i)
        .collect();
    if positions.len() != 1 {
        return Err(format!(
            "expected unique statement `{start_stmt_exact}` in {scope_desc}, found {}",
            positions.len()
        ));
    }
    let start_idx = positions[0];
    for stmt in &stmts[start_idx + 1..] {
        if let Stmt::Local(local) = stmt
            && pat_binds_ident(&local.pat, ident)
        {
            return Ok(true);
        }
        if stmt_assigns_or_mut_borrows_ident(stmt, ident, forbid_early_return) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Verify that after the unique direct top-level statement matching `start_stmt_exact`, no
/// subsequent top-level statement rebinds/shadows `ident` (incl. `r#ident`), no subsequent
/// statement assigns to or mutably borrows `ident` (failing closed on unknown AST nodes), and
/// when `forbid_early_return` is true, no intervening `return` bypasses the terminal expression!
pub fn fn_has_rebinding_or_assignment_after(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    start_stmt_exact: &str,
    ident: &str,
    forbid_early_return: bool,
) -> Result<bool, String> {
    let block = extract_unique_fn_block(src, impl_type, fn_name)?;
    stmts_rebind_or_mutate_after(
        &block.stmts,
        &format!("({impl_type:?}, `{fn_name}`)"),
        start_stmt_exact,
        ident,
        forbid_early_return,
    )
}

/// Same fail-closed identity check scoped to a unique nested `if`-branch path inside `(impl_type, fn_name)`.
pub fn if_branch_has_rebinding_or_assignment_after(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    cond_path: &[&str],
    start_stmt_exact: &str,
    ident: &str,
    forbid_early_return: bool,
) -> Result<bool, String> {
    let mut cur_block = extract_unique_fn_block(src, impl_type, fn_name)?;
    for &cond_exact in cond_path {
        let target = compact_rust_tokens(cond_exact);
        let mut next_blocks = Vec::new();
        for stmt in &cur_block.stmts {
            let Stmt::Expr(e, _) = stmt else {
                continue;
            };
            if let Expr::If(ei) = peel_transparent_parens(e)
                && compact_rust_tokens(&ei.cond.to_token_stream().to_string()) == target
            {
                next_blocks.push(ei.then_branch.clone());
            }
        }
        if next_blocks.len() != 1 {
            return Err(format!(
                "expected unique `if {cond_exact}` in ({impl_type:?}, `{fn_name}`), found {}",
                next_blocks.len()
            ));
        }
        cur_block = next_blocks.remove(0);
    }
    stmts_rebind_or_mutate_after(
        &cur_block.stmts,
        &format!(
            "({impl_type:?}, `{fn_name}` [if {}])",
            cond_path.join(" -> if ")
        ),
        start_stmt_exact,
        ident,
        forbid_early_return,
    )
}

/// Locate the **unique** direct top-level `std::thread::Builder::new().name("<name>".to_string()).spawn(move || { ... loop { ... } })`
/// inside `(impl_type, fn_name)` and return the direct top-level statements of its `loop` body!
pub fn extract_unique_builder_spawn_loop_stmts(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    thread_name: &str,
) -> Result<Vec<TopLevelStmt>, String> {
    let fn_block = extract_unique_fn_block(src, impl_type, fn_name)?;
    let expected_name_arg = format!("\"{thread_name}\".to_string()");
    let mut loop_blocks = Vec::new();

    for stmt in &fn_block.stmts {
        let direct_expr = match stmt {
            Stmt::Expr(e, _) => e,
            Stmt::Local(local) => {
                let Some(init) = local.init.as_ref().filter(|i| i.diverge.is_none()) else {
                    continue;
                };
                &init.expr
            }
            Stmt::Item(_) | Stmt::Macro(_) => continue,
        };
        let mut cur = direct_expr;
        let spawn_mc = loop {
            match peel_transparent_parens(cur) {
                Expr::Try(t) => cur = &t.expr,
                Expr::MethodCall(mc) if mc.method == "expect" || mc.method == "unwrap" => {
                    cur = &mc.receiver;
                }
                Expr::MethodCall(mc) if mc.method == "spawn" => break Some(mc),
                _ => break None,
            }
        };
        let Some(spawn_mc) = spawn_mc else {
            continue;
        };
        // Confirm the builder chain sets `.name("<thread_name>".to_string())`
        let mut has_matching_name = false;
        let mut recv = &*spawn_mc.receiver;
        while let Expr::MethodCall(mc) = peel_transparent_parens(recv) {
            if mc.method == "name"
                && mc.args.len() == 1
                && compact_rust_tokens(&mc.args[0].to_token_stream().to_string())
                    == expected_name_arg
            {
                has_matching_name = true;
            }
            recv = &mc.receiver;
        }
        if !has_matching_name {
            continue;
        }
        for arg in &spawn_mc.args {
            let Expr::Closure(cl) = peel_transparent_parens(arg) else {
                continue;
            };
            let Expr::Block(eb) = peel_transparent_parens(&cl.body) else {
                continue;
            };
            for inner in &eb.block.stmts {
                if let Stmt::Expr(e, _) = inner
                    && let Expr::Loop(el) = peel_transparent_parens(e)
                {
                    loop_blocks.push(el.body.clone());
                }
            }
        }
    }

    match loop_blocks.len() {
        0 => Err(format!(
            "no direct Builder::name({thread_name:?}).spawn->loop found in ({impl_type:?}, `{fn_name}`)"
        )),
        1 => Ok(block_top_level_stmts(&loop_blocks.remove(0))),
        n => Err(format!(
            "ambiguous ({n}) Builder::name({thread_name:?}).spawn->loop in ({impl_type:?}, `{fn_name}`)"
        )),
    }
}

/// Locate the **unique** direct top-level method call `.<method_name>(..., || { ... })`
/// inside `(impl_type, fn_name)` and return its unique closure argument's direct top-level statements.
pub fn extract_unique_fn_method_closure_stmts(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    method_name: &str,
) -> Result<Vec<TopLevelStmt>, String> {
    let fn_block = extract_unique_fn_block(src, impl_type, fn_name)?;
    let mut closures = Vec::new();
    for stmt in &fn_block.stmts {
        let mut expr = match stmt {
            Stmt::Expr(e, _) => e,
            Stmt::Local(local) => {
                let Some(init) = local.init.as_ref().filter(|i| i.diverge.is_none()) else {
                    continue;
                };
                &init.expr
            }
            Stmt::Item(_) | Stmt::Macro(_) => continue,
        };
        loop {
            match peel_transparent_parens(expr) {
                Expr::Try(t) => expr = &t.expr,
                Expr::Await(a) => expr = &a.base,
                Expr::MethodCall(mc) if mc.method == method_name => {
                    for arg in &mc.args {
                        if let Expr::Closure(cl) = peel_transparent_parens(arg) {
                            closures.push(cl.clone());
                        }
                    }
                    break;
                }
                _ => break,
            }
        }
    }
    match closures.len() {
        0 => Err(format!(
            "no direct top-level `.{method_name}(..., || {{ ... }})` found in ({impl_type:?}, `{fn_name}`)"
        )),
        1 => Ok(expr_top_level_stmts(&closures.remove(0).body)),
        n => Err(format!(
            "ambiguous ({n}) `.{method_name}` closures in ({impl_type:?}, `{fn_name}`)"
        )),
    }
}

/// Locate the **unique** direct top-level `tokio::spawn(async move { ... })` inside a unique
/// match arm of `match <scrutinee_exact>` and return the async block's direct top-level statements.
pub fn extract_unique_match_arm_async_spawn_stmts(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    scrutinee_exact: &str,
    pat_exact: &str,
    spawn_callee: &str,
) -> Result<Vec<TopLevelStmt>, String> {
    let expr =
        find_unique_match_arm_expr(src, impl_type, fn_name, scrutinee_exact, pat_exact, None)?;
    let Expr::Block(eb) = peel_transparent_parens(&expr) else {
        return Err(format!(
            "match arm `{pat_exact}` of `match {scrutinee_exact}` in ({impl_type:?}, `{fn_name}`) is not a block"
        ));
    };
    let callee_target = compact_rust_tokens(spawn_callee);
    let mut async_blocks = Vec::new();
    for stmt in &eb.block.stmts {
        if let Some(call) = extract_direct_call(stmt)
            && compact_rust_tokens(&call.func.to_token_stream().to_string()) == callee_target
        {
            for arg in &call.args {
                if let Expr::Async(ea) = peel_transparent_parens(arg) {
                    async_blocks.push(ea.block.clone());
                }
            }
        }
    }
    match async_blocks.len() {
        0 => Err(format!(
            "no direct `{spawn_callee}(async {{ ... }})` found in arm `{pat_exact}` of ({impl_type:?}, `{fn_name}`)"
        )),
        1 => Ok(block_top_level_stmts(&async_blocks.remove(0))),
        n => Err(format!(
            "ambiguous ({n}) `{spawn_callee}(async {{ ... }})` in arm `{pat_exact}` of ({impl_type:?}, `{fn_name}`)"
        )),
    }
}

/// Locate a nested `if` branch strictly inside a unique `match` arm and return its
/// direct top-level statements.
pub fn extract_unique_match_arm_if_stmts(
    src: &str,
    impl_type: Option<&str>,
    fn_name: &str,
    scrutinee_exact: &str,
    pat_exact: &str,
    guard_exact: Option<&str>,
    cond_path: &[&str],
) -> Result<Vec<TopLevelStmt>, String> {
    let expr = find_unique_match_arm_expr(
        src,
        impl_type,
        fn_name,
        scrutinee_exact,
        pat_exact,
        guard_exact,
    )?;
    let Expr::Block(eb) = expr else {
        return Err(format!(
            "match arm `{pat_exact}` in ({impl_type:?}, `{fn_name}`) is not a block expression"
        ));
    };
    let branch = find_unique_if_then_block(&eb.block, impl_type, fn_name, cond_path)?;
    Ok(block_top_level_stmts(&branch))
}

/// Walk a Rust file's `proc_macro2::TokenStream` (recursing into delimited groups)
/// and return `true` iff an actual `unsafe` keyword `Ident` appears anywhere —
/// NEVER triggering false positives on string literals like `"unsafe"`!
pub fn has_unsafe_keyword_token(src: &str) -> Result<bool, String> {
    fn walk(stream: TokenStream) -> bool {
        for tt in stream {
            match tt {
                TokenTree::Ident(ident) if ident == "unsafe" => return true,
                TokenTree::Group(group) if walk(group.stream()) => return true,
                _ => {}
            }
        }
        false
    }
    let parsed = syn::parse_file(src).map_err(|e| format!("syn::parse_file failed: {e}"))?;
    Ok(walk(parsed.to_token_stream()))
}

fn attr_is_test(attr: &Attribute) -> bool {
    let path = attr.path();
    path.is_ident("test") || path.segments.last().is_some_and(|seg| seg.ident == "test")
}

fn attr_disables_item(attr: &Attribute) -> bool {
    let path = attr.path();
    if path.is_ident("ignore") || path.is_ident("should_panic") {
        return true;
    }
    if path.is_ident("cfg") {
        let compact = compact_rust_tokens(&attr.meta.to_token_stream().to_string());
        // Allow plain `#[cfg(test)]` on modules; reject `cfg(any())` or `cfg(not(...))`
        // or any conditional compilation gating a required test!
        if compact != "cfg(test)" {
            return true;
        }
    }
    if path.is_ident("cfg_attr") {
        // Reject ANY `cfg_attr(...)` on a required test or its enclosing module
        // (catches `#[cfg_attr(all(), cfg(any()))]`, `#[cfg_attr(..., ignore)]`, etc.)!
        return true;
    }
    false
}

fn has_active_test_in_items(items: &[Item], fn_name: &str) -> bool {
    for item in items {
        match item {
            Item::Fn(item_fn) if item_fn.sig.ident == fn_name => {
                let is_test = item_fn.attrs.iter().any(attr_is_test);
                let is_disabled = item_fn.attrs.iter().any(attr_disables_item);
                if is_test && !is_disabled {
                    return true;
                }
            }
            Item::Mod(item_mod) => {
                let is_disabled = item_mod.attrs.iter().any(attr_disables_item);
                if !is_disabled
                    && let Some((_, mod_items)) = &item_mod.content
                    && has_active_test_in_items(mod_items, fn_name)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// AST-based check verifying `fn <fn_name>` exists as an unconditionally compiled
/// `#[test]` without `#[ignore]`, `#[should_panic]`, `#[cfg(any())]`, or
/// `#[cfg_attr(..., ignore)]`.
pub fn has_active_test_fn(src: &str, fn_name: &str) -> Result<bool, String> {
    let parsed = syn::parse_file(src).map_err(|e| format!("syn::parse_file failed: {e}"))?;
    Ok(has_active_test_in_items(&parsed.items, fn_name))
}

/// Strip TLA+ `\* ...` line comments and nested `(* ... *)` block comments in a single pass
/// while respecting `"..."` string literals (with `\"` / `\\` escapes) so quoted comment
/// delimiters never start or close comments.
pub fn strip_tla_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if bytes[i] == b'"' {
            out.push('"');
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    let esc = src[i..].chars().take(2);
                    for c in esc {
                        out.push(c);
                        i += c.len_utf8();
                    }
                    continue;
                }
                if bytes[i] == b'"' {
                    out.push('"');
                    i += 1;
                    break;
                }
                let ch = src[i..].chars().next().unwrap_or('\0');
                out.push(ch);
                i += ch.len_utf8();
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'\\' && bytes[i + 1] == b'*' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'(' && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if i + 1 < len && bytes[i] == b'(' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b')' {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        let ch = src[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Structured, strictly parsed TLA+ `.cfg` file.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedTlaCfg {
    pub specification: Option<String>,
    pub constants: BTreeMap<String, String>,
    pub invariants: BTreeSet<String>,
    pub properties: BTreeSet<String>,
    pub check_deadlock: Option<bool>,
}

/// Strictly parse a TLA+ `.cfg` file (after stripping comments) into typed
/// `SPECIFICATION`, `CONSTANT`, `INVARIANT`, `PROPERTY`, and `CHECK_DEADLOCK`
/// sections, failing closed on duplicates, unsupported directives, or malformed values!
pub fn parse_tla_cfg(cfg: &str) -> Result<ParsedTlaCfg, String> {
    let stripped = strip_tla_comments(cfg);
    let mut parsed = ParsedTlaCfg::default();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        None,
        Specification,
        Constants,
        Invariants,
        Properties,
        CheckDeadlock,
    }
    let mut section = Section::None;
    let mut pending_directive: Option<&'static str> = None;

    for raw_line in stripped.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        let (kw, rest) = match line.split_once(char::is_whitespace) {
            Some((k, r)) => (k, r.trim()),
            None => (line, ""),
        };

        let is_directive = matches!(
            kw,
            "SPECIFICATION"
                | "CONSTANT"
                | "CONSTANTS"
                | "INVARIANT"
                | "INVARIANTS"
                | "PROPERTY"
                | "PROPERTIES"
                | "CHECK_DEADLOCK"
                | "INIT"
                | "NEXT"
                | "CONSTRAINT"
                | "CONSTRAINTS"
                | "ACTION_CONSTRAINT"
                | "SYMMETRY"
                | "VIEW"
        );
        if let Some(pending) = pending_directive
            && is_directive
        {
            return Err(format!("dangling `{pending}` directive without entries"));
        }

        let body = match kw {
            "SPECIFICATION" => {
                if parsed.specification.is_some() || pending_directive == Some("SPECIFICATION") {
                    return Err("duplicate SPECIFICATION directive in .cfg".to_string());
                }
                section = Section::Specification;
                if rest.is_empty() {
                    pending_directive = Some("SPECIFICATION");
                }
                rest
            }
            "CONSTANT" | "CONSTANTS" => {
                section = Section::Constants;
                if rest.is_empty() {
                    pending_directive = Some("CONSTANTS");
                }
                rest
            }
            "INVARIANT" | "INVARIANTS" => {
                section = Section::Invariants;
                if rest.is_empty() {
                    pending_directive = Some("INVARIANTS");
                }
                rest
            }
            "PROPERTY" | "PROPERTIES" => {
                section = Section::Properties;
                if rest.is_empty() {
                    pending_directive = Some("PROPERTIES");
                }
                rest
            }
            "CHECK_DEADLOCK" => {
                if parsed.check_deadlock.is_some() || pending_directive == Some("CHECK_DEADLOCK") {
                    return Err("duplicate CHECK_DEADLOCK directive in .cfg".to_string());
                }
                section = Section::CheckDeadlock;
                if rest.is_empty() {
                    pending_directive = Some("CHECK_DEADLOCK");
                }
                rest
            }
            "INIT" | "NEXT" | "CONSTRAINT" | "CONSTRAINTS" | "ACTION_CONSTRAINT" | "SYMMETRY"
            | "VIEW" => {
                return Err(format!("unsupported TLA+ .cfg directive `{kw}`"));
            }
            _ => line,
        };

        if body.is_empty() {
            continue;
        }

        match section {
            Section::None => {
                return Err(format!(
                    "unexpected .cfg content outside any directive: `{body}`"
                ));
            }
            Section::Specification => {
                let tokens: Vec<&str> = body.split_whitespace().collect();
                if tokens.len() != 1 || parsed.specification.is_some() {
                    return Err(format!(
                        "invalid or duplicate SPECIFICATION value: `{body}`"
                    ));
                }
                parsed.specification = Some(tokens[0].to_string());
                pending_directive = None;
            }
            Section::Constants => {
                let Some((lhs, rhs)) = body.split_once('=') else {
                    return Err(format!("malformed CONSTANT assignment: `{body}`"));
                };
                let k = lhs.trim();
                let v = rhs.trim();
                if k.is_empty() || v.is_empty() || !is_tla_ident(k) {
                    return Err(format!("invalid CONSTANT assignment: `{body}`"));
                }
                if parsed
                    .constants
                    .insert(k.to_string(), v.to_string())
                    .is_some()
                {
                    return Err(format!("duplicate CONSTANT `{k}` in .cfg"));
                }
                pending_directive = None;
            }
            Section::Invariants => {
                for tok in body.split_whitespace() {
                    if !is_tla_ident(tok) {
                        return Err(format!("invalid INVARIANT identifier `{tok}`"));
                    }
                    if !parsed.invariants.insert(tok.to_string()) {
                        return Err(format!("duplicate INVARIANT `{tok}` in .cfg"));
                    }
                }
                pending_directive = None;
            }
            Section::Properties => {
                for tok in body.split_whitespace() {
                    if !is_tla_ident(tok) {
                        return Err(format!("invalid PROPERTY identifier `{tok}`"));
                    }
                    if !parsed.properties.insert(tok.to_string()) {
                        return Err(format!("duplicate PROPERTY `{tok}` in .cfg"));
                    }
                }
                pending_directive = None;
            }
            Section::CheckDeadlock => {
                if parsed.check_deadlock.is_some() {
                    return Err(format!("duplicate CHECK_DEADLOCK directive: `{body}`"));
                }
                let val = match body {
                    "TRUE" => true,
                    "FALSE" => false,
                    _ => return Err(format!("invalid CHECK_DEADLOCK value: `{body}`")),
                };
                parsed.check_deadlock = Some(val);
                pending_directive = None;
            }
        }
    }

    if let Some(pending) = pending_directive {
        return Err(format!("dangling `{pending}` directive at EOF"));
    }

    Ok(parsed)
}

fn is_tla_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Extract the leading operator identifier from a top-level TLA+ LHS (`Name` or `Name(...)`).
fn tla_lhs_head_ident(lhs: &str) -> Option<(&str, &str)> {
    let lhs_trim = lhs.trim();
    let end = lhs_trim
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(lhs_trim.len());
    let head = &lhs_trim[..end];
    if !is_tla_ident(head) {
        return None;
    }
    Some((head, lhs_trim[end..].trim()))
}

/// Verify that the **FIRST** active (non-comment, non-string!) top-level TLA+ module header line
/// in `tla_src` is `---- MODULE <module> ----` (whitespace-agnostic between `MODULE` and `<name>`,
/// rejecting both quoted strings AND nested modules inside a differently named outer module!).
pub fn has_active_tla_module_header(tla_src: &str, module: &str) -> bool {
    let stripped = strip_tla_comments_and_strings(tla_src);
    let first_module = stripped.lines().find_map(|line| {
        let trimmed = line.trim();
        if !trimmed.starts_with("----") || !trimmed.ends_with("----") {
            return None;
        }
        let inner = trimmed.trim_matches('-').trim();
        let mut parts = inner.split_whitespace();
        match (parts.next(), parts.next(), parts.next()) {
            (Some("MODULE"), Some(name), None) => Some(name),
            _ => None,
        }
    });
    first_module == Some(module)
}

/// Mask TLA+ string literals (`"..."`, handling `\"` / `\\` escapes) in the SAME single pass as
/// comment stripping so quoted delimiters like `"(*"`, `"*)"`, `"LET"`, `"IN"`, or `"=="` can
/// never corrupt comment tracking or operator scanning!
fn strip_tla_comments_and_strings(src: &str) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if bytes[i] == b'"' {
            out.push('"');
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            out.push('"');
            continue;
        }
        if i + 1 < len && bytes[i] == b'\\' && bytes[i + 1] == b'*' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'(' && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < len && depth > 0 {
                if i + 1 < len && bytes[i] == b'(' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b')' {
                    depth -= 1;
                    i += 2;
                } else {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        let ch = src[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn count_tla_keyword(segment: &str, kw: &str) -> usize {
    segment
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|&tok| tok == kw)
        .count()
}

/// Extract a **unique** top-level TLA+ operator definition body (`<name> == ...`),
/// scanning the entire file (with comments and string literals stripped) to reject duplicate,
/// conflicting, indented (outside `LET..IN`), or split-line (`\n == ...` or `\n (x) == ...`)
/// definitions!
pub fn extract_tla_operator_body(tla_src: &str, op_name: &str) -> Result<String, String> {
    let stripped = strip_tla_comments_and_strings(tla_src);
    let mut collecting = false;
    let mut found_count = 0usize;
    let mut let_depth = 0usize;
    let mut body = String::new();

    for line in stripped.lines() {
        let trimmed = line.trim();
        let is_top_level = !line.starts_with(' ') && !line.starts_with('\t');
        if trimmed.starts_with("====") {
            collecting = false;
            let_depth = 0;
            continue;
        }
        if trimmed.starts_with("==") {
            return Err(format!(
                "unsupported split-line TLA+ operator definition (`{trimmed}`)"
            ));
        }
        if let Some((lhs, rhs)) = trimmed.split_once("==") {
            let_depth += count_tla_keyword(lhs, "LET");
            let_depth = let_depth.saturating_sub(count_tla_keyword(lhs, "IN"));
            if let_depth == 0 {
                if !is_top_level {
                    return Err(format!(
                        "indented TLA+ operator definition `{trimmed}` outside LET..IN is disallowed"
                    ));
                }
                if trimmed.starts_with('(') || lhs.matches('(').count() != lhs.matches(')').count()
                {
                    return Err(format!(
                        "unsupported split-line parameterized TLA+ definition (`{trimmed}`)"
                    ));
                }
                if let Some((head, rest)) = tla_lhs_head_ident(lhs)
                    && head == op_name
                {
                    if !rest.is_empty() {
                        return Err(format!(
                            "unexpected parameterized/malformed signature `{}` for zero-arg operator `{op_name}`",
                            lhs.trim()
                        ));
                    }
                    found_count += 1;
                    if found_count > 1 {
                        return Err(format!(
                            "duplicate top-level operator definition `{op_name} ==` in TLA+ spec"
                        ));
                    }
                    collecting = true;
                    let r = rhs.trim();
                    if !r.is_empty() {
                        body.push_str(r);
                        body.push('\n');
                    }
                    let_depth += count_tla_keyword(rhs, "LET");
                    let_depth = let_depth.saturating_sub(count_tla_keyword(rhs, "IN"));
                    continue;
                }
                if collecting {
                    collecting = false;
                }
                let_depth += count_tla_keyword(rhs, "LET");
                let_depth = let_depth.saturating_sub(count_tla_keyword(rhs, "IN"));
                continue;
            }
            let_depth += count_tla_keyword(rhs, "LET");
            let_depth = let_depth.saturating_sub(count_tla_keyword(rhs, "IN"));
        } else {
            let_depth += count_tla_keyword(trimmed, "LET");
            let_depth = let_depth.saturating_sub(count_tla_keyword(trimmed, "IN"));
        }
        if collecting && !trimmed.is_empty() {
            body.push_str(trimmed);
            body.push('\n');
        }
    }

    if found_count == 0 {
        return Err(format!("operator `{op_name} ==` not found in TLA+ spec"));
    }
    Ok(body)
}

/// Extract a **unique** top-level parameterized TLA+ operator definition body
/// (`<op_name>(p1, ..., pN) == ...`) with exact parameter arity, rejecting duplicates,
/// conflicting same-name definitions of any arity, indented definitions outside `LET..IN`,
/// split-line (`\n == ...` or `\n (x) == ...`) definitions, trailing/empty commas (`Act(x,)`),
/// or invalid parameter identifiers!
pub fn extract_tla_param_operator_body(
    tla_src: &str,
    op_name: &str,
    expected_arity: usize,
) -> Result<String, String> {
    let stripped = strip_tla_comments_and_strings(tla_src);
    let mut collecting = false;
    let mut found_count = 0usize;
    let mut let_depth = 0usize;
    let mut body = String::new();

    for line in stripped.lines() {
        let trimmed = line.trim();
        let is_top_level = !line.starts_with(' ') && !line.starts_with('\t');
        if trimmed.starts_with("====") {
            collecting = false;
            let_depth = 0;
            continue;
        }
        if trimmed.starts_with("==") {
            return Err(format!(
                "unsupported split-line TLA+ operator definition (`{trimmed}`)"
            ));
        }
        if let Some((lhs, rhs)) = trimmed.split_once("==") {
            let_depth += count_tla_keyword(lhs, "LET");
            let_depth = let_depth.saturating_sub(count_tla_keyword(lhs, "IN"));
            if let_depth == 0 {
                if !is_top_level {
                    return Err(format!(
                        "indented TLA+ operator definition `{trimmed}` outside LET..IN is disallowed"
                    ));
                }
                if trimmed.starts_with('(') || lhs.matches('(').count() != lhs.matches(')').count()
                {
                    return Err(format!(
                        "unsupported split-line parameterized TLA+ definition (`{trimmed}`)"
                    ));
                }
                if let Some((head, rest)) = tla_lhs_head_ident(lhs)
                    && head == op_name
                {
                    found_count += 1;
                    if found_count > 1 {
                        return Err(format!(
                            "duplicate/conflicting top-level operator `{op_name}` in TLA+ spec"
                        ));
                    }
                    let Some(inner) = rest.strip_prefix('(').and_then(|s| s.strip_suffix(')'))
                    else {
                        return Err(format!(
                            "malformed parameterized signature `{}` for `{op_name}` (expected arity {expected_arity})",
                            lhs.trim()
                        ));
                    };
                    if expected_arity == 0 {
                        if !inner.trim().is_empty() {
                            return Err(format!(
                                "operator `{op_name}` expected arity 0, got `{inner}`"
                            ));
                        }
                    } else {
                        let params: Vec<&str> = inner.split(',').map(str::trim).collect();
                        if params.iter().any(|p| p.is_empty() || !is_tla_ident(p)) {
                            return Err(format!(
                                "malformed parameter list `({inner})` in `{op_name}`"
                            ));
                        }
                        if params.len() != expected_arity {
                            return Err(format!(
                                "operator `{op_name}` has arity {}, expected {expected_arity}",
                                params.len()
                            ));
                        }
                    }
                    collecting = true;
                    let r = rhs.trim();
                    if !r.is_empty() {
                        body.push_str(r);
                        body.push('\n');
                    }
                    let_depth += count_tla_keyword(rhs, "LET");
                    let_depth = let_depth.saturating_sub(count_tla_keyword(rhs, "IN"));
                    continue;
                }
                if collecting {
                    collecting = false;
                }
                let_depth += count_tla_keyword(rhs, "LET");
                let_depth = let_depth.saturating_sub(count_tla_keyword(rhs, "IN"));
                continue;
            }
            let_depth += count_tla_keyword(rhs, "LET");
            let_depth = let_depth.saturating_sub(count_tla_keyword(rhs, "IN"));
        } else {
            let_depth += count_tla_keyword(trimmed, "LET");
            let_depth = let_depth.saturating_sub(count_tla_keyword(trimmed, "IN"));
        }
        if collecting && !trimmed.is_empty() {
            body.push_str(trimmed);
            body.push('\n');
        }
    }

    if found_count == 0 {
        return Err(format!(
            "parameterized operator `{op_name}` (arity {expected_arity}) not found in TLA+ spec"
        ));
    }
    Ok(body)
}

/// Exact invocation form of an action disjunct inside `Next ==`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NextActionForm {
    ZeroArg,
    Quantified(String),
    ConstArg(String),
}

/// Strictly parse top-level disjuncts of `Next ==` in a `.tla` file, returning
/// `BTreeMap<action_name, NextActionForm>` so arity / domain / argument regressions
/// (e.g. replacing `\E b \in ValidBlks : Foo(b)` with bare `Foo`) are rejected!
pub fn parse_tla_next_actions(
    tla_src: &str,
    allowed_domains: &[&str],
) -> Result<BTreeMap<String, NextActionForm>, String> {
    let next_body = extract_tla_operator_body(tla_src, "Next")?;
    let mut actions = BTreeMap::new();

    for raw_line in next_body.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(expr) = trimmed.strip_prefix("\\/") else {
            return Err(format!(
                "unsupported non-disjunct line inside `Next`: `{trimmed}`"
            ));
        };
        let expr = expr.trim();
        let (action_name, form) = if let Some(rest) = expr.strip_prefix("\\E") {
            let Some((binder_part, rhs_part)) = rest.split_once(':') else {
                return Err(format!(
                    "malformed existential disjunct in `Next` (missing `:`): `{expr}`"
                ));
            };
            let binder_tokens: Vec<&str> = binder_part.split_whitespace().collect();
            if binder_tokens.len() != 3
                || binder_tokens[1] != "\\in"
                || !is_tla_ident(binder_tokens[0])
                || !allowed_domains.contains(&binder_tokens[2])
            {
                return Err(format!(
                    "disallowed or malformed existential binder in `Next`: `{binder_part}` (allowed domains: {allowed_domains:?})"
                ));
            }
            let bound_var = binder_tokens[0];
            let domain = binder_tokens[2].to_string();
            let rhs = rhs_part.trim();
            let Some((act, arg_rest)) = rhs.split_once('(') else {
                return Err(format!(
                    "expected parameterized action call `<Action>({bound_var})` in `Next`, got `{rhs}`"
                ));
            };
            let Some(arg_inner) = arg_rest.strip_suffix(')') else {
                return Err(format!(
                    "unexpected trailing tokens after action call in `Next`: `{rhs}`"
                ));
            };
            let act = act.trim();
            if !is_tla_ident(act) || arg_inner.trim() != bound_var {
                return Err(format!(
                    "expected `{act}({bound_var})` in `Next`, got `{rhs}`"
                ));
            }
            (act.to_string(), NextActionForm::Quantified(domain))
        } else if let Some((act, arg_rest)) = expr.split_once('(') {
            let Some(arg_inner) = arg_rest.strip_suffix(')') else {
                return Err(format!(
                    "unexpected trailing tokens after constant-arg action call in `Next`: `{expr}`"
                ));
            };
            let act = act.trim();
            let arg = arg_inner.trim();
            if !is_tla_ident(act)
                || arg.is_empty()
                || !(is_tla_ident(arg) || arg.chars().all(|c| c.is_ascii_digit()))
            {
                return Err(format!(
                    "invalid constant-arg action call in `Next`: `{expr}`"
                ));
            }
            (act.to_string(), NextActionForm::ConstArg(arg.to_string()))
        } else {
            if !is_tla_ident(expr) {
                return Err(format!(
                    "expected simple action identifier in `Next`, got `{expr}`"
                ));
            }
            (expr.to_string(), NextActionForm::ZeroArg)
        };

        if actions.insert(action_name.clone(), form).is_some() {
            return Err(format!("duplicate action `{action_name}` in `Next`"));
        }
    }

    if actions.is_empty() {
        return Err("`Next ==` had zero parsed action disjuncts".to_string());
    }
    Ok(actions)
}

/// Strictly verify `Spec == Init /\ [][Next]_vars /\ Fairness` and that every
/// clause of `Fairness` is prefixed with `/\` (no missing conjunctions!) and
/// matches `required_wf_actions` exactly without duplicates.
pub fn verify_tla_spec_and_fairness(
    tla_src: &str,
    spec_name: &str,
    required_wf_actions: &[&str],
) -> Result<(), String> {
    let spec_body = compact_rust_tokens(&extract_tla_operator_body(tla_src, spec_name)?);
    if spec_body != "Init/\\[][Next]_vars/\\Fairness" {
        return Err(format!(
            "`{spec_name}` body must be `Init /\\ [][Next]_vars /\\ Fairness`, got `{spec_body}`"
        ));
    }

    let fairness_body = extract_tla_operator_body(tla_src, "Fairness")?;
    let mut parsed_wf = BTreeSet::new();
    for line in fairness_body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(expr) = trimmed.strip_prefix("/\\") else {
            return Err(format!(
                "missing `/\\` conjunction prefix inside `Fairness`: `{trimmed}`"
            ));
        };
        let expr = expr.trim();
        let Some(inner) = expr
            .strip_prefix("WF_vars(")
            .and_then(|s| s.strip_suffix(')'))
        else {
            return Err(format!("unsupported clause inside `Fairness`: `{expr}`"));
        };
        let action = inner.trim();
        if !is_tla_ident(action) {
            return Err(format!("invalid action in `WF_vars(...)`: `{action}`"));
        }
        if !parsed_wf.insert(action.to_string()) {
            return Err(format!("duplicate `WF_vars({action})` in `Fairness`"));
        }
    }

    let expected_wf: BTreeSet<String> = required_wf_actions
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    if parsed_wf != expected_wf {
        return Err(format!(
            "Fairness WF_vars set mismatch: expected {expected_wf:?}, found {parsed_wf:?}"
        ));
    }
    Ok(())
}

/// Extract all string-literal elements of a uniquely named `const <NAME>: &[&str] = &[...]` or
/// `const <NAME>: [&str; N] = [...]` item in a Rust source file via `syn` AST parsing.
/// Fails closed if the constant is missing, duplicated, or contains a non-literal expression.
pub fn extract_const_str_slice(src: &str, const_name: &str) -> Result<Vec<String>, String> {
    fn walk_items(
        items: &[syn::Item],
        const_name: &str,
        matches: &mut Vec<Vec<String>>,
    ) -> Result<(), String> {
        for item in items {
            match item {
                syn::Item::Const(ic) if ic.ident == const_name => {
                    let expr = peel_transparent_parens(&ic.expr);
                    let arr = match expr {
                        Expr::Array(a) => a,
                        Expr::Reference(r) => match peel_transparent_parens(&r.expr) {
                            Expr::Array(a) => a,
                            other => {
                                return Err(format!(
                                    "const `{const_name}` reference is not an array literal: {}",
                                    other.to_token_stream()
                                ));
                            }
                        },
                        other => {
                            return Err(format!(
                                "const `{const_name}` is not a string array/slice literal: {}",
                                other.to_token_stream()
                            ));
                        }
                    };
                    let mut elems = Vec::with_capacity(arr.elems.len());
                    for elem in &arr.elems {
                        match peel_transparent_parens(elem) {
                            Expr::Lit(el) => match &el.lit {
                                syn::Lit::Str(s) => elems.push(s.value()),
                                other => {
                                    return Err(format!(
                                        "const `{const_name}` has non-string literal: {}",
                                        other.to_token_stream()
                                    ));
                                }
                            },
                            other => {
                                return Err(format!(
                                    "const `{const_name}` has non-literal element: {}",
                                    other.to_token_stream()
                                ));
                            }
                        }
                    }
                    matches.push(elems);
                }
                syn::Item::Mod(im) => {
                    if let Some((_, inner)) = &im.content {
                        walk_items(inner, const_name, matches)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    let file = syn::parse_file(src)
        .map_err(|e| format!("failed to parse Rust file while extracting `{const_name}`: {e}"))?;
    let mut matches = Vec::new();
    walk_items(&file.items, const_name, &mut matches)?;
    match matches.len() {
        1 => Ok(matches.pop().unwrap_or_default()),
        0 => Err(format!("const `{const_name}` not found in file")),
        n => Err(format!(
            "expected unique const `{const_name}`, found {n} definitions"
        )),
    }
}

/// Collect the function names of EVERY `fn` or `impl` method decorated with `#[ignore]`,
/// `#[ignore = "..."]`, or conditional `#[cfg_attr(..., ignore)]` (including nested `cfg_attr`)
/// in a Rust source file via `syn` AST parsing.
pub fn collect_ignored_fns_in_rust_src(src: &str) -> Result<Vec<String>, String> {
    fn is_ignore_path(path: &syn::Path) -> bool {
        path.is_ident("ignore")
            || path
                .segments
                .last()
                .is_some_and(|seg| seg.ident == "ignore")
    }

    fn meta_contains_ignore(meta: &syn::Meta) -> bool {
        if is_ignore_path(meta.path()) {
            return true;
        }
        if meta.path().is_ident("cfg_attr")
            && let syn::Meta::List(list) = meta
            && let Ok(nested) = list.parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            )
        {
            // First argument of `cfg_attr(pred, attr1, attr2, ...)` is the predicate; inspect all subsequent attrs.
            return nested.iter().skip(1).any(meta_contains_ignore);
        }
        false
    }

    fn has_ignore_attr(attrs: &[syn::Attribute]) -> bool {
        attrs.iter().any(|attr| meta_contains_ignore(&attr.meta))
    }

    fn walk_items(items: &[syn::Item], out: &mut Vec<String>) {
        for item in items {
            match item {
                syn::Item::Fn(f) => {
                    if has_ignore_attr(&f.attrs) {
                        out.push(f.sig.ident.to_string());
                    }
                }
                syn::Item::Mod(m) => {
                    if let Some((_, inner)) = &m.content {
                        walk_items(inner, out);
                    }
                }
                syn::Item::Impl(imp) => {
                    for impl_item in &imp.items {
                        if let syn::ImplItem::Fn(m) = impl_item
                            && has_ignore_attr(&m.attrs)
                        {
                            out.push(m.sig.ident.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let file = syn::parse_file(src)
        .map_err(|e| format!("failed to parse Rust file while scanning #[ignore]: {e}"))?;
    let mut out = Vec::new();
    walk_items(&file.items, &mut out);
    Ok(out)
}

/// Structurally verify via `syn` AST that `fn_name`'s top-level `for` loop executes
/// `required_call` unconditionally without any `continue`, `return`, `break` (including inside
/// nested loops or `let ... else` diverge blocks) and without gating `required_call` inside an
/// `if`/`match` filter (preventing silent fork/EIP/path allowlist filters under any variable name).
pub fn assert_fn_for_loop_unconditional(
    src: &str,
    fn_name: &str,
    required_call: &str,
) -> Result<(), String> {
    fn expr_has_skip_control(expr: &Expr) -> bool {
        match peel_transparent_parens(expr) {
            Expr::Continue(_) | Expr::Return(_) | Expr::Break(_) => true,
            Expr::If(ei) => {
                block_has_skip_control(&ei.then_branch)
                    || ei
                        .else_branch
                        .as_ref()
                        .is_some_and(|(_, e)| expr_has_skip_control(e))
            }
            Expr::Block(eb) => block_has_skip_control(&eb.block),
            Expr::Match(em) => em.arms.iter().any(|arm| expr_has_skip_control(&arm.body)),
            Expr::ForLoop(fl) => block_has_skip_control(&fl.body),
            Expr::While(ew) => block_has_skip_control(&ew.body),
            Expr::Loop(el) => block_has_skip_control(&el.body),
            _ => false,
        }
    }

    fn block_has_skip_control(block: &syn::Block) -> bool {
        block.stmts.iter().any(|stmt| match stmt {
            Stmt::Expr(e, _) => expr_has_skip_control(e),
            Stmt::Local(l) => l.init.as_ref().is_some_and(|i| {
                expr_has_skip_control(&i.expr)
                    || i.diverge
                        .as_ref()
                        .is_some_and(|(_, div)| expr_has_skip_control(div))
            }),
            Stmt::Item(_) | Stmt::Macro(_) => false,
        })
    }

    fn expr_is_unconditional_call(expr: &Expr, target: &str) -> bool {
        match peel_transparent_parens(expr) {
            Expr::Call(ec) => match peel_transparent_parens(&ec.func) {
                Expr::Path(ep) => ep
                    .path
                    .segments
                    .last()
                    .is_some_and(|seg| seg.ident == target),
                _ => false,
            },
            Expr::Await(ea) => expr_is_unconditional_call(&ea.base, target),
            Expr::Try(et) => expr_is_unconditional_call(&et.expr, target),
            Expr::ForLoop(fl) => block_has_unconditional_call(&fl.body, target),
            Expr::Block(eb) => block_has_unconditional_call(&eb.block, target),
            _ => false,
        }
    }

    fn block_has_unconditional_call(block: &syn::Block, target: &str) -> bool {
        block.stmts.iter().any(|stmt| match stmt {
            Stmt::Expr(e, _) => expr_is_unconditional_call(e, target),
            Stmt::Local(l) => l
                .init
                .as_ref()
                .is_some_and(|i| expr_is_unconditional_call(&i.expr, target)),
            Stmt::Item(_) | Stmt::Macro(_) => false,
        })
    }

    let fn_block = extract_unique_fn_block(src, None, fn_name)?;
    let mut for_loops = 0usize;
    for stmt in &fn_block.stmts {
        if let Stmt::Expr(e, _) = stmt
            && let Expr::ForLoop(fl) = peel_transparent_parens(e)
        {
            for_loops += 1;
            if block_has_skip_control(&fl.body) {
                return Err(format!(
                    "`{fn_name}` `for` loop contains a conditional skip (`continue`/`return`/`break`), which could silently drop test fixtures"
                ));
            }
            if !block_has_unconditional_call(&fl.body, required_call) {
                return Err(format!(
                    "`{fn_name}` `for` loop does not unconditionally invoke `{required_call}(...)` (e.g. gated behind an `if`/`match` filter)"
                ));
            }
        }
    }
    if for_loops != 1 {
        return Err(format!(
            "expected exactly 1 top-level `for` loop in `{fn_name}`, found {for_loops}"
        ));
    }
    Ok(())
}
