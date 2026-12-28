//! S-09 acceptance tests: pre-auth `Origin` defence for
//! state-changing requests, end to end over HTTP.
//!
//! Harness pattern as in `authz.rs`: a non-loopback *state*
//! bind (`0.0.0.0`) makes the middleware enforce credentials
//! while the test listener stays ephemeral loopback; the
//! loopback variant uses a `127.0.0.1` state bind to prove
//! the check applies there too (rebinding).

use std::sync::Arc;

use serde_json::{Value, json};
use strixd_core::Route;
use strixd_gateway::{
    GatewayState, OriginPolicy, UnavailableBackend, api_keys_from_plaintext, parse_allowed_origins,
};
use tokio::net::TcpListener;

fn test_route(alias: &str) -> Route {
    Route {
        alias: alias.to_string(),
        assignment_name: alias.to_string(),
        fallback_assignment_names: Vec::new(),
        owns_assignments: false,
        legacy_recipe_ids_json: None,
    }
}

fn allowlist(value: &str) -> OriginPolicy {
    parse_allowed_origins(Some(value)).expect("test allowlist parses")
}

fn lan_state(policy: OriginPolicy) -> GatewayState {
    // S-40: env keys are inference-scoped by default; these
    // tests exercise Origin behaviour on management routes, so
    // mint the env key as admin-scoped.
    let mut keys = api_keys_from_plaintext(&["secret".to_string()]);
    keys[0].scopes = strixd_core::KeyScope::Admin;
    GatewayState::new(
        vec![test_route("test-model")],
        keys,
        None,
        "0.0.0.0:0".parse().expect("wildcard bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("valid LAN state")
    .with_origin_policy(policy)
}

fn loopback_state(policy: OriginPolicy) -> GatewayState {
    GatewayState::new(
        vec![test_route("test-model")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("loopback bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("valid loopback state")
    .with_origin_policy(policy)
}

async fn spawn_gateway(state: GatewayState) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gateway");
    let addr = listener.local_addr().expect("gateway addr");
    let app = state.app();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("gateway serve");
    });
    (format!("http://{addr}"), handle)
}

/// `POST /api/v1/routes` with a fresh alias (a second create
/// of the same alias `409`s by design).
async fn post_route(
    client: &reqwest::Client,
    base: &str,
    alias: &str,
    origin: Option<&str>,
    bearer: Option<&str>,
) -> (u16, Value) {
    let mut request = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": alias, "recipe_ids": ["recipes/test"] }));
    if let Some(origin) = origin {
        request = request.header("Origin", origin);
    }
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.expect("create route request");
    let status = response.status().as_u16();
    let body: Value = response.json().await.expect("response json");
    (status, body)
}

#[tokio::test]
async fn lan_cross_origin_post_routes_403_before_credential_check() {
    let state = lan_state(OriginPolicy::default());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let attacker = "https://attacker.example";

    // Valid key + cross-origin: 403 in the management
    // envelope, and the raw Origin value is never echoed.
    let (status, body) =
        post_route(&client, &base, "lan-valid", Some(attacker), Some("secret")).await;
    assert_eq!(status, 403, "cross-origin POST must be 403: {body}");
    assert_eq!(body["error"]["code"], "origin_forbidden");
    assert_eq!(body["error"]["type"], "forbidden_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("message string")
            .contains("Origin"),
        "message names the policy: {body}"
    );
    assert!(
        !body.to_string().contains("attacker.example"),
        "403 body must not echo the untrusted Origin: {body}"
    );

    // Pre-auth ordering: cross-origin + WRONG key is still
    // 403 (not 401) — the probe learns nothing about
    // credential validity.
    let (status, body) = post_route(
        &client,
        &base,
        "lan-wrong-key",
        Some(attacker),
        Some("wrong-key"),
    )
    .await;
    assert_eq!(
        status, 403,
        "Origin check precedes credential check: {body}"
    );
    assert_eq!(body["error"]["code"], "origin_forbidden");

    // Cross-origin + no key: also 403, never 401.
    let (status, body) = post_route(&client, &base, "lan-no-key", Some(attacker), None).await;
    assert_eq!(status, 403);
    assert_eq!(body["error"]["code"], "origin_forbidden");

    // Malformed origins fail closed (403, no panic): the
    // sandboxed-iframe `null` origin and a path-carrying
    // attacker-crafted value.
    for (alias, origin) in [
        ("lan-null-origin", "null"),
        ("lan-path-origin", "https://127.0.0.1:8080/evil/path"),
        ("lan-ftp-origin", "ftp://127.0.0.1:8080"),
    ] {
        let (status, body) = post_route(&client, &base, alias, Some(origin), Some("secret")).await;
        assert_eq!(status, 403, "malformed Origin {origin:?}: {body}");
        assert_eq!(body["error"]["code"], "origin_forbidden");
    }
    handle.abort();
}

#[tokio::test]
async fn loopback_cross_origin_post_routes_403_same_and_no_origin_pass() {
    let state = loopback_state(OriginPolicy::default());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Loopback is NOT exempt: a browser page on another
    // origin POSTing to the loopback daemon (rebinding/CSRF)
    // is refused even though no credential is required here.
    let (status, body) = post_route(
        &client,
        &base,
        "loop-cross",
        Some("https://attacker.example"),
        None,
    )
    .await;
    assert_eq!(status, 403, "loopback cross-origin POST: {body}");
    assert_eq!(body["error"]["code"], "origin_forbidden");

    // No Origin (curl/scripts): unaffected on loopback.
    let (status, body) = post_route(&client, &base, "loop-no-origin", None, None).await;
    assert_eq!(status, 201, "no-Origin POST must pass: {body}");

    // Same-origin (Origin == Host, the embedded WebUI shape):
    // passes. `base` is exactly scheme://127.0.0.1:port.
    let (status, body) = post_route(&client, &base, "loop-same-origin", Some(&base), None).await;
    assert_eq!(status, 201, "same-origin POST must pass: {body}");
    handle.abort();
}

#[tokio::test]
async fn lan_no_origin_same_host_and_allowlisted_origins_pass() {
    let state = lan_state(OriginPolicy::default());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // No Origin + valid key on LAN: existing flows unaffected.
    let (status, body) = post_route(&client, &base, "lan-no-origin", None, Some("secret")).await;
    assert_eq!(status, 201, "no-Origin LAN POST: {body}");

    // IP-literal same-origin (Origin == Host) + valid key.
    let (status, body) =
        post_route(&client, &base, "lan-same-host", Some(&base), Some("secret")).await;
    assert_eq!(status, 201, "same-host LAN POST: {body}");
    handle.abort();

    // Allowlisted cross-origin passes; a DNS-name same-host
    // pair (rebinding shape: Origin host == Host header host,
    // both DNS names) does NOT pass unless allowlisted.
    let state = lan_state(allowlist("https://ui.example.com"));
    let (base, handle) = spawn_gateway(state).await;
    let (status, body) = post_route(
        &client,
        &base,
        "lan-allowlisted",
        Some("https://ui.example.com"),
        Some("secret"),
    )
    .await;
    assert_eq!(status, 201, "allowlisted Origin POST: {body}");

    let dns_request = async |alias: &str| {
        let response = client
            .post(format!("{base}/api/v1/routes"))
            .header("Origin", "http://evil.example:8080")
            .header("Host", "evil.example:8080")
            .bearer_auth("secret")
            .json(&json!({ "alias": alias, "recipe_ids": ["recipes/test"] }))
            .send()
            .await
            .expect("dns-host request");
        let status = response.status().as_u16();
        let body: Value = response.json().await.expect("dns-host json");
        (status, body)
    };
    let (status, body) = dns_request("lan-dns-rebinding").await;
    assert_eq!(
        status, 403,
        "DNS-name same-host must not pass (rebinding): {body}"
    );
    assert_eq!(body["error"]["code"], "origin_forbidden");
    handle.abort();

    // The same DNS origin explicitly allowlisted passes.
    let state = lan_state(allowlist("http://evil.example:8080"));
    let (base, handle) = spawn_gateway(state).await;
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .header("Origin", "http://evil.example:8080")
        .header("Host", "evil.example:8080")
        .bearer_auth("secret")
        .json(&json!({ "alias": "lan-dns-allowlisted", "recipe_ids": ["recipes/test"] }))
        .send()
        .await
        .expect("allowlisted dns request");
    assert_eq!(response.status().as_u16(), 201);
    handle.abort();
}

#[tokio::test]
async fn inference_surfaces_use_their_own_403_envelopes() {
    let state = lan_state(OriginPolicy::default());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let attacker = "https://attacker.example";

    // OpenAI surface: /v1/chat/completions cross-origin
    // state-changing POST ⇒ 403 OpenAI envelope.
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("Origin", attacker)
        .bearer_auth("secret")
        .json(&json!({ "model": "test-model", "messages": [] }))
        .send()
        .await
        .expect("chat completions request");
    assert_eq!(response.status().as_u16(), 403);
    let body: Value = response.json().await.expect("chat completions json");
    assert_eq!(body["error"]["code"], "origin_forbidden");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("message")
            .contains("Origin")
    );

    // Anthropic surface: /v1/messages cross-origin ⇒ 403 in
    // the Anthropic envelope (api_error type, no code field).
    let response = client
        .post(format!("{base}/v1/messages"))
        .header("Origin", attacker)
        .bearer_auth("secret")
        .json(&json!({ "model": "test-model", "messages": [] }))
        .send()
        .await
        .expect("messages request");
    assert_eq!(response.status().as_u16(), 403);
    let body: Value = response.json().await.expect("messages json");
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "api_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("message")
            .contains("Origin")
    );
    assert!(
        body["error"].get("code").is_none(),
        "Anthropic envelope carries no code field: {body}"
    );

    // count_tokens is on the Anthropic envelope too.
    let response = client
        .post(format!("{base}/v1/messages/count_tokens"))
        .header("Origin", attacker)
        .bearer_auth("secret")
        .json(&json!({ "model": "test-model", "messages": [] }))
        .send()
        .await
        .expect("count_tokens request");
    assert_eq!(response.status().as_u16(), 403);
    let body: Value = response.json().await.expect("count_tokens json");
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "api_error");
    assert!(
        body["error"].get("code").is_none(),
        "Anthropic envelope carries no code field: {body}"
    );

    // GET is exempt: cross-origin models list with a valid
    // credential still answers 200.
    let response = client
        .get(format!("{base}/v1/models"))
        .header("Origin", attacker)
        .bearer_auth("secret")
        .send()
        .await
        .expect("models request");
    assert_eq!(response.status().as_u16(), 200);

    // OPTIONS is exempt from the Origin check (preflight has
    // its own semantics; no CORS layer exists): with a valid
    // credential it reaches method routing and answers 405 —
    // never the Origin 403.
    let response = client
        .request(reqwest::Method::OPTIONS, format!("{base}/v1/models"))
        .header("Origin", attacker)
        .bearer_auth("secret")
        .send()
        .await
        .expect("options request");
    assert_eq!(response.status().as_u16(), 405);
    handle.abort();
}

#[tokio::test]
async fn spa_fallback_post_is_outside_origin_scope() {
    // Public-class scope: the SPA fallback sits outside the
    // auth layers, so a non-GET there keeps answering the
    // handler's 404 (not an Origin 403).
    let state = loopback_state(OriginPolicy::default());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/some/spa/route"))
        .header("Origin", "https://attacker.example")
        .send()
        .await
        .expect("spa post request");
    assert_eq!(response.status().as_u16(), 404);
    let body: Value = response.json().await.expect("spa post json");
    assert_eq!(body["error"]["code"], "not_found");
    handle.abort();
}

#[test]
fn invalid_allowlist_entry_is_a_boot_error_at_parse_level() {
    // Fail-loud seam (also unit-tested in `origin.rs`): the
    // env parse must error, never silently skip, so the CLI
    // serve arm refuses to boot on a typo.
    let err = parse_allowed_origins(Some("https://ok.example, bogus-entry"))
        .expect_err("invalid entry must error");
    assert!(err.to_string().contains("bogus-entry"), "got: {err}");
    assert!(parse_allowed_origins(Some("https://ok.example")).is_ok());
    assert!(parse_allowed_origins(None).is_ok());
}

fn authority(base: &str) -> String {
    base.trim_start_matches("http://").to_string()
}

#[tokio::test]
async fn loopback_rejects_foreign_host_and_origin_on_management_reads() {
    let state = loopback_state(OriginPolicy::default());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let host = authority(&base);

    // DNS rebinding: foreign Host on loopback management reads.
    for path in ["/api/v1/keys", "/api/v1/slots", "/metrics"] {
        let response = client
            .get(format!("{base}{path}"))
            .header("Host", "evil.example:18621")
            .send()
            .await
            .expect("foreign host request");
        assert_eq!(response.status().as_u16(), 403, "GET {path} evil Host");
        let body: Value = response.json().await.expect("host forbidden json");
        assert_eq!(body["error"]["code"], "host_forbidden", "{path}: {body}");
    }

    // Cross-origin GET on sensitive management reads is rejected even
    // when the Host is a trusted loopback literal.
    for path in ["/api/v1/keys", "/api/v1/slots", "/metrics"] {
        let response = client
            .get(format!("{base}{path}"))
            .header("Host", &host)
            .header("Origin", "https://attacker.example")
            .send()
            .await
            .expect("cross-origin read");
        assert_eq!(response.status().as_u16(), 403, "GET {path} evil Origin");
        let body: Value = response.json().await.expect("origin forbidden json");
        assert_eq!(body["error"]["code"], "origin_forbidden", "{path}: {body}");
    }

    // Legitimate loopback CLI/same-origin/localhost requests pass.
    for (label, host_header, origin) in [
        ("cli", host.clone(), None),
        ("same-origin", host.clone(), Some(base.as_str())),
        (
            "localhost",
            format!("localhost:{}", host.rsplit(':').next().unwrap_or("80")),
            None,
        ),
        ("loopback-range", "127.0.0.2:8080".to_string(), None),
        ("ipv6-loopback", "[::1]:8080".to_string(), None),
    ] {
        let mut request = client
            .get(format!("{base}/api/v1/slots"))
            .header("Host", host_header);
        if let Some(origin) = origin {
            request = request.header("Origin", origin);
        }
        let response = request.send().await.expect("trusted loopback read");
        assert_eq!(response.status().as_u16(), 200, "{label}");
    }
    handle.abort();
}

#[tokio::test]
async fn lan_rejects_foreign_host_and_cross_origin_reads_but_allows_allowlisted() {
    let state = lan_state(OriginPolicy::default());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let host = authority(&base);

    // Evil Host is rejected pre-auth (403, not 401) with or without a key.
    for bearer in [None, Some("secret")] {
        let mut request = client
            .get(format!("{base}/api/v1/keys"))
            .header("Host", "evil.example:8080");
        if let Some(key) = bearer {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.expect("evil host LAN");
        assert_eq!(response.status().as_u16(), 403, "host forbidden");
        let body: Value = response.json().await.expect("host json");
        assert_eq!(body["error"]["code"], "host_forbidden", "{body}");
    }

    // Sensitive GET cross-origin with valid credential is rejected.
    let response = client
        .get(format!("{base}/api/v1/keys"))
        .header("Host", &host)
        .header("Origin", "https://attacker.example")
        .bearer_auth("secret")
        .send()
        .await
        .expect("cross-origin LAN read");
    assert_eq!(response.status().as_u16(), 403);
    let body: Value = response.json().await.expect("origin json");
    assert_eq!(body["error"]["code"], "origin_forbidden", "{body}");
    handle.abort();

    // Allowlisted WebUI origin passes sensitive GET with trusted Host.
    let state = lan_state(allowlist("https://ui.example.com"));
    let (base, handle) = spawn_gateway(state).await;
    let response = client
        .get(format!("{base}/api/v1/slots"))
        .header("Host", "127.0.0.1:8080")
        .header("Origin", "https://ui.example.com")
        .bearer_auth("secret")
        .send()
        .await
        .expect("allowlisted LAN read");
    assert_eq!(response.status().as_u16(), 200);
    handle.abort();
}
