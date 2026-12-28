//! Issue #281 regression suite: ordered multi-recipe Route failover
//! and the Route update/delete lifecycle.

mod common;

use std::sync::Arc;

use serde_json::{Value, json};
use strixd_core::Engine;
use strixd_gateway::{GatewayState, UpstreamTarget};
use strixd_store::{AssignmentRecord, Store};

use common::{FnResponder, MockBackend, spawn_gateway, spawn_mock};

fn chat_ok_body() -> Vec<u8> {
    br#"{"id":"chatcmpl-fixture","object":"chat.completion","created":0,"model":"fixture-model","choices":[{"index":0,"message":{"role":"assistant","content":"fixture hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#.to_vec()
}

fn upstream_target(mock: &common::MockUpstream, slot_id: &str) -> UpstreamTarget {
    UpstreamTarget {
        base_url: format!("http://127.0.0.1:{}", mock.addr.port()),
        engine: Engine::LlamaCpp,
        slot_id: slot_id.to_string(),
        max_inflight: None,
    }
}

fn store_backed_state(backend: Arc<MockBackend>, store: Store) -> (GatewayState, Store) {
    let state = GatewayState::with_store(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend,
        Some(store.clone()),
    )
    .expect("valid store state");
    (state, store)
}

async fn get_json(client: &reqwest::Client, url: &str) -> (u16, Value) {
    let response = client.get(url).send().await.expect("request");
    let status = response.status().as_u16();
    let body = response.json().await.expect("json body");
    (status, body)
}

async fn post_chat(client: &reqwest::Client, base: &str, model: &str) -> (u16, Value) {
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": model,
            "messages": [{ "role": "user", "content": "hello" }],
        }))
        .send()
        .await
        .expect("chat request");
    let status = response.status().as_u16();
    let body: Value = response.json().await.expect("chat json");
    (status, body)
}

fn assignment_record(name: &str, recipe_id: &str) -> AssignmentRecord {
    AssignmentRecord {
        name: name.to_string(),
        recipe_id: recipe_id.to_string(),
        tune_ref: None,
        execution_mode: None,
        pinned: false,
        priority: None,
        max_inflight: None,
        overrides_json: None,
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_000_000,
    }
}

#[tokio::test]
async fn multi_recipe_route_fails_over_when_primary_load_fails() {
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (200_u16, "application/json", chat_ok_body())
    }))
    .await;
    let backend = Arc::new(
        MockBackend::empty()
            .with_ensure_error(
                "failover-model",
                "slot backend error: invalid slot launch: child pid 1 exited (exit status: 127) before health check passed",
            )
            .with_ensure_target(
                "failover-model#2",
                upstream_target(&mock, "failover-model%232"),
            ),
    );
    let store = Store::connect_memory().await.expect("memory store");
    let (state, _store) = store_backed_state(backend.clone(), store);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({
            "alias": "failover-model",
            "recipe_ids": ["recipes/primary", "recipes/fallback"],
        }))
        .send()
        .await
        .expect("create route");
    assert_eq!(response.status().as_u16(), 201);

    let (status, body) = post_chat(&client, &base, "failover-model").await;
    assert_eq!(status, 200, "fallback recipe must serve: {body}");
    assert_eq!(
        backend.ensure_calls(),
        vec!["failover-model", "failover-model#2"],
        "ordered failover attempts must be attempted in order"
    );
    let (_, route) = get_json(&client, &format!("{base}/api/v1/routes/failover-model")).await;
    assert_eq!(
        route["recipe_ids"],
        json!(["recipes/primary", "recipes/fallback"]),
        "route must expose the ordered chain: {route}"
    );
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn crash_looping_primary_falls_back_to_next_recipe() {
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (200_u16, "application/json", chat_ok_body())
    }))
    .await;
    let backend = Arc::new(
        MockBackend::empty()
            .with_ensure_crash_looping("crash-model", "crash-model", 30)
            .with_ensure_target("crash-model#2", upstream_target(&mock, "crash-model%232")),
    );
    let store = Store::connect_memory().await.expect("memory store");
    let (state, _store) = store_backed_state(backend.clone(), store);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({
            "alias": "crash-model",
            "recipe_ids": ["recipes/primary", "recipes/fallback"],
        }))
        .send()
        .await
        .expect("create route");
    assert_eq!(response.status().as_u16(), 201);

    let (status, body) = post_chat(&client, &base, "crash-model").await;
    assert_eq!(status, 200, "crash-loop refusal must fall back: {body}");
    assert_eq!(backend.ensure_calls(), vec!["crash-model", "crash-model#2"]);
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn route_chain_rejects_duplicates_and_overlong_chains() {
    let backend = Arc::new(MockBackend::empty());
    let store = Store::connect_memory().await.expect("memory store");
    let (state, _store) = store_backed_state(backend, store);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({
            "alias": "dup-model",
            "recipe_ids": ["recipes/a", "recipes/a"],
        }))
        .send()
        .await
        .expect("duplicate chain");
    assert_eq!(response.status().as_u16(), 400);
    let body: Value = response.json().await.expect("error json");
    assert_eq!(
        body["error"]["details"]["fields"][0]["loc"][0],
        "recipe_ids"
    );

    let too_many: Vec<String> = (0..=strixd_core::MAX_ROUTE_CHAIN_LEN)
        .map(|index| format!("recipes/{index}"))
        .collect();
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "long-model", "recipe_ids": too_many }))
        .send()
        .await
        .expect("overlong chain");
    assert_eq!(response.status().as_u16(), 400);
    let (_, routes) = get_json(&client, &format!("{base}/api/v1/routes")).await;
    assert_eq!(routes, json!([]), "refused chains must not register routes");
    handle.abort();
}

#[tokio::test]
async fn backfill_upgrades_legacy_tail_into_chain() {
    let store = Store::connect_memory().await.expect("memory store");
    store
        .upsert_assignment(&assignment_record("legacy-alias", "recipes/primary"))
        .await
        .expect("seed primary assignment");
    store
        .insert_route(&strixd_store::RouteRecord {
            alias: "legacy-alias".to_string(),
            recipe_ids_json: r#"["recipes/primary","recipes/fallback"]"#.to_string(),
            assignment_name: Some("legacy-alias".to_string()),
            fallback_assignment_names_json: None,
            owns_assignments: false,
            legacy_recipe_ids_json: Some(r#"["recipes/fallback"]"#.to_string()),
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
        })
        .await
        .expect("seed legacy route");

    let outcome = strixd_gateway::backfill_route_chains(&store)
        .await
        .expect("backfill chain");
    assert_eq!(outcome.routes_updated, 1);
    assert_eq!(outcome.assignments_created, 1);
    let route = store
        .get_route("legacy-alias")
        .await
        .expect("get route")
        .expect("route present");
    assert_eq!(
        route.fallback_assignment_names_json.as_deref(),
        Some(r#"["legacy-alias#2"]"#)
    );
    assert!(route.owns_assignments);
    let fallback = store
        .get_assignment("legacy-alias#2")
        .await
        .expect("get fallback assignment")
        .expect("fallback assignment created");
    assert_eq!(fallback.recipe_id, "recipes/fallback");
    // Idempotent second pass.
    let second = strixd_gateway::backfill_route_chains(&store)
        .await
        .expect("second backfill");
    assert_eq!(second.routes_updated, 0);
    assert_eq!(second.assignments_created, 0);
}

#[tokio::test]
async fn single_recipe_failure_does_not_try_other_assignments() {
    let backend = Arc::new(MockBackend::empty().with_ensure_error(
        "solo-model",
        "slot backend error: invalid slot launch: child pid 1 exited (exit status: 127)",
    ));
    let store = Store::connect_memory().await.expect("memory store");
    let (state, _store) = store_backed_state(backend.clone(), store);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({
            "alias": "solo-model",
            "recipe_ids": ["recipes/only"],
        }))
        .send()
        .await
        .expect("create route");
    assert_eq!(response.status().as_u16(), 201);

    let (status, body) = post_chat(&client, &base, "solo-model").await;
    assert_eq!(
        status, 503,
        "single failing recipe must surface 503: {body}"
    );
    assert_eq!(body["error"]["code"], "backend_unavailable");
    assert_eq!(
        backend.ensure_calls(),
        vec!["solo-model"],
        "no implicit alternative may be attempted"
    );
    handle.abort();
}

#[tokio::test]
async fn client_4xx_upstream_response_does_not_fail_over() {
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (
            400_u16,
            "application/json",
            br#"{"error":{"message":"bad request","type":"invalid_request_error","code":"invalid_request"}}"#.to_vec(),
        )
    }))
    .await;
    let backend = Arc::new(
        MockBackend::empty()
            .with_ensure_target("fourxx-model", upstream_target(&mock, "fourxx-model"))
            .with_ensure_target("fourxx-model#2", upstream_target(&mock, "fourxx-model%232")),
    );
    let store = Store::connect_memory().await.expect("memory store");
    let (state, _store) = store_backed_state(backend.clone(), store);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({
            "alias": "fourxx-model",
            "recipe_ids": ["recipes/primary", "recipes/fallback"],
        }))
        .send()
        .await
        .expect("create route");
    assert_eq!(response.status().as_u16(), 201);

    let (status, _body) = post_chat(&client, &base, "fourxx-model").await;
    assert_eq!(status, 400, "upstream 4xx must pass through unchanged");
    assert_eq!(
        backend.ensure_calls(),
        vec!["fourxx-model"],
        "4xx validation error must not trigger failover"
    );
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn route_missing_and_put_replace_lifecycle() {
    let backend = Arc::new(MockBackend::empty());
    let store = Store::connect_memory().await.expect("memory store");
    store
        .upsert_assignment(&assignment_record("shared", "recipes/shared"))
        .await
        .expect("seed shared assignment");
    let (state, store) = store_backed_state(backend.clone(), store);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Create a 2-recipe route.
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({
            "alias": "life-model",
            "recipe_ids": ["recipes/a", "recipes/b"],
        }))
        .send()
        .await
        .expect("create route");
    assert_eq!(response.status().as_u16(), 201);
    let body: Value = response.json().await.expect("create json");
    assert_eq!(body["recipe_ids"], json!(["recipes/a", "recipes/b"]));

    // Missing-route lifecycle statuses.
    let missing = format!("{base}/api/v1/routes/missing");
    let response = client
        .put(&missing)
        .json(&json!({ "recipe_ids": ["recipes/a"] }))
        .send()
        .await
        .expect("put missing");
    assert_eq!(response.status().as_u16(), 404);
    let response = client
        .patch(&missing)
        .json(&json!({ "recipe_ids": ["recipes/a"] }))
        .send()
        .await
        .expect("patch missing");
    assert_eq!(response.status().as_u16(), 404);
    let response = client
        .delete(&missing)
        .send()
        .await
        .expect("delete missing");
    assert_eq!(response.status().as_u16(), 404);

    // PUT replaces the ordered chain.
    let response = client
        .put(format!("{base}/api/v1/routes/life-model"))
        .json(&json!({ "recipe_ids": ["recipes/c"] }))
        .send()
        .await
        .expect("put route");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("put json");
    assert_eq!(body["recipe_id"], json!("recipes/c"));
    let (status, route) = get_json(&client, &format!("{base}/api/v1/routes/life-model")).await;
    assert_eq!(status, 200);
    assert_eq!(route["recipe_id"], json!("recipes/c"));
    assert_eq!(
        store
            .get_assignment("life-model")
            .await
            .expect("get assignment")
            .expect("primary assignment")
            .recipe_id,
        "recipes/c"
    );
    assert_eq!(
        store
            .get_assignment("life-model#2")
            .await
            .expect("get old tail assignment"),
        None,
        "removed fallback assignment must be cleaned up"
    );
    handle.abort();
}

#[tokio::test]
async fn route_patch_chain_and_assignment_lifecycle() {
    let backend = Arc::new(MockBackend::empty());
    let store = Store::connect_memory().await.expect("memory store");
    store
        .upsert_assignment(&assignment_record("shared", "recipes/shared"))
        .await
        .expect("seed shared assignment");
    let (state, store) = store_backed_state(backend.clone(), store);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "life-model", "recipe_ids": ["recipes/a", "recipes/b"] }))
        .send()
        .await
        .expect("create route");
    assert_eq!(response.status().as_u16(), 201);

    // PATCH updates the chain (order preserved).
    let response = client
        .patch(format!("{base}/api/v1/routes/life-model"))
        .json(&json!({ "recipe_ids": ["recipes/d", "recipes/e"] }))
        .send()
        .await
        .expect("patch route");
    assert_eq!(response.status().as_u16(), 200);
    let (_, route) = get_json(&client, &format!("{base}/api/v1/routes/life-model")).await;
    assert_eq!(route["recipe_ids"], json!(["recipes/d", "recipes/e"]));
    assert_eq!(
        store
            .get_assignment("life-model#2")
            .await
            .expect("get fallback assignment")
            .expect("fallback assignment")
            .recipe_id,
        "recipes/e"
    );

    // PATCH to an explicit Assignment binding frees the owned chain.
    let response = client
        .patch(format!("{base}/api/v1/routes/life-model"))
        .json(&json!({ "assignment_name": "shared" }))
        .send()
        .await
        .expect("patch to assignment");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("patch assignment json");
    assert_eq!(body["assignment_name"], json!("shared"));
    assert_eq!(body["recipe_id"], json!("recipes/shared"));
    assert_eq!(
        store
            .get_assignment("life-model")
            .await
            .expect("get freed assignment"),
        None
    );
    assert_eq!(
        store
            .get_assignment("life-model#2")
            .await
            .expect("get freed fallback assignment"),
        None
    );
    handle.abort();
}

#[tokio::test]
async fn route_validation_and_delete_lifecycle() {
    let backend = Arc::new(MockBackend::empty());
    let store = Store::connect_memory().await.expect("memory store");
    store
        .upsert_assignment(&assignment_record("shared", "recipes/shared"))
        .await
        .expect("seed shared assignment");
    let (state, store) = store_backed_state(backend.clone(), store);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "life-model", "assignment_name": "shared" }))
        .send()
        .await
        .expect("create route");
    assert_eq!(response.status().as_u16(), 201);

    // Alias mismatch and ambiguous PATCH are 400.
    let response = client
        .put(format!("{base}/api/v1/routes/life-model"))
        .json(&json!({ "alias": "other", "recipe_ids": ["recipes/a"] }))
        .send()
        .await
        .expect("alias mismatch");
    assert_eq!(response.status().as_u16(), 400);
    let response = client
        .patch(format!("{base}/api/v1/routes/life-model"))
        .json(&json!({ "assignment_name": "shared", "recipe_ids": ["recipes/a"] }))
        .send()
        .await
        .expect("ambiguous patch");
    assert_eq!(response.status().as_u16(), 400);

    // DELETE removes the route but leaves the explicit shared Assignment.
    let response = client
        .delete(format!("{base}/api/v1/routes/life-model"))
        .send()
        .await
        .expect("delete route");
    assert_eq!(response.status().as_u16(), 200);
    let (status, _) = get_json(&client, &format!("{base}/api/v1/routes/life-model")).await;
    assert_eq!(status, 404);
    assert_eq!(
        store.get_route("life-model").await.expect("get route"),
        None
    );
    assert!(
        store
            .get_assignment("shared")
            .await
            .expect("get shared assignment")
            .is_some(),
        "explicit assignment must not be deleted with the route"
    );
    let response = client
        .delete(format!("{base}/api/v1/routes/life-model"))
        .send()
        .await
        .expect("delete missing route");
    assert_eq!(response.status().as_u16(), 404);
    handle.abort();
}

#[tokio::test]
async fn delete_route_cleans_owned_assignments_and_refuses_referenced_ones() {
    let backend = Arc::new(MockBackend::empty());
    let store = Store::connect_memory().await.expect("memory store");
    let (state, store) = store_backed_state(backend.clone(), store);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "owned-model", "recipe_ids": ["recipes/a", "recipes/b"] }))
        .send()
        .await
        .expect("create owned route");
    assert_eq!(response.status().as_u16(), 201);
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "peer-model", "assignment_name": "owned-model" }))
        .send()
        .await
        .expect("create referencing route");
    assert_eq!(response.status().as_u16(), 201);

    // Owned assignment referenced by another route: 409 conflict.
    let response = client
        .delete(format!("{base}/api/v1/routes/owned-model"))
        .send()
        .await
        .expect("delete referenced route");
    assert_eq!(response.status().as_u16(), 409);
    assert!(
        store
            .get_route("owned-model")
            .await
            .expect("route remains")
            .is_some()
    );

    // Dropping the referenced owned chain on update also conflicts 409.
    let response = client
        .put(format!("{base}/api/v1/routes/owned-model"))
        .json(&json!({ "recipe_ids": ["recipes/other"] }))
        .send()
        .await
        .expect("update referenced route");
    assert_eq!(response.status().as_u16(), 409);

    // Remove the reference, then deleting cleans every owned assignment.
    let response = client
        .delete(format!("{base}/api/v1/routes/peer-model"))
        .send()
        .await
        .expect("delete peer route");
    assert_eq!(response.status().as_u16(), 200);
    let response = client
        .delete(format!("{base}/api/v1/routes/owned-model"))
        .send()
        .await
        .expect("delete owned route");
    assert_eq!(response.status().as_u16(), 200);
    for name in ["owned-model", "owned-model#2"] {
        assert_eq!(
            store
                .get_assignment(name)
                .await
                .expect("get owned assignment"),
            None,
            "owned assignment {name} must be cleaned up"
        );
    }
    let (_, routes) = get_json(&client, &format!("{base}/api/v1/routes")).await;
    assert_eq!(routes, json!([]));
    handle.abort();
}
