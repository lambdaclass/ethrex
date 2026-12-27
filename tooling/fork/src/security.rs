#![forbid(unsafe_code)]

use std::fmt;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode, Version, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::Url;

use crate::error::ForkError;

/// Default maximum JSON-RPC HTTP request body size (32 MiB).
pub const DEFAULT_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
/// Default maximum per-call / trace execution timeout (30 seconds).
pub const DEFAULT_CALL_TIMEOUT_SECS: u64 = 30;
/// Default maximum in-memory state overlay budget (4 GiB).
pub const DEFAULT_MAX_OVERLAY_BYTES: usize = 4 * 1024 * 1024 * 1024;

/// Validated `(hostname, SocketAddrs)` pair pinned into `reqwest` to prevent DNS rebinding.
pub type PinnedDns = (String, Vec<SocketAddr>);

/// Redact credentials, API-key path segments, and query parameters from a URL for safe logging.
pub fn redact_url(raw: &str) -> String {
    let Ok(parsed) = Url::parse(raw) else {
        return "[INVALID_URL]".to_string();
    };
    let scheme = parsed.scheme();
    let host = parsed.host_str().unwrap_or("unknown");
    let port_part = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
    let has_sensitive_tail =
        (parsed.path() != "" && parsed.path() != "/") || parsed.query().is_some();
    if has_sensitive_tail {
        format!("{scheme}://{host}{port_part}/[REDACTED]")
    } else {
        format!("{scheme}://{host}{port_part}")
    }
}

/// Defense-in-depth security policy for `ethrex fork`.
#[derive(Clone)]
pub struct SecurityConfig {
    pub bind_addr: SocketAddr,
    /// Optional Bearer token (`Authorization: Bearer <token>`). Required when binding
    /// non-loopback unless `allow_unauthenticated_remote` is explicitly enabled.
    pub auth_token: Option<String>,
    pub allow_unauthenticated_remote: bool,
    /// Additional allowed HTTP `Host` values (loopback hosts are always allowed).
    pub allowed_hosts: Vec<String>,
    /// Allowed browser `Origin` headers. Empty = reject all cross-origin browser requests!
    pub allowed_cors_origins: Vec<String>,
    /// Allow `anvil_reset` / `hardhat_reset` to switch to a different upstream RPC URL at runtime.
    pub allow_dynamic_fork_url: bool,
    /// Initial configured `--fork-url` (if any), always permitted on `anvil_reset`.
    pub initial_fork_url: Option<String>,
    pub max_body_bytes: usize,
    pub max_overlay_bytes: usize,
    pub call_timeout: Duration,
}

impl fmt::Debug for SecurityConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecurityConfig")
            .field("bind_addr", &self.bind_addr)
            .field(
                "auth_token",
                &self.auth_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "allow_unauthenticated_remote",
                &self.allow_unauthenticated_remote,
            )
            .field("allowed_hosts", &self.allowed_hosts)
            .field("allowed_cors_origins", &self.allowed_cors_origins)
            .field("allow_dynamic_fork_url", &self.allow_dynamic_fork_url)
            .field(
                "initial_fork_url",
                &self.initial_fork_url.as_deref().map(redact_url),
            )
            .field("max_body_bytes", &self.max_body_bytes)
            .field("max_overlay_bytes", &self.max_overlay_bytes)
            .field("call_timeout", &self.call_timeout)
            .finish()
    }
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 8545)),
            auth_token: None,
            allow_unauthenticated_remote: false,
            allowed_hosts: Vec::new(),
            allowed_cors_origins: Vec::new(),
            allow_dynamic_fork_url: false,
            initial_fork_url: None,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            max_overlay_bytes: DEFAULT_MAX_OVERLAY_BYTES,
            call_timeout: Duration::from_secs(DEFAULT_CALL_TIMEOUT_SECS),
        }
    }
}

impl SecurityConfig {
    /// Fail closed on startup if binding non-loopback without authentication.
    pub fn validate_startup(&self) -> Result<(), ForkError> {
        if !self.bind_addr.ip().is_loopback()
            && self.auth_token.is_none()
            && !self.allow_unauthenticated_remote
        {
            return Err(ForkError::SecurityBlocked(format!(
                "refusing to bind non-loopback address {} without --auth-token (pass --auth-token <SECRET> / ETHREX_FORK_AUTH_TOKEN or --insecure-allow-remote to override)",
                self.bind_addr
            )));
        }
        if let Some(ref tok) = self.auth_token
            && tok.trim().is_empty()
        {
            return Err(ForkError::SecurityBlocked(
                "auth token cannot be empty or whitespace".to_string(),
            ));
        }
        Ok(())
    }

    /// Check whether an HTTP `Host` header is allowed (defeats DNS rebinding attacks).
    pub fn is_host_allowed(&self, host_header: &str) -> bool {
        if host_header.is_empty()
            || host_header
                .bytes()
                .any(|b| b.is_ascii_control() || b == b' ' || b == b'\t' || b == b'@')
        {
            return false;
        }
        let bare = strip_host_port(host_header)
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if matches!(bare.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]") {
            return true;
        }
        if bare == self.bind_addr.ip().to_string().to_ascii_lowercase() {
            return true;
        }
        self.allowed_hosts
            .iter()
            .any(|h| h == "*" || h.trim_end_matches('.').eq_ignore_ascii_case(&bare))
    }

    /// Check whether a browser `Origin` header is allowed (defeats localhost CSRF).
    pub fn is_origin_allowed(&self, origin: &str) -> bool {
        self.allowed_cors_origins
            .iter()
            .any(|o| o == "*" || o.eq_ignore_ascii_case(origin))
    }

    /// Strictly constant-time Bearer token comparison (fixed-size SHA-256 digests eliminate
    /// token-length timing side channels).
    pub fn check_bearer_auth(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = self.auth_token.as_deref() else {
            return true;
        };
        let mut auth_headers = headers.get_all(header::AUTHORIZATION).iter();
        let Some(first) = auth_headers.next() else {
            return false;
        };
        // Reject ambiguous duplicate Authorization headers.
        if auth_headers.next().is_some() {
            return false;
        }
        let Ok(auth_val) = first.to_str() else {
            return false;
        };
        let Some(provided) = auth_val.strip_prefix("Bearer ") else {
            return false;
        };
        let provided_digest = Sha256::digest(provided.as_bytes());
        let expected_digest = Sha256::digest(expected.as_bytes());
        provided_digest
            .as_slice()
            .ct_eq(expected_digest.as_slice())
            .into()
    }

    /// SSRF guard for runtime `anvil_reset` / `hardhat_reset` upstream URL changes.
    ///
    /// Returns `(parsed_url, pinned_dns)` where `pinned_dns` is `Some((host, addrs))` for dynamic
    /// URLs so the HTTP client pins to the exact validated IP addresses (eliminating DNS rebinding
    /// TOCTOU between validation and connection!).
    pub fn validate_reset_fork_url(
        &self,
        requested: &str,
    ) -> Result<(Url, Option<PinnedDns>), ForkError> {
        let parsed = parse_http_rpc_url(requested)?;

        // Exact match with the startup --fork-url is always permitted.
        if self
            .initial_fork_url
            .as_deref()
            .is_some_and(|init| init == requested)
        {
            return Ok((parsed, None));
        }

        if !self.allow_dynamic_fork_url {
            return Err(ForkError::SecurityBlocked(
                "runtime fork URL switching via anvil_reset is disabled by security policy (start with --allow-dynamic-fork-url to permit)".to_string(),
            ));
        }

        let pinned = validate_public_ssrf_target(&parsed, true)?;
        Ok((parsed, pinned))
    }
}

/// Parse and verify that an upstream fork RPC URL uses only `http` or `https` and has a host.
pub fn parse_http_rpc_url(requested: &str) -> Result<Url, ForkError> {
    let parsed = Url::parse(requested)
        .map_err(|e| ForkError::InvalidParams(format!("invalid fork URL: {e}")))?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ForkError::SecurityBlocked(format!(
            "unsupported fork URL scheme '{}' (only http/https permitted)",
            parsed.scheme()
        )));
    }
    if parsed.host_str().is_none() {
        return Err(ForkError::InvalidParams(
            "fork URL is missing a host".to_string(),
        ));
    }
    Ok(parsed)
}

/// Validate a URL against SSRF targets (loopback, RFC1918, cloud metadata, CGNAT, IPv4-mapped IPv6,
/// multicast, reserved). When `resolve_dns` is true, resolves hostnames and returns the validated
/// `(host, SocketAddrs)` for DNS-pinning in `reqwest` to eliminate DNS-rebinding TOCTOU.
pub fn validate_public_ssrf_target(
    parsed: &Url,
    resolve_dns: bool,
) -> Result<Option<PinnedDns>, ForkError> {
    let host_str = parsed
        .host_str()
        .ok_or_else(|| ForkError::InvalidParams("fork URL missing host".into()))?;
    let trimmed_host = host_str.trim_matches(['[', ']']);
    let lower = trimmed_host.trim_end_matches('.').to_ascii_lowercase();

    if lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "metadata.google.internal"
        || lower.ends_with(".internal")
        || lower.ends_with(".local")
    {
        return Err(ForkError::SecurityBlocked(format!(
            "SSRF policy blocked restricted fork URL host '{trimmed_host}'"
        )));
    }

    if let Ok(ip) = trimmed_host.parse::<IpAddr>() {
        if is_restricted_ssrf_ip(ip) {
            return Err(ForkError::SecurityBlocked(format!(
                "SSRF policy blocked restricted IP address {ip}"
            )));
        }
        let port = parsed.port_or_known_default().unwrap_or(80);
        return Ok(Some((
            trimmed_host.to_string(),
            vec![SocketAddr::new(ip, port)],
        )));
    }

    if !resolve_dns {
        return Ok(None);
    }

    let port = parsed.port_or_known_default().unwrap_or(80);
    let resolved: Vec<SocketAddr> = (trimmed_host, port)
        .to_socket_addrs()
        .map_err(|e| {
            ForkError::UpstreamRpc(format!("DNS resolution failed for '{trimmed_host}': {e}"))
        })?
        .collect();
    if resolved.is_empty() {
        return Err(ForkError::SecurityBlocked(format!(
            "SSRF policy blocked host '{trimmed_host}': resolved to zero addresses"
        )));
    }
    for sa in &resolved {
        if is_restricted_ssrf_ip(sa.ip()) {
            return Err(ForkError::SecurityBlocked(format!(
                "SSRF policy blocked host '{trimmed_host}' resolving to restricted IP {}",
                sa.ip()
            )));
        }
    }
    Ok(Some((trimmed_host.to_string(), resolved)))
}

fn strip_host_port(host: &str) -> &str {
    let trimmed = host.trim();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        return &rest[..end];
    }
    match trimmed.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => trimmed,
    }
}

/// Comprehensive SSRF IP blocklist covering IPv4, IPv6, and IPv4-mapped IPv6 (`::ffff:x.x.x.x`).
pub fn is_restricted_ssrf_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback() // 127.0.0.0/8
                || v4.is_link_local() // 169.254.0.0/16 (AWS/GCP/Azure metadata)
                || v4.is_private() // 10/8, 172.16/12, 192.168/16
                || v4.is_unspecified() // 0.0.0.0/8
                || v4.is_broadcast() // 255.255.255.255
                || v4.is_multicast() // 224.0.0.0/4
                || o[0] == 0 // entire 0.0.0.0/8 "this network"
                || (o[0] == 100 && (o[1] & 0b1100_0000) == 64) // CGNAT 100.64.0.0/10 (Tailscale/ISP)
                || (o[0] == 192 && o[1] == 0 && o[2] == 0) // 192.0.0.0/24 IETF protocol
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19)) // 198.18.0.0/15 benchmarking
                || o[0] >= 240 // 240.0.0.0/4 reserved
        }
        IpAddr::V6(v6) => {
            // Unwrap IPv4-mapped IPv6 (e.g. ::ffff:127.0.0.1, ::ffff:169.254.169.254)!
            if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                return is_restricted_ssrf_ip(IpAddr::V4(mapped_v4));
            }
            let seg = v6.segments();
            v6.is_loopback() // ::1
                || v6.is_unspecified() // ::
                || v6.is_multicast() // ff00::/8
                || (seg[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (seg[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                || (seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0) // NAT64 64:ff9b::/96
                || (seg[0] == 0x2001 && seg[1] == 0x0db8) // documentation 2001:db8::/32
                || (seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0) // deprecated IPv4-compatible ::/96
        }
    }
}

/// Axum middleware enforcing DNS-rebinding Host allowlist, strict CORS, and Bearer auth.
pub async fn security_middleware(
    State(cfg): State<Arc<SecurityConfig>>,
    req: Request,
    next: Next,
) -> Response {
    // 1. Strict Host header check (DNS rebinding defense):
    //    - Reject multiple Host headers (request smuggling / parser discrepancy)
    //    - Reject non-UTF-8 Host headers
    //    - Require Host header on HTTP/1.1+ (fail closed instead of bypassing when absent!)
    let host_headers: Vec<_> = req.headers().get_all(header::HOST).iter().collect();
    if host_headers.len() > 1 {
        return (
            StatusCode::BAD_REQUEST,
            "Multiple Host headers are forbidden",
        )
            .into_response();
    }
    match host_headers.first() {
        Some(hv) => match hv.to_str() {
            Ok(host_val) if cfg.is_host_allowed(host_val) => {}
            Ok(host_val) => {
                return (
                    StatusCode::FORBIDDEN,
                    format!("Forbidden Host header '{host_val}' (DNS rebinding protection)"),
                )
                    .into_response();
            }
            Err(_) => {
                return (
                    StatusCode::FORBIDDEN,
                    "Forbidden non-UTF-8 Host header (DNS rebinding protection)",
                )
                    .into_response();
            }
        },
        None => {
            if req.version() >= Version::HTTP_11 {
                return (
                    StatusCode::FORBIDDEN,
                    "Missing Host header (DNS rebinding protection)",
                )
                    .into_response();
            }
            // Even on HTTP/1.0, check URI authority if present; otherwise reject to fail closed!
            if let Some(auth) = req.uri().authority() {
                if !cfg.is_host_allowed(auth.as_str()) {
                    return (
                        StatusCode::FORBIDDEN,
                        "Forbidden authority (DNS rebinding protection)",
                    )
                        .into_response();
                }
            } else {
                return (
                    StatusCode::FORBIDDEN,
                    "Missing Host header (DNS rebinding protection)",
                )
                    .into_response();
            }
        }
    }

    // 2. Strict Origin header check (browser localhost CSRF / Cross-Site WebSocket Hijacking defense):
    //    - Reject duplicate or non-UTF-8 Origin headers
    let origin_headers: Vec<_> = req.headers().get_all(header::ORIGIN).iter().collect();
    if origin_headers.len() > 1 {
        return (
            StatusCode::FORBIDDEN,
            "Multiple Origin headers are forbidden (strict CORS protection)",
        )
            .into_response();
    }
    let origin = match origin_headers.first() {
        Some(ov) => match ov.to_str() {
            Ok(s) => Some(s.to_string()),
            Err(_) => {
                return (
                    StatusCode::FORBIDDEN,
                    "Forbidden non-UTF-8 Origin header (strict CORS protection)",
                )
                    .into_response();
            }
        },
        None => None,
    };

    if let Some(ref orig) = origin {
        if !cfg.is_origin_allowed(orig) {
            return (
                StatusCode::FORBIDDEN,
                format!("Forbidden Origin '{orig}' (strict CORS protection)"),
            )
                .into_response();
        }
        if req.method() == axum::http::Method::OPTIONS {
            let mut resp = StatusCode::NO_CONTENT.into_response();
            if let Ok(hv) = orig.parse() {
                resp.headers_mut()
                    .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
            }
            resp.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                "POST, GET, OPTIONS".parse().expect("static header"),
            );
            resp.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                "Content-Type, Authorization"
                    .parse()
                    .expect("static header"),
            );
            return resp;
        }
    }

    // 3. Constant-time SHA-256 Bearer token check (when configured)
    if !cfg.check_bearer_auth(req.headers()) {
        return (
            StatusCode::UNAUTHORIZED,
            "Unauthorized: invalid Bearer token",
        )
            .into_response();
    }

    let mut resp = next.run(req).await;
    if let Some(orig) = origin
        && let Ok(hv) = orig.parse()
    {
        resp.headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, hv);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_unauthenticated_non_loopback_bind() {
        let mut cfg = SecurityConfig {
            bind_addr: SocketAddr::from(([0, 0, 0, 0], 8545)),
            ..Default::default()
        };
        assert!(matches!(
            cfg.validate_startup(),
            Err(ForkError::SecurityBlocked(_))
        ));
        cfg.auth_token = Some("super-secret-token".into());
        assert!(cfg.validate_startup().is_ok());
        // Debug formatting must never leak auth_token!
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-token"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn blocks_dns_rebinding_and_ssrf_pivots() {
        let mut cfg = SecurityConfig::default();
        assert!(cfg.is_host_allowed("127.0.0.1:8545"));
        assert!(cfg.is_host_allowed("localhost:8545"));
        assert!(cfg.is_host_allowed("localhost.:8545"));
        assert!(!cfg.is_host_allowed("evil.attacker.com:8545"));
        assert!(!cfg.is_host_allowed("127.0.0.1@evil.com"));
        assert!(!cfg.is_host_allowed(""));

        // Dynamic fork URL disabled by default
        assert!(matches!(
            cfg.validate_reset_fork_url("https://eth.llamarpc.com"),
            Err(ForkError::SecurityBlocked(_))
        ));

        // Even when enabled, AWS metadata / loopback / RFC1918 / IPv4-mapped IPv6 / CGNAT are blocked
        cfg.allow_dynamic_fork_url = true;
        for blocked in [
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:8551",
            "http://[::ffff:127.0.0.1]:8551/",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://[::ffff:10.0.0.1]/",
            "http://100.64.0.1:8545/",
            "http://0.0.0.0:8545/",
            "http://224.0.0.1:8545/",
            "http://metadata.google.internal/",
            "file:///etc/passwd",
        ] {
            assert!(
                matches!(
                    cfg.validate_reset_fork_url(blocked),
                    Err(ForkError::SecurityBlocked(_))
                ),
                "expected SSRF block for {blocked}"
            );
        }

        // Public literal IP is allowed without needing live external DNS in tests
        let (url, pinned) = cfg
            .validate_reset_fork_url("https://1.1.1.1:443/rpc")
            .expect("public literal IP allowed");
        assert_eq!(url.host_str(), Some("1.1.1.1"));
        assert!(pinned.is_some());

        // URL redaction strips API keys & credentials
        let redacted =
            redact_url("https://user:pass@eth-mainnet.g.alchemy.com/v2/my_secret_key?k=1");
        assert!(!redacted.contains("my_secret_key"));
        assert!(!redacted.contains("pass"));
        assert_eq!(redacted, "https://eth-mainnet.g.alchemy.com/[REDACTED]");
    }
}
