//! Origin defence for state-changing requests (S-09, issue #35).
//!
//! Adapted from Hal0's pre-auth `Origin` defence
//! (`api/auth.py:786-856,1347-1381` at the pinned Hal0 commit):
//! the check runs inside the crate-root `require_auth`
//! middleware BEFORE both the loopback bypass and the
//! credential check, at every bind posture, so a cross-origin
//! browser probe learns nothing about credential validity
//! (it receives `403`, never `401`) and a page on another
//! origin cannot drive the loopback daemon through a victim
//! browser (the classic DNS-rebinding/`CSRF` vector: the
//! daemon is on loopback, the attacking page is not, but the
//! browser happily POSTs across origins with `Origin` set).
//!
//! # Decisions (S-09)
//!
//! * Ordering: `Origin` first, credentials second. Inside
//!   `require_auth` the sequence is route classification →
//!   this check (for non-`Public` classes) → loopback bypass →
//!   bearer credential. The loopback bypass therefore does
//!   NOT exempt a request from the `Origin` check.
//! * Methods: state-changing methods (`POST`/`PUT`/`PATCH`/
//!   `DELETE`) are always checked, and sensitive GET/HEAD reads
//!   (management classes, including `/metrics` and `/api/v1/*`)
//!   are checked `#268`. Safe public/inference reads stay exempt
//!   (a cross-origin `GET` still needs its ordinary credential on
//!   a LAN bind); `OPTIONS` is exempt because preflight is not
//!   state-changing and has its own `Origin` semantics (this
//!   gateway registers no `CORS` handling today; an `OPTIONS` on a
//!   protected path still requires a credential on a LAN bind
//!   under the pre-existing auth layer, then answers `405`).
//! * `Host` validation (`#268`): every credential-required request
//!   must carry a syntactically valid single `Host`/`:authority`
//!   header naming a trusted authority. Trusted means: loopback IP
//!   literals (`127.0.0.0/8`, `::1`) or `localhost` for loopback and
//!   wildcard binds; any IP literal for wildcard binds; the exact
//!   bind IP for concrete non-loopback binds; or any host listed in
//!   `STRIXD_ALLOWED_ORIGINS`. DNS-rebinding requests with a foreign
//!   `Host` fail closed with `403 host_forbidden` before credential
//!   handling, independent of `Origin`.
//! * Scope: the check applies when the route classifies as
//!   non-`Public` (checked by class, reused via
//!   `classify_route`, never a second path table). There are
//!   no state-changing `Public` API routes today: the SPA
//!   fallback answers non-`GET` with `404` outside the auth
//!   layers, and `GET /api/v1/auth/status` is public-by-`GET`.
//! * No `Origin` header (curl, scripts, non-browser clients)
//!   is unaffected on every bind and method.
//! * A present `Origin` is allowed iff it is allowlisted
//!   (see [`OriginPolicy`]) OR same-host. Same-host compares
//!   the `Origin` authority with the `Host` header authority
//!   case-insensitively (scheme-insensitive in the sense
//!   that a missing `Host` port takes the `Origin` scheme's
//!   default, so `https://h` matches `Host: h:443` and
//!   `Host: h`), with default-port normalization
//!   (`http` ⇔ `80`, `https` ⇔ `443`).
//! * Rebinding exclusion (Hal0 `auth.py:807-811`): the
//!   same-host shortcut is taken ONLY for IP-literal hosts
//!   (`127.0.0.1`, `[::1]`, LAN addresses). A DNS-name `Host`
//!   never takes the same-host path: under rebinding the
//!   attacker controls DNS, so a DNS-name `Origin`/`Host`
//!   pair proves nothing. DNS-name origins (including
//!   `localhost` dev origins and the embedded `WebUI` served
//!   under a hostname) must be listed explicitly in
//!   `STRIXD_ALLOWED_ORIGINS`.
//! * Malformed `Origin` fails closed for state-changing
//!   methods: unparseable values, multiple `Origin` headers,
//!   non-UTF8 values, `null` (sandboxed iframe/`file:`), and
//!   values carrying userinfo, a path beyond `/`, a query or
//!   a fragment are rejected without panicking. Parsing is
//!   structural round-trip: scheme `http`/`https`, a present
//!   host, and an authority-only remainder (one optional
//!   trailing `/`), normalized (lowercased scheme/host,
//!   effective port) and compared semantically.
//! * The `403` body never echoes the raw `Origin` value; the
//!   rejection is logged with a truncated, control-stripped
//!   rendering (see [`sanitize_origin_for_log`]).
//!
//! # Future `WebSocket` upgrades (S-41)
//!
//! No `WS` upgrade path exists yet. A browser `WS` handshake
//! is a `GET`, which the method wrapper
//! ([`origin_allowed`]/[`OriginPolicy::allows`]) exempts —
//! so the upgrade handler must call the method-agnostic core
//! [`OriginPolicy::origin_permitted`] itself (absent
//! `Origin` ⇒ allow; present `Origin` ⇒ allowlisted or
//! IP-literal same-host) instead of the method wrapper. The
//! unit tests cover this WS-shaped handshake explicitly.

use std::net::{IpAddr, SocketAddr};

use axum::http::header;
use axum::http::{HeaderMap, Method};

use crate::GatewayError;

/// Environment variable carrying the comma-separated `Origin`
/// allowlist (`scheme://host[:port]` entries).
pub const ALLOWED_ORIGINS_ENV: &str = "STRIXD_ALLOWED_ORIGINS";

/// URL scheme of a parsed origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Scheme {
    Http,
    Https,
}

impl Scheme {
    fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }
}

/// A parsed origin (or allowlist entry) in normalized form:
/// lowercased scheme, canonical lowercased host (IP literals
/// without brackets, via [`std::net::IpAddr`]), and the
/// *effective* port (explicit, else the scheme default).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ParsedOrigin {
    scheme: Scheme,
    host: String,
    port: u16,
}

/// The `Origin` allowlist from `STRIXD_ALLOWED_ORIGINS`
/// (S-09), carried on [`crate::GatewayState`].
///
/// An entry matches a request `Origin` when scheme, host and
/// effective port all match after normalization, so an
/// allowlist entry `https://example.com` also admits an
/// `Origin: https://example.com:443` and vice versa.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OriginPolicy {
    allowed: Vec<ParsedOrigin>,
}

impl OriginPolicy {
    /// Whether `origin` is on the allowlist (normalized
    /// scheme/host/effective-port equality).
    fn contains(&self, origin: &ParsedOrigin) -> bool {
        self.allowed.iter().any(|entry| entry == origin)
    }

    /// Method-agnostic core check (the future `WS` path, see
    /// the module docs): no `Origin` ⇒ allowed; a present
    /// `Origin` ⇒ allowed iff allowlisted or IP-literal
    /// same-host against `host` (the single `Host` header
    /// value, or the `:authority` fallback). Malformed
    /// present values are rejected.
    #[must_use]
    pub fn origin_permitted(&self, origin: Option<&str>, host: Option<&str>) -> bool {
        let Some(raw) = origin else {
            return true;
        };
        match parse_origin(raw) {
            Ok(parsed) => self.contains(&parsed) || same_host_ip_literal(&parsed, host),
            Err(_reason) => false,
        }
    }

    /// `HeaderMap` form of [`Self::origin_permitted`] when the
    /// caller has already decided the request needs the Origin
    /// check: multiple `Origin` headers or a non-UTF8 value fail
    /// closed; multiple `Host` headers (or a non-UTF8 one) leave
    /// only the allowlist path. `uri_authority` is the HTTP/2
    /// `:authority` fallback used when no `Host` header is
    /// present.
    #[must_use]
    pub(crate) fn allows_origin_headers(
        &self,
        origin_checked: bool,
        headers: &HeaderMap,
        uri_authority: Option<&str>,
    ) -> bool {
        if !origin_checked {
            return true;
        }
        let mut origins = headers.get_all(header::ORIGIN).iter();
        let Some(first) = origins.next() else {
            return true;
        };
        if origins.next().is_some() {
            return false;
        }
        let Ok(origin) = first.to_str() else {
            return false;
        };
        let host = single_header_value(headers, header::HOST).or(uri_authority);
        self.origin_permitted(Some(origin), host)
    }

    /// `HeaderMap` form of [`Self::origin_permitted`] for the
    /// `require_auth` middleware: state-changing methods require a
    /// present `Origin` to be permitted; other methods pass here
    /// (sensitive reads are routed through
    /// [`Self::allows_origin_headers`] with `origin_checked = true`).
    #[must_use]
    pub(crate) fn allows_with_host_fallback(
        &self,
        method: &Method,
        headers: &HeaderMap,
        uri_authority: Option<&str>,
    ) -> bool {
        self.allows_origin_headers(is_state_changing(method), headers, uri_authority)
    }

    fn trusts_host_name(&self, host: &str) -> bool {
        self.allowed.iter().any(|entry| entry.host == host)
    }

    /// Whether a request with `method`/`headers` passes the
    /// `Origin` check: exempt methods always pass; for
    /// state-changing methods a present `Origin` must be
    /// permitted (see [`Self::origin_permitted`]).
    #[must_use]
    pub fn allows(&self, method: &Method, headers: &HeaderMap) -> bool {
        self.allows_with_host_fallback(method, headers, None)
    }
}

/// Whether `method` is state-changing for the `Origin` check
/// (`POST`/`PUT`/`PATCH`/`DELETE`; `GET`/`HEAD`/`OPTIONS`
/// exempt — see the module docs).
#[must_use]
pub fn is_state_changing(method: &Method) -> bool {
    matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

/// Method-aware `Origin` check over already-extracted values:
/// `origin` is the single `Origin` header value (`None` when
/// absent), `host` the single `Host` value (or `:authority`
/// fallback), `allowlist` the configured [`OriginPolicy`].
/// Exempt methods pass unconditionally; state-changing
/// methods delegate to the method-agnostic core
/// [`OriginPolicy::origin_permitted`], which the future `WS`
/// upgrade path (S-41) must call directly for its `GET`
/// handshake.
#[must_use]
pub fn origin_allowed(
    method: &Method,
    origin: Option<&str>,
    host: Option<&str>,
    allowlist: &OriginPolicy,
) -> bool {
    if !is_state_changing(method) {
        return true;
    }
    allowlist.origin_permitted(origin, host)
}

/// Parses the `STRIXD_ALLOWED_ORIGINS` value into an
/// [`OriginPolicy`]: comma-separated `scheme://host[:port]`
/// entries, trimmed, empty entries skipped (trailing commas
/// tolerated, matching `parse_env_api_keys`).
///
/// # Errors
///
/// Fails loud ([`GatewayError::InvalidConfig`]) on the first
/// invalid non-empty entry: a typo'd allowlist entry that was
/// silently skipped would be a silent hole in the defence,
/// so a bad value refuses to boot instead. This is the
/// boot-time failure mode for the CLI `serve` arm (via
/// `env_gateway_config`).
pub fn parse_allowed_origins(value: Option<&str>) -> Result<OriginPolicy, GatewayError> {
    let mut policy = OriginPolicy::default();
    let Some(value) = value else {
        return Ok(policy);
    };
    for entry in value.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let parsed = parse_origin(entry).map_err(|reason| {
            GatewayError::InvalidConfig(format!(
                "invalid {ALLOWED_ORIGINS_ENV} entry {entry:?}: {reason}"
            ))
        })?;
        if !policy.contains(&parsed) {
            policy.allowed.push(parsed);
        }
    }
    Ok(policy)
}

/// Renders an untrusted `Origin` value for a log line:
/// control characters replaced, truncated to 64 chars. The
/// `403` response body never carries the raw value (see the
/// module docs); this exists only for the server log.
#[must_use]
pub(crate) fn sanitize_origin_for_log(raw: &str) -> String {
    raw.chars()
        .take(64)
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect()
}

/// Log rendering of the `Origin` header(s) in `headers`:
/// the sanitized single value, or a static descriptor for
/// the absent/multiple/non-UTF8 cases.
#[must_use]
pub(crate) fn origin_header_for_log(headers: &HeaderMap) -> String {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(first) = origins.next() else {
        return "<absent>".to_string();
    };
    if origins.next().is_some() {
        return "<multiple>".to_string();
    }
    match first.to_str() {
        Ok(value) => sanitize_origin_for_log(value),
        Err(_error) => "<non-utf8>".to_string(),
    }
}

fn single_header_value(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return None;
    }
    first.to_str().ok()
}

/// Same-host test with the rebinding exclusion: the host must
/// match the `Origin` host and effective port, and BOTH must
/// be IP literals (the parsed origin host is checked; the
/// `Host` header host is string-compared after the same
/// normalization, so a DNS name cannot alias an IP literal).
fn same_host_ip_literal(origin: &ParsedOrigin, host: Option<&str>) -> bool {
    if origin.host.parse::<std::net::IpAddr>().is_err() {
        return false;
    }
    let Some(host) = host else {
        return false;
    };
    let Ok((host_name, host_port)) = parse_host_header(host) else {
        return false;
    };
    // A missing `Host` port takes the `Origin` scheme's
    // default (the request scheme is not otherwise known);
    // an explicit port must equal the effective origin port.
    let host_effective_port = host_port.unwrap_or_else(|| origin.scheme.default_port());
    host_name == origin.host && host_effective_port == origin.port
}

fn parse_port(raw: &str) -> Result<u16, &'static str> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("port must be decimal digits");
    }
    let parsed: u32 = raw.parse().map_err(|_error| "port out of range")?;
    if parsed == 0 || parsed > u32::from(u16::MAX) {
        return Err("port out of range");
    }
    u16::try_from(parsed).map_err(|_error| "port out of range")
}

/// Splits an authority into `(host, explicit port digits)`.
/// Bracketed hosts keep their brackets here; bare values
/// with more than one `:` are rejected (a bare IPv6 literal
/// is not a valid authority).
fn split_authority(authority: &str) -> Result<(&str, Option<&str>), &'static str> {
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']').ok_or("unterminated bracketed host")?;
        let host = &authority[..close + 2];
        let remainder = &rest[close + 1..];
        if remainder.is_empty() {
            return Ok((host, None));
        }
        let port = remainder
            .strip_prefix(':')
            .ok_or("unexpected suffix after bracketed host")?;
        return Ok((host, Some(port)));
    }
    if authority.matches(':').count() > 1 {
        return Err("too many colons in authority");
    }
    match authority.split_once(':') {
        Some((host, port)) => Ok((host, Some(port))),
        None => Ok((authority, None)),
    }
}

/// Normalizes a host: bracketed values must be IPv6 literals;
/// bare values canonicalize via [`std::net::IpAddr`] when
/// they parse as one, else must be a syntactically valid DNS
/// name (ASCII, non-empty labels, no leading/trailing `-`).
fn normalize_host(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() {
        return Err("host is empty");
    }
    if let Some(inner) = raw
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        let addr: std::net::IpAddr = inner.parse().map_err(|_error| "invalid IP literal")?;
        return match addr {
            std::net::IpAddr::V6(_) => Ok(addr.to_string()),
            std::net::IpAddr::V4(_) => Err("bracketed host must be an IPv6 literal"),
        };
    }
    if let Ok(addr) = raw.parse::<std::net::IpAddr>() {
        return Ok(addr.to_string());
    }
    let host = raw.to_ascii_lowercase();
    if host.len() > 253 || !host.is_ascii() {
        return Err("invalid host");
    }
    for label in host.split('.') {
        let valid_label = !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
        if !valid_label {
            return Err("invalid host label");
        }
    }
    Ok(host)
}

/// Parses an `Origin` header value (or an allowlist entry)
/// under the strict structural rules in the module docs.
fn parse_origin(value: &str) -> Result<ParsedOrigin, &'static str> {
    if value
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err("origin contains whitespace or control characters");
    }
    let (scheme_raw, rest) = value.split_once("://").ok_or("missing scheme")?;
    let scheme = if scheme_raw.eq_ignore_ascii_case("http") {
        Scheme::Http
    } else if scheme_raw.eq_ignore_ascii_case("https") {
        Scheme::Https
    } else {
        return Err("scheme must be http or https");
    };
    if rest.is_empty() || rest.contains(['?', '#']) {
        return Err("origin must not carry a query or fragment");
    }
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, Some(path)),
        None => (rest, None),
    };
    // One optional trailing "/" (empty path remainder) only.
    if path.is_some_and(|path| !path.is_empty()) {
        return Err("origin must not carry a path");
    }
    if authority.contains('@') {
        return Err("origin must not carry userinfo");
    }
    let (host_raw, port_raw) = split_authority(authority)?;
    let host = normalize_host(host_raw)?;
    let port = match port_raw {
        Some(raw) => parse_port(raw)?,
        None => scheme.default_port(),
    };
    Ok(ParsedOrigin { scheme, host, port })
}

/// Parses a `Host` header value into `(normalized host,
/// explicit port)`.
fn parse_host_header(value: &str) -> Result<(String, Option<u16>), &'static str> {
    if value.is_empty()
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        || value.contains(['/', '?', '#', '@'])
    {
        return Err("invalid Host header");
    }
    let (host_raw, port_raw) = split_authority(value)?;
    let host = normalize_host(host_raw)?;
    let port = match port_raw {
        Some(raw) => Some(parse_port(raw)?),
        None => None,
    };
    Ok((host, port))
}

/// Validates the request `Host` (or HTTP/2 `:authority`) against
/// the bind posture and trusted host set (`#268`). Multiple/missing/
/// non-UTF8/malformed Host headers fail closed. Loopback (`localhost`
/// and loopback IP literals) is trusted on loopback and wildcard
/// binds; wildcard binds trust any IP literal; concrete non-loopback
/// binds trust only their own IP; hosts from
/// `STRIXD_ALLOWED_ORIGINS` are always trusted.
pub(crate) fn request_host_allowed(
    bind: &SocketAddr,
    policy: &OriginPolicy,
    headers: &HeaderMap,
    uri_authority: Option<&str>,
) -> bool {
    let mut hosts = headers.get_all(header::HOST).iter();
    let raw = match hosts.next() {
        Some(first) => {
            if hosts.next().is_some() {
                return false;
            }
            match first.to_str() {
                Ok(value) => Some(value),
                Err(_) => return false,
            }
        }
        None => uri_authority,
    };
    let Some(raw) = raw else {
        return false;
    };
    let Ok((host, _port)) = parse_host_header(raw) else {
        return false;
    };
    if policy.trusts_host_name(&host) {
        return true;
    }
    let loopback_name =
        host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    let bind_ip = bind.ip();
    if bind_ip.is_loopback() {
        return loopback_name;
    }
    if bind_ip.is_unspecified() {
        return loopback_name || host.parse::<IpAddr>().is_ok();
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip == bind_ip)
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderName, HeaderValue};

    use super::*;

    fn policy(value: Option<&str>) -> OriginPolicy {
        parse_allowed_origins(value).expect("test allowlist parses")
    }

    #[test]
    fn state_changing_method_matrix() {
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            assert!(is_state_changing(&method), "{method}");
        }
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            assert!(!is_state_changing(&method), "{method}");
        }
    }

    #[test]
    fn absent_origin_always_allowed() {
        let allowlist = OriginPolicy::default();
        for method in [Method::GET, Method::POST, Method::DELETE] {
            assert!(origin_allowed(&method, None, None, &allowlist));
            assert!(allowlist.origin_permitted(None, None));
        }
    }

    #[test]
    fn cross_origin_state_changing_rejected_exempt_methods_allowed() {
        let allowlist = OriginPolicy::default();
        let origin = Some("https://attacker.example");
        let host = Some("127.0.0.1:8080");
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            assert!(
                !origin_allowed(&method, origin, host, &allowlist),
                "{method} must be Origin-checked"
            );
        }
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            assert!(
                origin_allowed(&method, origin, host, &allowlist),
                "{method} is exempt from the Origin check"
            );
        }
        // The method-agnostic core rejects regardless of method:
        // this is what a future WS upgrade (a GET handshake)
        // must call (see the module docs, S-41).
        assert!(!allowlist.origin_permitted(origin, host));
    }

    #[test]
    fn ip_literal_same_host_passes_with_port_normalization() {
        let allowlist = OriginPolicy::default();
        // Explicit matching ports.
        assert!(allowlist.origin_permitted(Some("http://127.0.0.1:8080"), Some("127.0.0.1:8080")));
        // Default-port normalization both ways.
        assert!(allowlist.origin_permitted(Some("https://127.0.0.1"), Some("127.0.0.1:443")));
        assert!(allowlist.origin_permitted(Some("https://127.0.0.1:443"), Some("127.0.0.1")));
        assert!(allowlist.origin_permitted(Some("http://127.0.0.1"), Some("127.0.0.1:80")));
        // IPv6 literal, bracketed on the wire both sides.
        assert!(allowlist.origin_permitted(Some("http://[::1]:8080"), Some("[::1]:8080")));
        // One optional trailing slash on the Origin.
        assert!(allowlist.origin_permitted(Some("http://127.0.0.1:8080/"), Some("127.0.0.1:8080")));
        // Case-insensitive host comparison.
        assert!(allowlist.origin_permitted(Some("http://127.0.0.1:8080"), Some("127.0.0.1:8080")));
        // Wrong port, wrong host, missing host: no shortcut.
        assert!(!allowlist.origin_permitted(Some("http://127.0.0.1:9999"), Some("127.0.0.1:8080")));
        assert!(!allowlist.origin_permitted(Some("http://127.0.0.2:8080"), Some("127.0.0.1:8080")));
        assert!(!allowlist.origin_permitted(Some("http://127.0.0.1:8080"), None));
        // Scheme mismatch falls out of the effective ports:
        // https origin (443) vs explicit :80 Host.
        assert!(!allowlist.origin_permitted(Some("https://127.0.0.1"), Some("127.0.0.1:80")));
    }

    #[test]
    fn dns_name_same_host_never_takes_shortcut_rebinding() {
        // Hal0 rebinding exclusion: a DNS-name Origin/Host
        // pair proves nothing (the attacker controls DNS),
        // even when they match byte for byte.
        let allowlist = OriginPolicy::default();
        assert!(
            !allowlist
                .origin_permitted(Some("http://evil.example:8080"), Some("evil.example:8080"))
        );
        assert!(!allowlist.origin_permitted(Some("http://localhost:8080"), Some("localhost:8080")));
        // Explicitly allowlisted DNS origins pass.
        let allowlist = policy(Some("http://localhost:8080, https://ui.example.com"));
        assert!(allowlist.origin_permitted(Some("http://localhost:8080"), Some("localhost:8080")));
        assert!(allowlist.origin_permitted(
            Some("https://ui.example.com"),
            Some("anything.invalid:1234")
        ));
    }

    #[test]
    fn allowlist_matching_uses_effective_port_and_case() {
        let allowlist = policy(Some("https://Example.COM, http://127.0.0.1:9999"));
        assert!(allowlist.origin_permitted(Some("https://example.com:443"), None));
        assert!(allowlist.origin_permitted(Some("HTTPS://EXAMPLE.COM:443"), None));
        assert!(!allowlist.origin_permitted(Some("http://example.com:443"), None));
        assert!(!allowlist.origin_permitted(Some("https://example.com:8443"), None));
        assert!(!allowlist.origin_permitted(Some("https://sub.example.com"), None));
    }

    #[test]
    fn malformed_origins_fail_closed() {
        let allowlist = OriginPolicy::default();
        for raw in [
            "null",
            "",
            "   ",
            "https://",
            "://127.0.0.1:8080",
            "ftp://127.0.0.1:8080",
            "https://127.0.0.1:8080/path",
            "https://127.0.0.1:8080//",
            "https://127.0.0.1:8080?q=1",
            "https://127.0.0.1:8080#frag",
            "https://user@127.0.0.1:8080",
            "https://user:pass@127.0.0.1:8080",
            "https://127.0.0.1:0",
            "https://127.0.0.1:65536",
            "https://127.0.0.1:",
            "https://127.0.0.1:8o8o",
            "https://::1:8080",
            "https://[::1:8080",
            " https://127.0.0.1:8080",
            "https://127.0.0.1:8080 ",
            "https://exa mple.com",
            "https://-bad-.example.com",
        ] {
            assert!(
                !allowlist.origin_permitted(Some(raw), Some("127.0.0.1:8080")),
                "malformed origin must reject: {raw:?}"
            );
        }
    }

    #[test]
    fn multiple_and_non_utf8_origin_headers_fail_closed() {
        let allowlist = OriginPolicy::default();
        // Two Origin headers: rejected even though the first
        // is same-host.
        let mut headers = HeaderMap::new();
        headers.append(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:8080"),
        );
        headers.append(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:8080"),
        );
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8080"));
        assert!(!allowlist.allows(&Method::POST, &headers));
        assert_eq!(origin_header_for_log(&headers), "<multiple>");

        // Non-UTF8 Origin value: rejected, never panics.
        let mut headers = HeaderMap::new();
        headers.append(
            header::ORIGIN,
            HeaderValue::from_bytes(&[0xff, 0xfe]).expect("raw header bytes"),
        );
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8080"));
        assert!(!allowlist.allows(&Method::POST, &headers));
        assert_eq!(origin_header_for_log(&headers), "<non-utf8>");

        // Absent Origin via the HeaderMap form: allowed.
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8080"));
        assert!(allowlist.allows(&Method::POST, &headers));
        assert_eq!(origin_header_for_log(&headers), "<absent>");

        // Exempt method via HeaderMap: allowed even cross-origin.
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://attacker.example"),
        );
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8080"));
        assert!(allowlist.allows(&Method::GET, &headers));
        assert!(allowlist.allows(&Method::OPTIONS, &headers));
    }

    #[test]
    fn allowlist_env_parse_fails_loud_on_invalid_entry() {
        // Valid: trimming, empty entries skipped, deduped.
        let parsed = policy(Some(" https://a.example , ,http://127.0.0.1:8080/,"));
        assert!(parsed.origin_permitted(Some("https://a.example"), None));
        assert!(parsed.origin_permitted(Some("http://127.0.0.1:8080"), None));
        let deduped = policy(Some("https://a.example,https://A.example:443"));
        assert_eq!(deduped.allowed.len(), 1);
        // Absent/empty: empty policy, still fail-closed for
        // cross-origin state-changing requests.
        for value in [None, Some(""), Some("  , ")] {
            let empty = policy(value);
            assert_eq!(empty, OriginPolicy::default());
            assert!(!empty.origin_permitted(Some("https://attacker.example"), None));
        }
        // Invalid entries: boot-time error, never a silent skip.
        for value in [
            Some("not-a-url"),
            Some("https://ok.example, ftp://bad.example"),
            Some("https://ok.example/path"),
            Some("null"),
            Some("https://user@ok.example"),
        ] {
            let err =
                parse_allowed_origins(value).expect_err("invalid allowlist entry must fail loud");
            assert!(
                matches!(err, GatewayError::InvalidConfig(_)),
                "got {err:?} for {value:?}"
            );
        }
    }

    #[test]
    fn host_validation_loopback_and_wildcard_binds() {
        let loopback: SocketAddr = "127.0.0.1:8080".parse().expect("addr");
        let wildcard: SocketAddr = "0.0.0.0:8080".parse().expect("addr");
        let empty = OriginPolicy::default();
        let allowlisted = policy(Some("https://ui.example.com, http://evil.example:8080"));
        let headers = |value: &'static str| {
            let mut map = HeaderMap::new();
            map.insert(header::HOST, HeaderValue::from_static(value));
            map
        };

        // Loopback bind: loopback literals and localhost only.
        for accepted in [
            "127.0.0.1:8080",
            "127.0.0.2:9999",
            "localhost:8080",
            "[::1]:8080",
            "127.0.0.1",
        ] {
            assert!(
                request_host_allowed(&loopback, &empty, &headers(accepted), None),
                "loopback accepts {accepted}"
            );
        }
        for rejected in [
            "evil.example:8080",
            "192.168.1.5:8080",
            "10.0.0.1:8080",
            "127.0.0.1.evil.example",
        ] {
            assert!(
                !request_host_allowed(&loopback, &empty, &headers(rejected), None),
                "loopback rejects {rejected}"
            );
        }
        // Explicit allowlist entries are trusted hosts.
        assert!(request_host_allowed(
            &loopback,
            &allowlisted,
            &headers("ui.example.com:8080"),
            None
        ));
        // HTTP/2 :authority fallback works when Host is absent.
        assert!(request_host_allowed(
            &loopback,
            &empty,
            &HeaderMap::new(),
            Some("127.0.0.1:8080")
        ));
        assert!(!request_host_allowed(
            &loopback,
            &empty,
            &HeaderMap::new(),
            None
        ));
        // Multiple Host headers fail closed even if one is valid.
        let mut duplicate = headers("127.0.0.1:8080");
        duplicate.append(header::HOST, HeaderValue::from_static("evil.example:8080"));
        assert!(!request_host_allowed(&loopback, &empty, &duplicate, None));
        // Malformed Host fails closed.
        assert!(!request_host_allowed(
            &loopback,
            &empty,
            &headers("evil.example/path"),
            None
        ));

        // Wildcard bind: any IP literal plus loopback/localhost and
        // explicit allowlist hosts; arbitrary DNS names stay rejected.
        for accepted in [
            "192.168.1.5:8080",
            "10.1.2.3:8080",
            "[2001:db8::1]:8080",
            "127.0.0.1:8080",
            "localhost:8080",
        ] {
            assert!(
                request_host_allowed(&wildcard, &empty, &headers(accepted), None),
                "wildcard accepts {accepted}"
            );
        }
        assert!(!request_host_allowed(
            &wildcard,
            &empty,
            &headers("evil.example:8080"),
            None
        ));
        assert!(request_host_allowed(
            &wildcard,
            &allowlisted,
            &headers("ui.example.com:8080"),
            None
        ));
    }

    #[test]
    fn host_validation_lan_bind_allows_own_ip_and_allowlisted_hosts() {
        let lan: SocketAddr = "192.168.1.5:8080".parse().expect("addr");
        let empty = OriginPolicy::default();
        let allowlisted = policy(Some("https://ui.example.com"));
        let headers = |value: &'static str| {
            let mut map = HeaderMap::new();
            map.insert(header::HOST, HeaderValue::from_static(value));
            map
        };
        assert!(request_host_allowed(
            &lan,
            &empty,
            &headers("192.168.1.5:8080"),
            None
        ));
        assert!(!request_host_allowed(
            &lan,
            &empty,
            &headers("192.168.1.6:8080"),
            None
        ));
        assert!(!request_host_allowed(
            &lan,
            &empty,
            &headers("127.0.0.1:8080"),
            None
        ));
        assert!(!request_host_allowed(
            &lan,
            &empty,
            &headers("evil.example:8080"),
            None
        ));
        assert!(request_host_allowed(
            &lan,
            &allowlisted,
            &headers("ui.example.com:8080"),
            None
        ));
    }

    #[test]
    fn sensitive_read_origin_check_rejects_cross_origin_get() {
        let allowlist = OriginPolicy::default();
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8080"));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://attacker.example"),
        );
        // Legacy method wrapper still exempts GET for non-sensitive
        // callers, but the sensitive-read path checks it.
        assert!(allowlist.allows_with_host_fallback(&Method::GET, &headers, None));
        assert!(!allowlist.allows_origin_headers(true, &headers, None));
        assert!(allowlist.allows_origin_headers(false, &headers, None));
        // Same-origin IP literal passes the sensitive-read check.
        let mut same = HeaderMap::new();
        same.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8080"));
        same.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:8080"),
        );
        assert!(allowlist.allows_origin_headers(true, &same, None));
        // Absent Origin (curl/CLI) passes.
        let mut cli = HeaderMap::new();
        cli.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8080"));
        assert!(allowlist.allows_origin_headers(true, &cli, None));
    }

    #[test]
    fn log_sanitizer_strips_controls_and_truncates() {
        let raw = format!("https://\u{0001}\u{001f}{}", "a".repeat(80));
        let sanitized = sanitize_origin_for_log(&raw);
        assert_eq!(sanitized.chars().count(), 64);
        assert!(!sanitized.chars().any(char::is_control));
        assert!(sanitized.contains("??"));
    }

    #[test]
    fn ws_shaped_handshake_uses_core_check() {
        // A WS upgrade is a GET with Upgrade headers: exempt
        // under the method wrapper, so S-41 must call the core.
        let allowlist = policy(Some("http://127.0.0.1:3000"));
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:3000.evil.example"),
        );
        headers.insert(
            HeaderName::from_static("upgrade"),
            HeaderValue::from_static("websocket"),
        );
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:8080"));
        assert!(allowlist.allows(&Method::GET, &headers));
        assert!(!allowlist.origin_permitted(
            Some("http://127.0.0.1:3000.evil.example"),
            Some("127.0.0.1:8080")
        ));
        // Allowlisted WS origin passes the core.
        assert!(allowlist.origin_permitted(Some("http://127.0.0.1:3000"), Some("127.0.0.1:8080")));
    }
}
