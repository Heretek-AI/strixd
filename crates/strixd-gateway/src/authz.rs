//! Route classification for the gateway (S-08, issue #34).
//!
//! [`ROUTE_CLASSES`] is the static, ordered `(method?, path-pattern)`
//! → [`RouteClass`] table consulted by the crate-root `require_auth`
//! middleware. Hal0's precedent is an ordered rule list where an
//! unclassified request falls to the most restrictive class
//! (`security/exposure.py` ordered `RULES`, unclassified → admin);
//! here an unclassified `(method, path)` likewise classifies as
//! [`RouteClass::ManagementWrite`] (deny-by-default). A CI ratchet
//! test in this module scans the `.route(...)` registrations in
//! `lib.rs`/`api.rs` and fails when a registered route (or table
//! entry) has no counterpart, so a new route cannot ship
//! unclassified.
//!
//! Credential requirement (S-40 tiers consume the S-08 split):
//!
//! * `Public` — never requires a credential (loopback or LAN).
//! * Loopback binds pass every class without a credential.
//! * On a non-loopback bind: `Inference` class admits any valid
//!   bearer credential (in-memory/store API key, UI token);
//!   `Management`/`ManagementWrite` admit only admin-tier
//!   credentials (UI token or an `admin`-scoped API key) and
//!   answer `403` for inference-scoped keys, `401` when no valid
//!   credential is presented at all.
//!
//! # Method sensitivity and the `HEAD`/`OPTIONS` audit
//!
//! Current behavior (pre-S-08 layering, preserved here):
//!
//! * The auth middleware is a router layer on the `/v1/*` and
//!   `/api/v1/*` routers, so it runs before method routing:
//!   `HEAD`/`OPTIONS` (and any other method) on a protected path
//!   requires a credential on a non-loopback bind and answers
//!   `401` without one (then `405` with one for `OPTIONS`, which
//!   no route registers). Classification preserves this: `HEAD`
//!   follows the `GET` entry (axum `get(...)` routes also serve
//!   `HEAD`), while `OPTIONS` matches no method-specific entry
//!   and falls to the `ManagementWrite` prefix/default — i.e. it
//!   still needs a credential on LAN under the auth layer.
//! * `/healthz` and the SPA fallback sit OUTSIDE the auth layers:
//!   `HEAD /healthz` follows its `GET` handler with no credential,
//!   `OPTIONS` answers `405` publicly, and non-`GET` SPA fallback
//!   requests answer the handler's `404` publicly.
//! * `GET /api/v1/auth/status` is `Public` by table entry and is
//!   wired outside the auth layer in `lib.rs`, so its `HEAD`
//!   form is answered by the `GET` handler publicly too.
//!
//! # Auth-status tier semantics (S-08)
//!
//! `GET /api/v1/auth/status` reports which credential tier the
//! request presented, without ever echoing key material:
//!
//! * loopback bind → [`PresentedTier::Loopback`] (the bypass is
//!   the identity; a presented credential is not consulted).
//! * non-loopback + presented credential matching an in-memory
//!   or store-backed API key → [`PresentedTier::ApiKey`].
//! * non-loopback + presented credential matching the UI token
//!   → [`PresentedTier::UiToken`].
//! * otherwise (missing or invalid credential, including a
//!   store-lookup failure) → [`PresentedTier::Unauthenticated`].
//!   An invalid presented key is therefore indistinguishable
//!   from no key: the status surface exposes no existence oracle
//!   beyond the tier enum.
//!
//! When the same presented string matches both an API key and
//! the UI token, the tier is `ApiKey` (API-key sets are checked
//! first; see [`presented_tier_for`]).

use axum::http::Method;

/// Authorization class of a gateway route (S-08; tiers in S-40).
///
/// Ordered by increasing restrictiveness for documentation
/// purposes. Admission by presented tier is defined in the
/// module docs (inference-scoped keys stop at `Inference`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RouteClass {
    /// No credential ever required (`/healthz`, SPA fallback,
    /// `GET /api/v1/auth/status`).
    Public,
    /// `/v1/*` inference surface (`/v1/models`,
    /// `/v1/chat/completions`, `/v1/responses`, `/v1/messages`).
    Inference,
    /// Read-only management surface (`GET /api/v1/*` reads and
    /// streams: `Slot`/`Recipe`/`Runner`/`Route` listings,
    /// telemetry and log `SSE` streams, chats/prompts/benchmarks
    /// reads, health/doctor).
    Management,
    /// Mutating management surface (`POST`/`PUT`/`DELETE`
    /// `/api/v1/*`). Classification-only in S-08; S-40 tiers
    /// build on this split. Also the deny-by-default class for
    /// unclassified `(method, path)` pairs.
    ManagementWrite,
}

impl RouteClass {
    /// Whether this class requires a valid bearer credential on
    /// a non-loopback bind under today's one-bit behavior.
    /// Loopback binds never require credentials for any class.
    #[must_use]
    pub const fn requires_credential(self) -> bool {
        !matches!(self, Self::Public)
    }
}

/// One ordered row of [`ROUTE_CLASSES`]: an optional method
/// (`None` matches any method), an axum-style path pattern
/// (`{param}` matches one segment, `{*wildcard}` matches the
/// remaining segments), and the class it assigns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteClassEntry {
    /// Method this entry applies to, or `None` for any method.
    /// A `GET` entry also matches `HEAD` (axum `get(...)` routes
    /// serve `HEAD`); see the module docs.
    pub method: Option<Method>,
    /// Axum-style path pattern.
    pub pattern: &'static str,
    /// Class assigned when this entry is the first match.
    pub class: RouteClass,
}

/// Static route-class table (S-08), consulted in order: the
/// first entry whose method and pattern match wins.
///
/// Order is load-bearing:
///
/// 1. Specific `Public`/`Inference`/`Management`/
///    `ManagementWrite` entries for every registered route.
/// 2. Prefix deny entries (`/api/v1/{*path}`, `/v1/{*path}` →
///    `ManagementWrite`) so unknown or wrong-method API paths
///    classify most-restrictively instead of falling through to
///    the SPA rule.
/// 3. The SPA fallback rule (`GET /{*path}` → `Public`) last.
///
/// Anything matching nothing classifies as `ManagementWrite`
/// (see [`classify_route`]).
/// Method discriminator for [`ROUTE_RUNS`] (`Method` itself
/// is not `Copy`, so runs store this tag and
/// [`build_route_classes`] maps it back per row).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MethodTag {
    Any,
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl MethodTag {
    fn method(self) -> Option<Method> {
        match self {
            Self::Any => None,
            Self::Get => Some(Method::GET),
            Self::Post => Some(Method::POST),
            Self::Put => Some(Method::PUT),
            Self::Patch => Some(Method::PATCH),
            Self::Delete => Some(Method::DELETE),
        }
    }
}

/// One `(method, class)` run of pattern literals in table
/// order. Grouped so `ROUTE_CLASSES` stays token-lean
/// (Sonar duplication) without changing any entry or order —
/// first-match classification depends on that order.
struct RouteRun {
    method: MethodTag,
    class: RouteClass,
    patterns: &'static [&'static str],
}

/// Grouped runs in exact table order: specific entries, then
/// prefix deny-by-default entries, then the SPA fallback last.
static ROUTE_RUNS: &[RouteRun] = &[
    RouteRun {
        method: MethodTag::Get,
        class: RouteClass::Public,
        patterns: &["/healthz", "/api/v1/auth/status"],
    },
    RouteRun {
        method: MethodTag::Get,
        class: RouteClass::Inference,
        patterns: &["/v1/models", "/v1/slots", "/props", "/slots"],
    },
    RouteRun {
        method: MethodTag::Post,
        class: RouteClass::Inference,
        patterns: &[
            "/v1/chat/completions",
            "/v1/responses",
            "/v1/embeddings",
            "/v1/rerank",
            "/v2/rerank",
            "/v1/audio/speech",
            "/v1/audio/transcriptions",
            "/v1/audio/translations",
            "/v1/images/generations",
            "/v1/images/edits",
            "/v1/systemone",
            "/v1/classify",
            "/v1/messages",
            "/v1/messages/count_tokens",
        ],
    },
    RouteRun {
        method: MethodTag::Get,
        class: RouteClass::Management,
        patterns: &[
            "/api/v1/health",
            "/api/v1/doctor",
            "/metrics",
            "/api/v1/telemetry/stream",
            "/api/v1/slots",
            "/api/v1/slots/{id}/logs",
            "/api/v1/recipes",
            "/api/v1/recipes/{id}/fit",
            "/api/v1/memory",
            "/api/v1/connect",
            "/api/v1/settings/status",
            "/api/v1/startup-models",
            "/api/v1/models/scan",
            "/api/v1/keys",
            "/api/v1/events",
            "/api/v1/runners",
            "/api/v1/routes",
            "/api/v1/routes/{alias}",
            "/api/v1/assignments",
            "/api/v1/assignments/{name}/effective-tune",
            "/api/v1/downloads",
            "/api/v1/chats",
            "/api/v1/chats/{id}",
            "/api/v1/chats/{id}/messages",
            "/api/v1/prompts",
            "/api/v1/prompts/{id}",
            "/api/v1/benchmarks",
            "/api/v1/benchmarks/{id}",
            "/api/v1/audit",
            "/api/v1/usage",
            "/api/v1/tunes",
            "/api/v1/tunes/{id}",
            "/api/v1/lineups/export",
            "/api/v1/tool-defaults",
            "/mcp/admin",
        ],
    },
    // S-28: config preview is compute-only (no mutation), so
    // it classifies as read `Management` despite POST.
    RouteRun {
        method: MethodTag::Post,
        class: RouteClass::Management,
        patterns: &["/api/v1/config/preview", "/api/v1/lineups/plan"],
    },
    RouteRun {
        method: MethodTag::Post,
        class: RouteClass::ManagementWrite,
        patterns: &[
            "/api/v1/slots/{id}/pin",
            "/api/v1/tool-defaults",
            "/mcp/admin",
        ],
    },
    RouteRun {
        method: MethodTag::Delete,
        class: RouteClass::ManagementWrite,
        patterns: &["/api/v1/slots/{id}"],
    },
    RouteRun {
        method: MethodTag::Post,
        class: RouteClass::ManagementWrite,
        patterns: &[
            "/api/v1/routes",
            "/api/v1/downloads",
            "/api/v1/chats",
            "/api/v1/keys",
            "/api/v1/keys/{id}/rotate",
            "/api/v1/lineups/converge",
        ],
    },
    RouteRun {
        method: MethodTag::Put,
        class: RouteClass::ManagementWrite,
        patterns: &[
            "/api/v1/chats/{id}",
            "/api/v1/config",
            "/api/v1/tunes/{id}",
            "/api/v1/tool-defaults",
            "/api/v1/startup-models",
        ],
    },
    RouteRun {
        method: MethodTag::Put,
        class: RouteClass::ManagementWrite,
        patterns: &["/api/v1/routes/{alias}"],
    },
    RouteRun {
        method: MethodTag::Patch,
        class: RouteClass::ManagementWrite,
        patterns: &["/api/v1/routes/{alias}"],
    },
    RouteRun {
        method: MethodTag::Delete,
        class: RouteClass::ManagementWrite,
        patterns: &["/api/v1/routes/{alias}"],
    },
    RouteRun {
        method: MethodTag::Post,
        class: RouteClass::ManagementWrite,
        patterns: &["/api/v1/tunes/{id}/restore"],
    },
    RouteRun {
        method: MethodTag::Delete,
        class: RouteClass::ManagementWrite,
        patterns: &[
            "/api/v1/chats/{id}",
            "/api/v1/keys/{id}",
            "/api/v1/tool-defaults",
        ],
    },
    RouteRun {
        method: MethodTag::Post,
        class: RouteClass::ManagementWrite,
        patterns: &["/api/v1/chats/{id}/messages", "/api/v1/prompts"],
    },
    RouteRun {
        method: MethodTag::Put,
        class: RouteClass::ManagementWrite,
        patterns: &["/api/v1/prompts/{id}"],
    },
    RouteRun {
        method: MethodTag::Delete,
        class: RouteClass::ManagementWrite,
        patterns: &["/api/v1/prompts/{id}"],
    },
    RouteRun {
        method: MethodTag::Post,
        class: RouteClass::ManagementWrite,
        patterns: &["/api/v1/benchmarks/gate-report", "/api/v1/benchmarks"],
    },
    RouteRun {
        method: MethodTag::Delete,
        class: RouteClass::ManagementWrite,
        patterns: &["/api/v1/benchmarks/{id}"],
    },
    RouteRun {
        method: MethodTag::Any,
        class: RouteClass::ManagementWrite,
        patterns: &["/api/v1/{*path}", "/v1/{*path}"],
    },
    RouteRun {
        method: MethodTag::Get,
        class: RouteClass::Public,
        patterns: &["/{*path}"],
    },
];

fn build_route_classes() -> Vec<RouteClassEntry> {
    let mut out = Vec::with_capacity(40);
    for run in ROUTE_RUNS {
        for pattern in run.patterns {
            out.push(RouteClassEntry {
                method: run.method.method(),
                pattern,
                class: run.class,
            });
        }
    }
    out
}

/// The route-class table (S-08), built once from
/// [`ROUTE_RUNS`] preserving run/row order exactly.
pub static ROUTE_CLASSES: std::sync::LazyLock<Vec<RouteClassEntry>> =
    std::sync::LazyLock::new(build_route_classes);

fn method_matches(entry_method: Option<&Method>, request_method: &Method) -> bool {
    match entry_method {
        None => true,
        // axum `get(...)` routes also serve `HEAD`, so a `GET`
        // table entry classifies `HEAD` requests on the same
        // path (preserves the pre-S-08 layer behavior).
        Some(&Method::GET) => *request_method == Method::GET || *request_method == Method::HEAD,
        Some(method) => request_method == method,
    }
}

fn path_matches(pattern: &str, path: &str) -> bool {
    let pattern_segments: Vec<&str> = pattern.split('/').collect();
    let path_segments: Vec<&str> = path.split('/').collect();
    for (index, segment) in pattern_segments.iter().enumerate() {
        if segment.starts_with("{*") && segment.ends_with('}') {
            // Trailing wildcard: matches zero or more remaining
            // segments (only used as the final segment).
            return true;
        }
        let Some(actual) = path_segments.get(index) else {
            return false;
        };
        if segment.starts_with('{') && segment.ends_with('}') {
            if actual.is_empty() {
                return false;
            }
        } else if *segment != *actual {
            return false;
        }
    }
    pattern_segments.len() == path_segments.len()
}

/// Classifies `(method, path)` against [`ROUTE_CLASSES`]: the
/// first matching entry wins.
///
/// Unclassified pairs deny by default as
/// [`RouteClass::ManagementWrite`] (the most restrictive class),
/// mirroring Hal0's unclassified→admin rule.
#[must_use]
pub fn classify_route(method: &Method, path: &str) -> RouteClass {
    for entry in ROUTE_CLASSES.iter() {
        if method_matches(entry.method.as_ref(), method) && path_matches(entry.pattern, path) {
            return entry.class;
        }
    }
    RouteClass::ManagementWrite
}

/// Credential tier a request presented, as reported by
/// `GET /api/v1/auth/status` (`presented_tier`).
///
/// This is a tier LABEL only: it never carries key material, and
/// `Unauthenticated` covers both a missing credential and an
/// invalid one (no existence oracle — see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PresentedTier {
    /// Loopback bind: the request passed via the loopback
    /// bypass without any credential check.
    Loopback,
    /// No credential presented, an invalid credential, or a
    /// credential-store lookup failure (fail-closed).
    Unauthenticated,
    /// Presented credential matched an inference-scoped API key
    /// (in-memory or store-backed) (S-40).
    ApiKey,
    /// Presented credential matched an admin-scoped API key
    /// (S-40): management-tier privileges like the UI token.
    ApiKeyAdmin,
    /// Presented credential matched the UI token.
    UiToken,
}

impl PresentedTier {
    /// Wire value of this tier in the auth-status payload.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Loopback => "loopback",
            Self::Unauthenticated => "unauthenticated",
            Self::ApiKey => "api_key",
            Self::ApiKeyAdmin => "api_key_admin",
            Self::UiToken => "ui_token",
        }
    }
}

/// Maps validation outcomes to a [`PresentedTier`] (S-40:
/// `api_key_scope` is the matched key's scope, `None` when no
/// API key matched).
///
/// Precedence: loopback bypass first (a presented credential is
/// not consulted on a loopback bind), then API key (admin
/// scope → `ApiKeyAdmin`, otherwise `ApiKey`) over `UiToken`
/// when the same presented string matches both.
#[must_use]
pub const fn presented_tier_for(
    bind_loopback: bool,
    api_key_scope: Option<strixd_core::KeyScope>,
    ui_token_valid: bool,
) -> PresentedTier {
    if bind_loopback {
        PresentedTier::Loopback
    } else {
        match api_key_scope {
            Some(strixd_core::KeyScope::Admin) => PresentedTier::ApiKeyAdmin,
            Some(strixd_core::KeyScope::Inference) => PresentedTier::ApiKey,
            None => {
                if ui_token_valid {
                    PresentedTier::UiToken
                } else {
                    PresentedTier::Unauthenticated
                }
            }
        }
    }
}

/// Who authenticated the current request (S-12 audit `actor`),
/// planted as a request extension by the crate-root `require_auth`
/// middleware on every pass path before the handler runs (the
/// `RequestId` seam's sibling). Carries NO key material:
///
/// * `tier` is the [`PresentedTier`] the request presented under
///   the same precedence as the auth-status surface (loopback
///   bypass first, then API key over UI token).
/// * `fingerprint` is set only for the `ApiKey` tier: the first 8
///   hex characters of the matched STORED key hash (in-memory
///   `ApiKeyConfig` or store-backed record — never recomputed from
///   or containing the presented plaintext). It distinguishes
///   which key acted without identifying it beyond that prefix.
///
/// [`ActorInfo::actor_string`] renders the durable audit label:
/// `loopback`, `unauthenticated`, `ui_token`, or
/// `api_key:<fingerprint>` (`api_key` when no fingerprint is
/// available, which cannot happen on a real credential pass).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ActorInfo {
    /// Credential tier label (see [`PresentedTier`]).
    pub tier: PresentedTier,
    /// First 8 hex chars of the matched stored API-key hash;
    /// `None` for every non-API-key tier.
    pub fingerprint: Option<String>,
    /// Id of the matched API key (S-40 stream revalidation);
    /// `None` for non-API-key tiers and legacy constructions.
    pub key_id: Option<String>,
}

impl ActorInfo {
    /// Builds an `ActorInfo` from a tier and an optional key
    /// fingerprint.
    #[must_use]
    pub const fn new(tier: PresentedTier, fingerprint: Option<String>) -> Self {
        Self {
            tier,
            fingerprint,
            key_id: None,
        }
    }

    /// Attaches the matched API key's id (S-40).
    #[must_use]
    pub fn with_key_id(mut self, key_id: Option<String>) -> Self {
        self.key_id = key_id;
        self
    }

    /// The no-credential actor (Public pass on a non-loopback
    /// bind; audit mutations never resolve to this on a passing
    /// request).
    #[must_use]
    pub const fn unauthenticated() -> Self {
        Self {
            tier: PresentedTier::Unauthenticated,
            fingerprint: None,
            key_id: None,
        }
    }

    /// Durable audit `actor` label for this request.
    #[must_use]
    pub fn actor_string(&self) -> String {
        match self.tier {
            PresentedTier::Loopback => "loopback".to_string(),
            PresentedTier::Unauthenticated => "unauthenticated".to_string(),
            PresentedTier::UiToken => "ui_token".to_string(),
            PresentedTier::ApiKey => match &self.fingerprint {
                Some(fingerprint) if !fingerprint.is_empty() => {
                    format!("api_key:{fingerprint}")
                }
                _ => "api_key".to_string(),
            },
            PresentedTier::ApiKeyAdmin => match &self.fingerprint {
                Some(fingerprint) if !fingerprint.is_empty() => {
                    format!("api_key_admin:{fingerprint}")
                }
                _ => "api_key_admin".to_string(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    fn classify(method: &Method, path: &str) -> RouteClass {
        classify_route(method, path)
    }

    #[test]
    fn public_routes_classify_public() {
        assert_eq!(classify(&Method::GET, "/healthz"), RouteClass::Public);
        assert_eq!(
            classify(&Method::GET, "/api/v1/auth/status"),
            RouteClass::Public
        );
        // SPA fallback: root, client-side routes and assets.
        assert_eq!(classify(&Method::GET, "/"), RouteClass::Public);
        assert_eq!(
            classify(&Method::GET, "/some/spa/route"),
            RouteClass::Public
        );
        assert_eq!(
            classify(&Method::GET, "/assets/index-abc123.js"),
            RouteClass::Public
        );
        assert!(!RouteClass::Public.requires_credential());
    }

    #[test]
    fn inference_routes_classify_inference() {
        assert_eq!(classify(&Method::GET, "/v1/models"), RouteClass::Inference);
        assert_eq!(
            classify(&Method::POST, "/v1/chat/completions"),
            RouteClass::Inference
        );
        assert_eq!(
            classify(&Method::POST, "/v1/responses"),
            RouteClass::Inference
        );
        assert_eq!(
            classify(&Method::POST, "/v1/messages"),
            RouteClass::Inference
        );
        assert_eq!(
            classify(&Method::POST, "/v1/messages/count_tokens"),
            RouteClass::Inference
        );
        // MB-05 observability compatibility surfaces: inference
        // metadata probes are Inference; /metrics is admin-only.
        assert_eq!(classify(&Method::GET, "/props"), RouteClass::Inference);
        assert_eq!(classify(&Method::GET, "/slots"), RouteClass::Inference);
        assert_eq!(classify(&Method::GET, "/v1/slots"), RouteClass::Inference);
        assert_eq!(classify(&Method::GET, "/metrics"), RouteClass::Management);
    }

    #[test]
    fn management_reads_classify_management_writes_classify_management_write() {
        // Reads (incl. the telemetry/log SSE streams) are
        // `Management`; mutating methods on the same paths are
        // `ManagementWrite` (method-sensitive split).
        let management = [
            (Method::GET, "/api/v1/health"),
            (Method::GET, "/api/v1/doctor"),
            (Method::GET, "/api/v1/telemetry/stream"),
            (Method::GET, "/api/v1/slots"),
            (Method::GET, "/api/v1/slots/slot-1/logs"),
            (Method::GET, "/api/v1/recipes"),
            (Method::GET, "/api/v1/runners"),
            (Method::GET, "/api/v1/routes"),
            (Method::GET, "/api/v1/routes/my-model"),
            (Method::GET, "/api/v1/assignments"),
            (Method::GET, "/api/v1/assignments/chat/effective-tune"),
            (Method::GET, "/api/v1/downloads"),
            (Method::GET, "/api/v1/chats"),
            (Method::GET, "/api/v1/chats/chat-1"),
            (Method::GET, "/api/v1/chats/chat-1/messages"),
            (Method::GET, "/api/v1/prompts"),
            (Method::GET, "/api/v1/prompts/prompt-1"),
            (Method::GET, "/api/v1/benchmarks"),
            (Method::GET, "/api/v1/benchmarks/bench-1"),
            (Method::GET, "/api/v1/audit"),
            (Method::GET, "/api/v1/lineups/export"),
            // S-28: compute-only preview classifies as read.
            (Method::POST, "/api/v1/config/preview"),
            (Method::POST, "/api/v1/lineups/plan"),
        ];
        for (method, path) in management {
            assert_eq!(
                classify(&method, path),
                RouteClass::Management,
                "{method} {path}"
            );
        }
        let management_write = [
            (Method::POST, "/api/v1/slots/slot-1/pin"),
            (Method::DELETE, "/api/v1/slots/slot-1"),
            (Method::POST, "/api/v1/routes"),
            (Method::POST, "/api/v1/downloads"),
            (Method::POST, "/api/v1/chats"),
            (Method::PUT, "/api/v1/chats/chat-1"),
            (Method::DELETE, "/api/v1/chats/chat-1"),
            (Method::POST, "/api/v1/chats/chat-1/messages"),
            (Method::POST, "/api/v1/prompts"),
            (Method::PUT, "/api/v1/prompts/prompt-1"),
            (Method::DELETE, "/api/v1/prompts/prompt-1"),
            (Method::POST, "/api/v1/benchmarks/gate-report"),
            (Method::POST, "/api/v1/benchmarks"),
            (Method::DELETE, "/api/v1/benchmarks/bench-1"),
            (Method::PUT, "/api/v1/config"),
        ];
        for (method, path) in management_write {
            assert_eq!(
                classify(&method, path),
                RouteClass::ManagementWrite,
                "{method} {path}"
            );
        }
        // Explicit S-08 acceptance spot-checks on the table
        // itself (classification groundwork for S-40).
        for (method, pattern) in [
            (Method::DELETE, "/api/v1/slots/{id}"),
            (Method::POST, "/api/v1/routes"),
        ] {
            assert!(
                ROUTE_CLASSES
                    .iter()
                    .any(|entry| entry.method == Some(method.clone())
                        && entry.pattern == pattern
                        && entry.class == RouteClass::ManagementWrite),
                "table must carry {method} {pattern} as ManagementWrite"
            );
        }
    }

    #[test]
    fn unclassified_routes_deny_by_default_as_management_write() {
        // Unknown API paths and wrong-method hits on known paths
        // classify most-restrictively, never as the SPA rule.
        for (method, path) in [
            (Method::GET, "/api/v1/unknown"),
            (Method::POST, "/api/v1/unknown"),
            (Method::GET, "/v1/unknown"),
            (Method::POST, "/v1/unknown"),
            (Method::GET, "/v1/chat/completions"),
            (Method::DELETE, "/v1/models"),
            (Method::DELETE, "/api/v1/routes"),
            (Method::PUT, "/api/v1/slots"),
            (Method::GET, "/api/v1/slots/slot-1/pin"),
            // Non-GET SPA paths are not the public fallback; the
            // fallback handler itself answers 404 (see docs).
            (Method::POST, "/some/spa/route"),
            (Method::DELETE, "/"),
        ] {
            assert_eq!(
                classify(&method, path),
                RouteClass::ManagementWrite,
                "{method} {path}"
            );
        }
        assert!(RouteClass::ManagementWrite.requires_credential());
        assert!(RouteClass::Inference.requires_credential());
        assert!(RouteClass::Management.requires_credential());
    }

    #[test]
    fn head_follows_get_options_falls_to_deny_by_default() {
        // HEAD is served by axum `get(...)` routes, so it takes
        // the GET entry's class (audit in the module docs).
        assert_eq!(classify(&Method::HEAD, "/healthz"), RouteClass::Public);
        assert_eq!(classify(&Method::HEAD, "/v1/models"), RouteClass::Inference);
        assert_eq!(
            classify(&Method::HEAD, "/api/v1/auth/status"),
            RouteClass::Public
        );
        assert_eq!(
            classify(&Method::HEAD, "/api/v1/slots"),
            RouteClass::Management
        );
        assert_eq!(classify(&Method::HEAD, "/"), RouteClass::Public);
        // OPTIONS: no route registers it. On protected paths
        // the prefix/default class keeps the pre-S-08 behavior
        // (credential required under the auth layer, then 405);
        // on `/healthz` it stays outside the layer (405 public).
        assert_eq!(
            classify(&Method::OPTIONS, "/v1/models"),
            RouteClass::ManagementWrite
        );
        assert_eq!(
            classify(&Method::OPTIONS, "/api/v1/slots"),
            RouteClass::ManagementWrite
        );
        assert_eq!(
            classify(&Method::OPTIONS, "/api/v1/auth/status"),
            RouteClass::ManagementWrite
        );
    }

    #[test]
    fn presented_tier_matrix() {
        // Loopback precedence: presented credentials are not
        // consulted on a loopback bind.
        assert_eq!(
            presented_tier_for(true, None, false),
            PresentedTier::Loopback
        );
        assert_eq!(
            presented_tier_for(true, Some(strixd_core::KeyScope::Admin), true),
            PresentedTier::Loopback
        );
        assert_eq!(
            presented_tier_for(false, None, false),
            PresentedTier::Unauthenticated
        );
        assert_eq!(
            presented_tier_for(false, Some(strixd_core::KeyScope::Inference), false),
            PresentedTier::ApiKey
        );
        assert_eq!(
            presented_tier_for(false, Some(strixd_core::KeyScope::Admin), false),
            PresentedTier::ApiKeyAdmin
        );
        assert_eq!(
            presented_tier_for(false, None, true),
            PresentedTier::UiToken
        );
        // Same string matching both: API key wins (documented).
        assert_eq!(
            presented_tier_for(false, Some(strixd_core::KeyScope::Inference), true),
            PresentedTier::ApiKey
        );
        assert_eq!(
            presented_tier_for(false, Some(strixd_core::KeyScope::Admin), true),
            PresentedTier::ApiKeyAdmin
        );
        assert_eq!(PresentedTier::Loopback.as_str(), "loopback");
        assert_eq!(PresentedTier::Unauthenticated.as_str(), "unauthenticated");
        assert_eq!(PresentedTier::ApiKey.as_str(), "api_key");
        assert_eq!(PresentedTier::ApiKeyAdmin.as_str(), "api_key_admin");
        assert_eq!(PresentedTier::UiToken.as_str(), "ui_token");
    }

    #[test]
    fn actor_strings_carry_tier_and_fingerprint_only() {
        // S-12: the durable audit actor is a tier label; only an
        // API-key actor carries the stored-hash fingerprint prefix.
        assert_eq!(
            ActorInfo::new(PresentedTier::Loopback, None).actor_string(),
            "loopback"
        );
        assert_eq!(
            ActorInfo::unauthenticated().actor_string(),
            "unauthenticated"
        );
        assert_eq!(
            ActorInfo::new(PresentedTier::UiToken, None).actor_string(),
            "ui_token"
        );
        assert_eq!(
            ActorInfo::new(PresentedTier::ApiKey, Some("0123abcd".to_string())).actor_string(),
            "api_key:0123abcd"
        );
        assert_eq!(
            ActorInfo::new(PresentedTier::ApiKey, None).actor_string(),
            "api_key"
        );
    }

    #[test]
    fn no_duplicate_method_pattern_classification() {
        let mut seen: BTreeMap<(String, &'static str), RouteClass> = BTreeMap::new();
        for entry in ROUTE_CLASSES.iter() {
            let method = entry
                .method
                .as_ref()
                .map_or_else(|| "*".to_string(), ToString::to_string);
            if let Some(existing) = seen.insert((method.clone(), entry.pattern), entry.class) {
                panic!(
                    "duplicate ROUTE_CLASSES entry for {method} {}: \
                     {existing:?} vs {:?} (same pattern twice — fix the table)",
                    entry.pattern, entry.class
                );
            }
        }
    }

    /// Extracts `(pattern, methods)` per `.route("...", ...)`
    /// registration from production source (text before the
    /// first `#[cfg(test)]`, so test fixtures are excluded — the
    /// S-06 parity-scan convention). The method segment runs to
    /// the next `.route(` or a router-level terminator
    /// (`.layer(`/`.merge(`/`.fallback(`/`.with_state(`).
    fn registered_route_specs(source: &str) -> BTreeSet<(String, Method)> {
        let production = source
            .split("\n#[cfg(test)]")
            .next()
            .expect("source text splits at the test module");
        let starts: Vec<usize> = production
            .match_indices(".route(")
            .map(|(index, _)| index)
            .collect();
        let mut specs = BTreeSet::new();
        for (position, start) in starts.iter().enumerate() {
            let end = starts
                .get(position + 1)
                .copied()
                .unwrap_or(production.len());
            let segment = &production[*start..end];
            let after_open = segment
                .split_once(".route(")
                .map(|(_, rest)| rest)
                .expect("segment starts at .route(");
            let after_open = after_open.trim_start();
            let path_literal = after_open
                .strip_prefix('"')
                .and_then(|rest| rest.split('"').next())
                .expect("route registration opens with a path literal");
            assert!(
                path_literal.starts_with('/'),
                "route pattern must be absolute: {path_literal}"
            );
            let rest = &after_open[path_literal.len() + 1..];
            let mut method_text_end = rest.len();
            for terminator in [".layer(", ".merge(", ".fallback(", ".with_state("] {
                if let Some(at) = rest.find(terminator) {
                    method_text_end = method_text_end.min(at);
                }
            }
            let method_text = &rest[..method_text_end];
            for (token, method) in [
                ("get(", Method::GET),
                ("post(", Method::POST),
                ("put(", Method::PUT),
                ("delete(", Method::DELETE),
                ("patch(", Method::PATCH),
            ] {
                if method_text.contains(token) {
                    specs.insert((path_literal.to_string(), method));
                }
            }
        }
        specs
    }

    /// CI ratchet (S-08), source-scan parity in the S-06 style:
    /// every `.route(...)` registration in `lib.rs`/`api.rs`
    /// must have a `(method, pattern)` row in `ROUTE_CLASSES`,
    /// and every method-specific, non-wildcard table row must
    /// correspond to a registration (no stale rows). Adding a
    /// route without a table row — or a table row for a route
    /// that does not exist — fails here. Wildcard rows (the
    /// prefix-deny entries and the SPA catch-all) are exempt
    /// from the reverse direction by construction and are
    /// covered by the classification tests above instead.
    #[test]
    fn every_registered_route_is_classified_and_vice_versa() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let mut registered: BTreeSet<(String, Method)> = BTreeSet::new();
        for relative in ["src/lib.rs", "src/api.rs"] {
            let path = manifest_dir.join(relative);
            let source = fs::read_to_string(&path).unwrap_or_else(|error| {
                panic!("ratchet scan target {relative} unreadable: {error}")
            });
            for spec in registered_route_specs(&source) {
                assert!(
                    registered.insert(spec.clone()),
                    "duplicate registration in scan: {spec:?}"
                );
            }
        }
        assert!(
            !registered.is_empty(),
            "ratchet scan found no routes — parser or paths broke"
        );
        let table: BTreeSet<(String, Method)> = ROUTE_CLASSES
            .iter()
            .filter_map(|entry| {
                entry
                    .method
                    .clone()
                    .map(|method| (entry.pattern.to_string(), method))
            })
            .collect();
        for (pattern, method) in &registered {
            assert!(
                table.contains(&(pattern.clone(), method.clone())),
                "unclassified route registered: {method} {pattern} — \
                 add a ROUTE_CLASSES row in authz.rs (S-08 ratchet)"
            );
        }
        for entry in ROUTE_CLASSES.iter() {
            let Some(method) = &entry.method else {
                continue;
            };
            if entry.pattern.contains('*') {
                continue;
            }
            assert!(
                registered.contains(&(entry.pattern.to_string(), method.clone())),
                "stale ROUTE_CLASSES row: {method} {} ({:?}) has no \
                 matching .route(...) registration",
                entry.pattern,
                entry.class
            );
        }
        // Ordering guard: prefix-deny rows precede the SPA
        // catch-all, and the catch-all is last.
        let last = ROUTE_CLASSES.iter().last().expect("table is non-empty");
        assert_eq!(last.pattern, "/{*path}");
        assert_eq!(last.class, RouteClass::Public);
    }
}
