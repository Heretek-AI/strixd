//! `X-Request-Id` middleware and the query-scrubbed access-log
//! `TraceLayer` span (S-10, issue #36).
//!
//! Adapted from Hal0's pure-ASGI request-id middleware
//! (`api/middleware/request_id.py`) and access-log query scrub
//! (`api/middleware/log_scrub.py`) at the pinned Hal0 commit
//! `21401b7`: every request carries a request id bounded to a
//! `tracing` span so handler log lines inherit it, and access-log
//! lines never carry the query string (a client may put
//! credentials in it — `?api_key=...` — even though this
//! gateway's auth is header-based).
//!
//! # Decisions (S-10)
//!
//! * Validity: a client-supplied `X-Request-Id` is echoed only
//!   when it is non-empty, at most [`MAX_REQUEST_ID_LEN`] bytes,
//!   and composed solely of RFC 9110 `token` characters
//!   (printable ASCII with no separators, whitespace, or control
//!   characters). Anything else — absent, oversized, CRLF/control
//!   bytes, spaces, non-ASCII — is replaced by a freshly minted
//!   `UUIDv4`; an invalid value is never echoed, and the
//!   sanitized value (never the raw header) is what downstream
//!   layers see.
//! * Minting: `uuid` `v4` (already a workspace dependency; no new
//!   crate enters the graph).
//! * Layer order: this middleware is the OUTERMOST layer on the
//!   assembled router (added last in `build_router_with_state`),
//!   so the header lands on every response — management and
//!   `OpenAI`/`Anthropic` surfaces alike, including auth `401`,
//!   `Origin` `403`, fallback `404`, and `500` responses produced
//!   inside `require_auth` or the handlers. It is not a
//!   body-capturing layer: it mutates headers/extensions only, so
//!   streaming (`SSE`) bodies pass through chunk by chunk
//!   untouched (the header is set at connect time).
//! * Span binding: the `TraceLayer` span is created by
//!   [`ScrubbedMakeSpan`], which reads the [`RequestId`]
//!   extension this middleware inserts BEFORE the trace layer
//!   runs (request-id layer outside trace layer on the way in)
//!   and records `method`, `path` (never the query string), and
//!   `request_id` fields at `INFO`. Handler log lines emitted
//!   while the request future runs inherit those fields.
//!
//! # S-12 seam (audit `request_id` column)
//!
//! Handlers and future audit writers read the id from request
//! extensions exactly as:
//!
//! ```ignore
//! use axum::extract::Extension;
//! use strixd_gateway::RequestId;
//! async fn handler(Extension(request_id): Extension<RequestId>) { /* request_id.as_str() */ }
//! ```
//!
//! or from a raw `Request` via
//! `request.extensions().get::<RequestId>()`. The type is
//! [`RequestId`] in this module, re-exported at the crate root
//! as `strixd_gateway::RequestId`. It is always present on
//! requests that traversed the assembled router (minted when
//! the client sent none or an invalid one).
//!
//! `tower-http`'s `SetResponseHeaderLayer` was considered and
//! rejected: its `MakeHeaderValue` closure sees only the
//! response, so it cannot echo a per-request validated id or
//! plant the extension — a small custom `axum` middleware (a
//! `tower` layer under the hood) is the narrowest correct fit.

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request};
use axum::middleware::{self, Next};
use axum::response::Response;
use tower_http::trace::{DefaultOnRequest, DefaultOnResponse, MakeSpan, TraceLayer};
use tracing::{Level, Span};

/// Maximum accepted length (bytes) of a client-supplied
/// `X-Request-Id`. Minted `UUIDv4` values are 36 bytes, well
/// inside this bound; anything longer is replaced.
pub const MAX_REQUEST_ID_LEN: usize = 128;

/// Canonical request-id extension carried in request parts.
///
/// Always present on requests that traversed the assembled
/// router; see the module docs for the S-12 consumption seam.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RequestId(String);

impl RequestId {
    /// The request id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn request_id_header_name() -> HeaderName {
    // Cheap: `from_static` only validates the literal at compile
    // time semantics (panics on an invalid static name; this one
    // is valid by construction) and does not allocate.
    HeaderName::from_static("x-request-id")
}

/// Whether `b` is an RFC 9110 `token` character.
fn is_token_char(b: u8) -> bool {
    // tchar = "!" / "#" / "$" / "%" / "&" / "'" / "*" / "+" / "-"
    //       / "." / "^" / "_" / "`" / "|" / "~" / DIGIT / ALPHA
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// Whether a client-supplied request id may be echoed: non-empty,
/// at most [`MAX_REQUEST_ID_LEN`] bytes, token characters only
/// (so no whitespace, controls, `CRLF`, separators, or non-ASCII).
#[must_use]
pub fn is_valid_request_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_REQUEST_ID_LEN && value.bytes().all(is_token_char)
}

/// Mints a fresh request id (`UUIDv4`).
#[must_use]
pub fn mint_request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Resolves the request id for one request: the client-supplied
/// `X-Request-Id` when valid, otherwise a freshly minted one.
/// An invalid value is never returned (and so never echoed).
#[must_use]
pub fn resolve_request_id(headers: &HeaderMap) -> String {
    headers
        .get(request_id_header_name())
        .and_then(|value| value.to_str().ok())
        .filter(|value| is_valid_request_id(value))
        .map_or_else(mint_request_id, ToString::to_string)
}

/// Outermost middleware: resolves the request id, plants it as a
/// [`RequestId`] extension (and as the sanitized request header
/// downstream sees), then stamps `X-Request-Id` on the response.
/// Headers/extensions only — the body (including streams) is
/// never touched.
async fn request_id_middleware(mut request: Request<Body>, next: Next) -> Response {
    let request_id = RequestId(resolve_request_id(request.headers()));
    if let Ok(value) = HeaderValue::from_str(request_id.as_str()) {
        request
            .headers_mut()
            .insert(request_id_header_name(), value);
    }
    request.extensions_mut().insert(request_id.clone());
    let mut response = next.run(request).await;
    if let Ok(value) = HeaderValue::from_str(request_id.as_str()) {
        response
            .headers_mut()
            .insert(request_id_header_name(), value);
    }
    response
}

/// `MakeSpan` for the access-log trace layer: records `method`,
/// the path WITHOUT the query string, and the `request_id`
/// extension (empty when the span maker somehow runs without
/// the middleware — defense in depth, never a query leak).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ScrubbedMakeSpan;

impl<B> MakeSpan<B> for ScrubbedMakeSpan {
    fn make_span(&mut self, request: &Request<B>) -> Span {
        let request_id = request
            .extensions()
            .get::<RequestId>()
            .map_or("", |id| id.as_str());
        tracing::span!(
            Level::INFO,
            "request",
            method = %request.method(),
            path = %request.uri().path(),
            request_id = %request_id,
        )
    }
}

/// Builds the query-scrubbed access-log layer: `INFO` span (see
/// [`ScrubbedMakeSpan`]), `INFO` started/finished events, and no
/// per-chunk logging (the default body-chunk hook is a no-op in
/// `tower-http` 0.6; the end-of-stream hook is disabled so
/// streaming responses emit only the connect-time pair).
#[must_use]
pub(crate) fn trace_layer() -> TraceLayer<
    tower_http::classify::SharedClassifier<tower_http::classify::ServerErrorsAsFailures>,
    ScrubbedMakeSpan,
    DefaultOnRequest,
    DefaultOnResponse,
    (),
    (),
    tower_http::trace::DefaultOnFailure,
> {
    TraceLayer::new_for_http()
        .make_span_with(ScrubbedMakeSpan)
        .on_request(DefaultOnRequest::new().level(Level::INFO))
        .on_response(DefaultOnResponse::new().level(Level::INFO))
        .on_body_chunk(())
        .on_eos(())
}

/// Applies the S-10 outermost layer stack (access-log trace,
/// then request-id — last-added runs first in `axum`, so the
/// request id is resolved and planted as an extension before
/// the trace span is created, and the response header is
/// stamped after every inner layer, auth included).
pub(crate) fn instrument(router: axum::Router) -> axum::Router {
    router
        .layer(trace_layer())
        .layer(middleware::from_fn(request_id_middleware))
}

#[cfg(test)]
mod tests {
    use super::{MAX_REQUEST_ID_LEN, is_valid_request_id, mint_request_id, resolve_request_id};
    use axum::http::{HeaderMap, HeaderValue};

    #[test]
    fn valid_request_ids_echo() {
        assert!(is_valid_request_id("req-1"));
        assert!(is_valid_request_id("550e8400-e29b-41d4-a716-446655440000"));
        assert!(is_valid_request_id("a.b_c~d|e`f'g*h+i!j#k$l%m&n^o"));
        assert!(is_valid_request_id(&"x".repeat(MAX_REQUEST_ID_LEN)));
    }

    #[test]
    fn invalid_request_ids_are_rejected() {
        assert!(!is_valid_request_id(""));
        assert!(!is_valid_request_id(&"x".repeat(MAX_REQUEST_ID_LEN + 1)));
        assert!(!is_valid_request_id("has space"));
        assert!(!is_valid_request_id("tab\there"));
        assert!(!is_valid_request_id("line\nbreak"));
        assert!(!is_valid_request_id("carriage\rreturn"));
        assert!(!is_valid_request_id("ctrl\u{1}char"));
        assert!(!is_valid_request_id("del\u{7f}char"));
        assert!(!is_valid_request_id("non-ascii-é"));
        assert!(!is_valid_request_id("slash/not-token"));
        assert!(!is_valid_request_id("colon:not-token"));
        assert!(!is_valid_request_id("equals=not-token"));
    }

    #[test]
    fn minted_ids_are_uuid_shaped_and_valid() {
        let minted = mint_request_id();
        assert_eq!(minted.len(), 36);
        assert!(is_valid_request_id(&minted), "minted: {minted}");
        assert_eq!(minted.as_bytes()[14..15], *b"4", "uuid v4: {minted}");
        assert_ne!(mint_request_id(), mint_request_id());
    }

    #[test]
    fn resolve_echoes_valid_and_replaces_invalid() {
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", HeaderValue::from_static("client-chosen-1"));
        assert_eq!(resolve_request_id(&headers), "client-chosen-1");

        // Absent ⇒ minted.
        let minted = resolve_request_id(&HeaderMap::new());
        assert!(is_valid_request_id(&minted), "minted: {minted}");

        // Oversized ⇒ replaced, never echoed.
        let oversized = "y".repeat(MAX_REQUEST_ID_LEN + 1);
        headers.insert(
            "x-request-id",
            HeaderValue::from_str(&oversized).expect("ascii header"),
        );
        let resolved = resolve_request_id(&headers);
        assert_ne!(resolved, oversized);
        assert!(is_valid_request_id(&resolved));

        // Whitespace/control-laden ⇒ replaced.
        headers.insert("x-request-id", HeaderValue::from_static("has space"));
        let resolved = resolve_request_id(&headers);
        assert_ne!(resolved, "has space");
        assert!(is_valid_request_id(&resolved));
    }
}
