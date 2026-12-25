//! W2-05 usage query API (issue #163): `GET /api/v1/usage`
//! rollup + buckets over the W2-04 ledger, filter validation,
//! and the live `usage` event on the S-41 bus. Exercised
//! end-to-end over HTTP against a store-backed gateway seeded
//! through the real dispatch path (shared harness).

mod common;

use std::sync::Arc;

use futures_util::StreamExt;
use serde_json::{Value, json};
use strixd_core::Engine;
use strixd_gateway::GatewayState;
use strixd_store::{Store, UsageRecord};

use common::{FnResponder, MockBackend, spawn_gateway, spawn_mock, test_route};

fn loopback_store_state(
    store: Store,
    routes: Vec<strixd_core::Route>,
    backend: MockBackend,
) -> GatewayState {
    GatewayState::with_store(
        routes,
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(backend),
        Some(store),
    )
    .expect("valid state")
}

fn seed(ts_ms: i64, route: &str, tokens: Option<(i64, i64, i64)>, outcome: &str) -> UsageRecord {
    UsageRecord {
        id: 0,
        ts_ms,
        request_id: None,
        route_alias: Some(route.to_string()),
        assignment_name: Some(route.to_string()),
        recipe_id: Some("recipes/test".to_string()),
        engine: "llama-cpp".to_string(),
        slot_id: Some("slot-1".to_string()),
        endpoint: "chat-completions".to_string(),
        stream: false,
        outcome: outcome.to_string(),
        http_status: Some(200),
        prompt_tokens: tokens.map(|t| t.0),
        completion_tokens: tokens.map(|t| t.1),
        total_tokens: tokens.map(|t| t.2),
        tokens_source: if tokens.is_some() {
            "upstream".to_string()
        } else {
            "unknown".to_string()
        },
        ttft_ms: Some(10.0),
        duration_ms: Some(25.0),
        error_kind: None,
    }
}

async fn seeded_state() -> (Store, GatewayState) {
    let store = Store::connect_memory().await.expect("memory store");
    let hour = 3_600_000_i64;
    let t0 = hour * 10;
    for row in [
        seed(t0, "alpha", Some((11, 3, 14)), "ok"),
        seed(t0 + 1_000, "alpha", None, "ok"),
        seed(t0 + hour + 1_000, "beta", Some((5, 5, 10)), "error"),
    ] {
        store.insert_usage_event(&row).await.expect("seed usage");
    }
    let state = loopback_store_state(
        store.clone(),
        Vec::<strixd_core::Route>::new(),
        MockBackend::empty(),
    );
    (store, state)
}

#[tokio::test]
async fn usage_rollup_endpoint_splits_provenance() {
    let (_store, state) = seeded_state().await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .get(format!("{base}/api/v1/usage"))
        .send()
        .await
        .expect("usage request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("usage json");
    assert_eq!(body["sample_count"], json!(3));
    assert_eq!(body["ok_count"], json!(2));
    assert_eq!(body["error_count"], json!(1));
    assert_eq!(body["upstream_count"], json!(2));
    assert_eq!(body["unknown_count"], json!(1));
    assert_eq!(body["prompt_tokens"], json!(16));
    assert_eq!(body["total_tokens"], json!(24));
    assert_eq!(body["tokens_source"], json!("upstream"));
    assert_eq!(
        body["buckets"],
        Value::Null,
        "no bucket param → no buckets key"
    );
    handle.abort();
}

#[tokio::test]
async fn usage_buckets_and_filters() {
    let (_store, state) = seeded_state().await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .get(format!("{base}/api/v1/usage?bucket=hour&route=alpha"))
        .send()
        .await
        .expect("usage buckets request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("usage json");
    assert_eq!(body["sample_count"], json!(2), "route filter applies");
    let buckets = body["buckets"].as_array().expect("buckets array");
    assert_eq!(buckets.len(), 1, "beta hour filtered out");
    assert_eq!(buckets[0]["sample_count"], json!(2));
    assert_eq!(buckets[0]["upstream_count"], json!(1));
    assert_eq!(buckets[0]["unknown_count"], json!(1));
    assert_eq!(body["bucket_ms"], json!(3_600_000));
    handle.abort();
}

#[tokio::test]
async fn usage_endpoint_rejects_bad_params() {
    let (_store, state) = seeded_state().await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    for (suffix, field) in [
        ("?since=-1", "since"),
        ("?until=abc", "until"),
        ("?since=200&until=100", "until"),
        ("?outcome=nope", "outcome"),
        ("?bucket=week", "bucket"),
    ] {
        let response = client
            .get(format!("{base}/api/v1/usage{suffix}"))
            .send()
            .await
            .expect("usage request");
        assert_eq!(response.status().as_u16(), 400, "{suffix} must 400");
        let body: Value = response.json().await.expect("error json");
        let fields = body["error"]["details"]["fields"]
            .as_array()
            .expect("field errors");
        assert!(
            fields.iter().any(|f| f["loc"] == json!([field])),
            "{suffix}: expected field error for {field}, got {fields:?}"
        );
    }
    // Unknown query fields: axum's serde rejection (plain-text 400).
    let response = client
        .get(format!("{base}/api/v1/usage?bogus=1"))
        .send()
        .await
        .expect("usage request");
    assert_eq!(response.status().as_u16(), 400, "unknown field must 400");
    handle.abort();
}

#[tokio::test]
async fn usage_event_rides_the_bus_after_dispatch() {
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (
            200_u16,
            "application/json",
            br#"{"id":"x","choices":[{"message":{"role":"assistant","content":"ok"}}],"usage":{"prompt_tokens":9,"completion_tokens":1,"total_tokens":10}}"#
                .to_vec(),
        )
    }))
    .await;
    let backend = MockBackend::new(&mock, Engine::LlamaCpp);
    let store = Store::connect_memory().await.expect("memory store");
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Subscribe to the bus first (S-41 subscribe-then-live).
    let mut stream = client
        .get(format!("{base}/api/v1/events?type=usage"))
        .send()
        .await
        .expect("events request")
        .bytes_stream();

    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(r#"{"model":"test-model","messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .expect("chat request");
    assert_eq!(response.status().as_u16(), 200);
    let _ = response.text().await.expect("chat body");

    // Read frames until the usage event lands (epoch frame first).
    let mut text = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !text.contains("\"type\":\"usage\"") && tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(std::time::Duration::from_millis(200), stream.next()).await {
            Ok(Some(Ok(chunk))) => text.push_str(&String::from_utf8_lossy(&chunk)),
            Ok(Some(Err(error))) => panic!("events stream error: {error}"),
            Ok(None) => break,
            Err(_) => {}
        }
    }
    assert!(
        text.contains("\"type\":\"usage\""),
        "usage event on bus (typed events ride data: with a type field): {text}"
    );
    assert!(
        text.contains("\"prompt_tokens\":9"),
        "payload tokens: {text}"
    );
    assert!(text.contains("\"tokens_source\":\"upstream\""));
    handle.abort();
    mock.stop();
}
