//! MB-07 / PB-17: MCP tool-surface contract, tool-defaults schema,
//! capability gating and security negative tests.
//!
//! Test structure adapted from `MBufo` (`tests/test_params.py`,
//! `tests/test_list_changed.py`; commit
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b`, MIT).

// Adapted from MBufo (dardeaw/MBufo commit 235c2736e5a3eb2a1a9e14245f09733e7db81d3b, MIT).
mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::Method;
use futures_util::StreamExt;
use serde_json::{Value, json};
use strixd_core::{
    ArtifactTier, Assignment, Engine, FootprintSource, Recipe, RecipeArtifact, RecipeMemory,
    RecipeTask, Route, Slot, SlotState, StrixdConfig, ToolCapability, TuneOverrides,
};
use strixd_gateway::mcp::{MAX_MCP_BODY_BYTES, McpPolicy, hint_for_status, tool_route_bindings};
use strixd_gateway::{GatewayState, authz::ROUTE_CLASSES};

use common::{FnResponder, MockBackend, spawn_gateway, spawn_mock};

fn config_with_mcp(enabled: bool, expose_organ_tools: bool) -> StrixdConfig {
    let mut config = StrixdConfig::default();
    config.mcp.enabled = enabled;
    config.mcp.expose_organ_tools = expose_organ_tools;
    config
}

fn recipe(id: &str, task: RecipeTask) -> Recipe {
    Recipe {
        schema: "strixd.recipe.v2".to_string(),
        id: id.to_string(),
        name: format!("Recipe {id}"),
        engine: Engine::LlamaCpp,
        task,
        revision: None,
        sha256: None,
        memory: RecipeMemory {
            estimated_ram_gib: 1.0,
            min_host_ram_gib: 32,
            context_assumption: None,
            kv_mib_per_1k_tokens: None,
            source: FootprintSource::default(),
            measured_on: None,
        },
        artifacts: vec![RecipeArtifact {
            kind: "weights".to_string(),
            tier: ArtifactTier::ModelDir,
            source: "local://model.gguf".to_string(),
            revision: None,
            sha256: None,
        }],
        overlays: Vec::new(),
        drafter: None,
        vision: None,
    }
}

fn assignment(name: &str, recipe_id: &str) -> Assignment {
    Assignment {
        name: name.to_string(),
        recipe_id: recipe_id.to_string(),
        tune_ref: None,
        execution_mode: None,
        pinned: false,
        priority: None,
        overrides: TuneOverrides::default(),
        max_inflight: None,
    }
}

fn route(alias: &str, assignment_name: &str) -> Route {
    Route {
        alias: alias.to_string(),
        assignment_name: assignment_name.to_string(),
        fallback_assignment_names: Vec::new(),
        owns_assignments: false,
        legacy_recipe_ids_json: None,
    }
}

fn running_slot(id: &str, recipe_id: &str) -> Slot {
    Slot {
        id: id.to_string(),
        recipe_id: recipe_id.to_string(),
        engine: Engine::LlamaCpp,
        state: SlotState::Running,
        pinned: false,
        estimated_ram_bytes: 1024,
        pid: Some(4242),
        last_used_at_unix_ms: 1_700_000_000_000,
        stalled: false,
        requests_served: 0,
        requests_failed: 0,
        last_ttft_ms: None,
        failure_reason: None,
    }
}

fn temp_config_path(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "strixd-mcp-test-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.join("config.toml")
}

async fn rpc(client: &reqwest::Client, base: &str, method: &str, params: Value) -> (u16, Value) {
    let response = client
        .post(format!("{base}/mcp/admin"))
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .expect("mcp request");
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    (status, body)
}

async fn call_tool(client: &reqwest::Client, base: &str, name: &str, arguments: Value) -> Value {
    let (status, body) = rpc(
        client,
        base,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await;
    assert_eq!(status, 200, "tools/call HTTP status: {body}");
    body["result"].clone()
}

fn response_for(path: &str) -> (u16, &'static str, Vec<u8>) {
    let body = match path {
        "/v1/embeddings" => json!({
            "object": "list",
            "data": [{"object": "embedding", "index": 0, "embedding": [0.1, 0.2]}],
            "model": "embed-alias",
            "usage": {"prompt_tokens": 1, "total_tokens": 1}
        }),
        "/v1/rerank" => json!({
            "results": [{"index": 0, "relevance_score": 0.9}],
            "model": "rerank-alias"
        }),
        _ => json!({"error": {"message": "unexpected path"}}),
    };
    let status = if path.starts_with("/v1/") { 200 } else { 404 };
    (
        status,
        "application/json",
        serde_json::to_vec(&body).expect("json"),
    )
}

#[tokio::test]
async fn catalog_drift_guard_matches_route_classes_and_schema_endpoint() {
    let state = GatewayState::new(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(MockBackend::empty()),
    )
    .expect("state")
    .with_config(config_with_mcp(true, false));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let bindings = tool_route_bindings();
    assert_eq!(bindings.len(), 8);
    for (tool, method, pattern) in &bindings {
        let method = Method::from_bytes(method.as_bytes()).expect("method");
        assert!(
            ROUTE_CLASSES.iter().any(|entry| {
                entry.pattern == *pattern
                    && (entry.method.is_none() || entry.method.as_ref() == Some(&method))
            }),
            "tool {tool} projects {method} {pattern}, which is not in ROUTE_CLASSES"
        );
    }
    let names: Vec<&str> = bindings.iter().map(|(name, _, _)| *name).collect();
    assert_eq!(
        names,
        vec![
            "strixd_status",
            "strixd_slots_list",
            "strixd_memory_status",
            "strixd_routes_list",
            "strixd_recipes_list",
            "strixd_doctor",
            "strixd_embed",
            "strixd_rerank",
        ]
    );

    let response = client
        .get(format!("{base}/api/v1/tool-defaults"))
        .send()
        .await
        .expect("schema request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("schema body");
    assert_eq!(body["schema_version"], "strixd.tool_defaults.v1");
    assert_eq!(body["operator_only"], true);
    assert_eq!(body["capabilities"]["llm"], json!([]));
    let embedding = body["capabilities"]["embedding"]
        .as_array()
        .expect("embedding");
    assert!(embedding.iter().any(|row| row["key"] == "encoding_format"
        && row["kind"] == "enum"
        && row["default"] == "float"));
    assert!(
        embedding
            .iter()
            .any(|row| row["key"] == "dimensions" && row["kind"] == "int" && row["min"] == 1)
    );
    assert_eq!(body["defaults"], json!([]));
    handle.abort();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn mcp_disabled_by_default_and_enabled_surface_contract() {
    let disabled = GatewayState::new(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(MockBackend::empty()),
    )
    .expect("state");
    let (base, handle) = spawn_gateway(disabled).await;
    let client = reqwest::Client::new();
    let (status, body) = rpc(&client, &base, "initialize", json!({})).await;
    assert_eq!(status, 404);
    assert_eq!(body["error"]["code"], "mcp_disabled");
    let response = client
        .get(format!("{base}/mcp/admin"))
        .send()
        .await
        .expect("sse disabled");
    assert_eq!(response.status().as_u16(), 404);
    handle.abort();

    let state = GatewayState::new(
        vec![route("embed-alias", "embed-assignment")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(MockBackend::empty()),
    )
    .expect("state")
    .with_config(config_with_mcp(true, false));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let (status, initialize) = rpc(
        &client,
        &base,
        "initialize",
        json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(initialize["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(
        initialize["result"]["capabilities"]["tools"]["listChanged"],
        true
    );
    assert_eq!(initialize["result"]["serverInfo"]["name"], "strixd-admin");
    assert!(
        initialize["result"]["instructions"]
            .as_str()
            .is_some_and(|text| text.contains("strixd_status"))
    );

    let (status, list) = rpc(&client, &base, "tools/list", json!({})).await;
    assert_eq!(status, 200);
    let tools = list["result"]["tools"].as_array().expect("tools");
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(
        names,
        vec![
            "strixd_status",
            "strixd_slots_list",
            "strixd_memory_status",
            "strixd_routes_list",
            "strixd_recipes_list",
            "strixd_doctor",
        ],
        "organ tools must stay hidden behind the double gate"
    );
    for tool in tools {
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
    }
    // Stable on repeat.
    let (_, repeat) = rpc(&client, &base, "tools/list", json!({})).await;
    assert_eq!(repeat["result"]["tools"].as_array().map(Vec::len), Some(6));

    let status_result = call_tool(&client, &base, "strixd_status", json!({})).await;
    assert!(status_result.get("isError").is_none());
    assert_eq!(status_result["structuredContent"]["mcp"]["enabled"], true);
    assert_eq!(
        status_result["structuredContent"]["mcp"]["expose_organ_tools"],
        false
    );
    let embedding = &status_result["structuredContent"]["capabilities"]["embedding"];
    assert_eq!(embedding["ready"], false);
    assert_eq!(embedding["exposed_as_tool"], false);
    assert_eq!(embedding["using_default_params"], true);
    assert!(
        embedding["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("no route"))
    );
    let llm = &status_result["structuredContent"]["capabilities"]["llm"];
    assert_eq!(llm["exposed_as_tool"], false);
    assert!(
        llm["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("state-only"))
    );
    assert!(
        !status_result["structuredContent"]
            .to_string()
            .to_ascii_lowercase()
            .contains("bearer")
    );

    // Hidden tool call explains the double gate instead of hiding silently.
    let denied = call_tool(&client, &base, "strixd_embed", json!({"input": "hi"})).await;
    assert_eq!(denied["isError"], true);
    assert_eq!(
        denied["structuredContent"]["error"]["code"],
        "policy_denied"
    );
    assert!(
        denied["structuredContent"]["error"]["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("expose_organ_tools"))
    );

    let unknown = call_tool(&client, &base, "nope", json!({})).await;
    assert_eq!(unknown["isError"], true);
    assert_eq!(
        unknown["structuredContent"]["error"]["code"],
        "unknown_tool"
    );
    assert!(
        unknown["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("tools/list") && text.contains("strixd_status"))
    );

    // Protocol errors stay protocol errors.
    let invalid_json = client
        .post(format!("{base}/mcp/admin"))
        .body("{not json")
        .send()
        .await
        .expect("bad json");
    assert_eq!(invalid_json.status().as_u16(), 400);
    let bad_json_body: Value = invalid_json.json().await.expect("bad json body");
    assert_eq!(bad_json_body["error"]["code"], -32700);
    for bad_envelope in [
        json!({"id": 1, "method": "initialize"}),
        json!({"jsonrpc": "1.0", "id": 1, "method": "initialize"}),
    ] {
        let response = client
            .post(format!("{base}/mcp/admin"))
            .json(&bad_envelope)
            .send()
            .await
            .expect("bad envelope");
        assert_eq!(response.status().as_u16(), 400, "{bad_envelope}");
        let body: Value = response.json().await.expect("envelope error");
        assert_eq!(body["error"]["code"], -32600, "{bad_envelope}");
    }
    let (_, unknown_method) = rpc(&client, &base, "resources/read", json!({})).await;
    assert_eq!(unknown_method["error"]["code"], -32601);
    let (_, bad_params) = rpc(&client, &base, "tools/call", json!({"arguments": {}})).await;
    assert_eq!(bad_params["error"]["code"], -32602);
    let (_, bad_args) = rpc(
        &client,
        &base,
        "tools/call",
        json!({"name": "strixd_status", "arguments": []}),
    )
    .await;
    assert_eq!(bad_args["error"]["code"], -32602);

    handle.abort();
}

#[tokio::test]
async fn mcp_list_changed_only_on_visibility_change_and_stable_across_slots() {
    let state = GatewayState::new(
        vec![route("embed-alias", "embed-assignment")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(MockBackend::empty()),
    )
    .expect("state")
    .with_config(config_with_mcp(true, false));
    let controller = state.clone();
    let (base, handle) = spawn_gateway(state.clone()).await;
    let client = reqwest::Client::new();
    let mut notifications = controller.mcp_runtime().subscribe();

    let (_, first) = rpc(&client, &base, "tools/list", json!({})).await;
    let first_names: Vec<Value> = first["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["name"].clone())
        .collect();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), notifications.recv())
            .await
            .is_err(),
        "first listing seeds without notification"
    );
    // Repeated listing with unchanged visibility emits nothing.
    let (_, repeat) = rpc(&client, &base, "tools/list", json!({})).await;
    assert_eq!(repeat["result"]["tools"].as_array().map(Vec::len), Some(6));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), notifications.recv())
            .await
            .is_err()
    );

    controller.set_mcp_policy(McpPolicy {
        enabled: true,
        expose_organ_tools: true,
    });
    let event = tokio::time::timeout(Duration::from_secs(1), notifications.recv())
        .await
        .expect("notification timeout")
        .expect("notification event on policy change");
    assert_eq!(event["method"], "notifications/tools/list_changed");
    let (_, toggled) = rpc(&client, &base, "tools/list", json!({})).await;
    let toggled_names: Vec<Value> = toggled["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|tool| tool["name"].clone())
        .collect();
    assert_eq!(toggled_names.len(), 8);
    // Unchanged repeat emits nothing further.
    let (_, repeat_after) = rpc(&client, &base, "tools/list", json!({})).await;
    assert_eq!(
        repeat_after["result"]["tools"].as_array().map(Vec::len),
        Some(8)
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), notifications.recv())
            .await
            .is_err()
    );
    assert_eq!(first_names.len(), 6);

    // Call path also observes a visibility change first.
    controller.set_mcp_policy(McpPolicy {
        enabled: true,
        expose_organ_tools: false,
    });
    let _ = call_tool(&client, &base, "strixd_status", json!({})).await;
    let event = tokio::time::timeout(Duration::from_secs(1), notifications.recv())
        .await
        .expect("call-path notification")
        .expect("event");
    assert_eq!(event["method"], "notifications/tools/list_changed");

    // The SSE endpoint is a real event stream behind auth/state.
    let sse = client
        .get(format!("{base}/mcp/admin"))
        .send()
        .await
        .expect("sse connect");
    assert_eq!(sse.status().as_u16(), 200);
    assert_eq!(
        sse.headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    let mut stream = sse.bytes_stream();
    let chunk = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("initial sse chunk")
        .expect("stream item")
        .expect("bytes");
    assert!(String::from_utf8_lossy(&chunk).contains(": connected"));
    handle.abort();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn mcp_security_posture_auth_origin_body_and_path_args() {
    // LAN posture: admin-tier credential required, inference key denied.
    let keys = strixd_gateway::api_keys_from_plaintext(&["inference-secret".to_string()]);
    let lan = GatewayState::new(
        Vec::new(),
        keys,
        Some("ui-secret".to_string()),
        "0.0.0.0:0".parse().expect("lan bind"),
        Arc::new(MockBackend::empty()),
    )
    .expect("lan state")
    .with_config(config_with_mcp(true, false));
    let (base, handle) = spawn_gateway(lan).await;
    let client = reqwest::Client::new();
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
    let no_auth = client
        .post(format!("{base}/mcp/admin"))
        .json(&init)
        .send()
        .await
        .expect("no auth");
    assert_eq!(no_auth.status().as_u16(), 401);
    let wrong = client
        .post(format!("{base}/mcp/admin"))
        .bearer_auth("wrong")
        .json(&init)
        .send()
        .await
        .expect("wrong auth");
    assert_eq!(wrong.status().as_u16(), 401);
    let inference = client
        .post(format!("{base}/mcp/admin"))
        .bearer_auth("inference-secret")
        .json(&init)
        .send()
        .await
        .expect("inference key");
    assert_eq!(inference.status().as_u16(), 403);
    let admin = client
        .post(format!("{base}/mcp/admin"))
        .bearer_auth("ui-secret")
        .json(&init)
        .send()
        .await
        .expect("admin credential");
    assert_eq!(admin.status().as_u16(), 200);
    handle.abort();

    // Loopback: MCP enabled state exercises Origin, body limit and args.
    let state = GatewayState::new(
        vec![route("embed-alias", "embed-assignment")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(MockBackend::empty()),
    )
    .expect("state")
    .with_config(config_with_mcp(true, true));
    let (base, handle) = spawn_gateway(state).await;
    let origin_evil = client
        .post(format!("{base}/mcp/admin"))
        .header("origin", "https://evil.example")
        .json(&init)
        .send()
        .await
        .expect("origin request");
    assert_eq!(origin_evil.status().as_u16(), 403);
    let origin_body: Value = origin_evil.json().await.expect("origin body");
    assert_eq!(origin_body["error"]["code"], "origin_forbidden");

    let oversized = vec![b' '; MAX_MCP_BODY_BYTES + 1];
    let too_large = client
        .post(format!("{base}/mcp/admin"))
        .header("content-type", "application/json")
        .body(oversized)
        .send()
        .await
        .expect("oversized request");
    assert_eq!(too_large.status().as_u16(), 413, "bounded body ceiling");

    let path_arg = call_tool(
        &client,
        &base,
        "strixd_status",
        json!({"path": "/etc/passwd"}),
    )
    .await;
    assert_eq!(path_arg["isError"], true);
    assert_eq!(
        path_arg["structuredContent"]["error"]["code"],
        "invalid_args"
    );
    assert!(
        path_arg["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("unsupported argument(s): path"))
    );
    let operator_arg = call_tool(
        &client,
        &base,
        "strixd_embed",
        json!({"input": "hello", "dimensions": 512}),
    )
    .await;
    assert_eq!(operator_arg["isError"], true);
    assert_eq!(
        operator_arg["structuredContent"]["error"]["code"],
        "invalid_args"
    );
    assert!(
        operator_arg["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("operator-owned argument 'dimensions'"))
    );
    assert!(
        operator_arg["structuredContent"]["error"]["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("PUT /api/v1/tool-defaults"))
    );
    let too_big_input = call_tool(
        &client,
        &base,
        "strixd_embed",
        json!({"input": "x".repeat(16 * 1024 + 1)}),
    )
    .await;
    assert_eq!(too_big_input["isError"], true);
    assert_eq!(
        too_big_input["structuredContent"]["error"]["code"],
        "invalid_args"
    );
    let too_big_list = call_tool(
        &client,
        &base,
        "strixd_embed",
        json!({"input": vec!["x".repeat(5000); 4]}),
    )
    .await;
    assert_eq!(too_big_list["isError"], true);
    assert_eq!(
        too_big_list["structuredContent"]["error"]["code"],
        "invalid_args"
    );
    handle.abort();
}

#[tokio::test]
async fn mcp_unloaded_capability_hints_never_call_upstream() {
    let mock = spawn_mock(FnResponder::new(|request, _body| {
        response_for(&request.path)
    }))
    .await;
    let backend = Arc::new(
        MockBackend::new(&mock, Engine::LlamaCpp)
            .with_recipes(vec![recipe("recipes/embed", RecipeTask::Embedding)])
            .with_assignments(vec![assignment("embed-assignment", "recipes/embed")])
            .with_slots(Vec::new()),
    );
    let state = GatewayState::new(
        vec![route("embed-alias", "embed-assignment")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend,
    )
    .expect("state")
    .with_config(config_with_mcp(true, true));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let (_, list) = rpc(&client, &base, "tools/list", json!({})).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(names.contains(&"strixd_embed"));
    assert!(names.contains(&"strixd_rerank"));

    let result = call_tool(&client, &base, "strixd_embed", json!({"input": "hello"})).await;
    assert_eq!(result["isError"], true);
    assert_eq!(
        result["structuredContent"]["error"]["code"],
        "capability_unavailable"
    );
    assert!(
        result["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("not loaded") && text.contains("/v1/embeddings"))
    );
    let status = call_tool(&client, &base, "strixd_status", json!({})).await;
    let embedding = &status["structuredContent"]["capabilities"]["embedding"];
    assert_eq!(embedding["ready"], false);
    assert_eq!(embedding["selected_unloaded"], true);
    assert_eq!(embedding["selected"], "embed-alias");
    assert!(
        embedding["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("not loaded"))
    );
    let rerank = call_tool(
        &client,
        &base,
        "strixd_rerank",
        json!({"query": "q", "documents": ["a"]}),
    )
    .await;
    assert_eq!(rerank["isError"], true);
    assert_eq!(
        rerank["structuredContent"]["error"]["code"],
        "capability_unavailable"
    );
    assert!(
        mock.captured().is_empty(),
        "unloaded capability must not trigger an upstream inference call"
    );
    mock.stop();
    handle.abort();
}

#[tokio::test]
async fn mcp_status_separates_gateway_readiness_from_organ_tool_readiness() {
    let backend = Arc::new(
        MockBackend::empty()
            .with_recipes(vec![recipe("recipes/tts", RecipeTask::Tts)])
            .with_assignments(vec![assignment("tts-assignment", "recipes/tts")])
            .with_slots(vec![running_slot("slot-tts", "recipes/tts")]),
    );
    let state = GatewayState::new(
        vec![route("tts-alias", "tts-assignment")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend,
    )
    .expect("state")
    .with_config(config_with_mcp(true, true));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let status = call_tool(&client, &base, "strixd_status", json!({})).await;
    let structured = &status["structuredContent"];
    assert_eq!(structured["capabilities"]["tts"]["ready"], true);
    assert_eq!(structured["capabilities"]["tts"]["exposed_as_tool"], false);
    assert_eq!(structured["capabilities"]["embedding"]["ready"], false);
    assert_eq!(structured["ready_capabilities"], json!(["tts"]));
    assert_eq!(structured["ready_organ_capabilities"], json!([]));
    let next_step = structured["next_step"].as_str().expect("next_step");
    assert!(next_step.contains("no MCP organ tool"), "{next_step}");
    assert!(next_step.contains("tts"), "{next_step}");
    assert!(
        !next_step.contains("no inference capability is loaded"),
        "{next_step}"
    );
    let text = status["content"][0]["text"].as_str().expect("summary");
    assert!(text.contains("ready inference capabilities: tts"), "{text}");
    assert!(
        text.contains("ready MCP organ capabilities: none"),
        "{text}"
    );
    handle.abort();
}

#[tokio::test]
async fn mcp_rest_projections_preserve_shapes_and_wire_status_hints() {
    let backend = Arc::new(
        MockBackend::empty()
            .with_slots(vec![running_slot("slot-1", "recipes/embed")])
            .with_recipes(vec![recipe("recipes/embed", RecipeTask::Embedding)]),
    );
    let state = GatewayState::new(
        vec![route("embed-alias", "embed-assignment")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend,
    )
    .expect("state")
    .with_config(config_with_mcp(true, true));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let slots = call_tool(&client, &base, "strixd_slots_list", json!({})).await;
    assert!(slots.get("isError").is_none());
    assert_eq!(
        slots["structuredContent"]["slots"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(slots["structuredContent"]["tombstones"], json!([]));
    let routes = call_tool(&client, &base, "strixd_routes_list", json!({})).await;
    assert_eq!(
        routes["structuredContent"].as_array().map(Vec::len),
        Some(1)
    );
    let recipes = call_tool(&client, &base, "strixd_recipes_list", json!({})).await;
    assert_eq!(
        recipes["structuredContent"].as_array().map(Vec::len),
        Some(1)
    );
    let doctor = call_tool(&client, &base, "strixd_doctor", json!({})).await;
    assert!(doctor.get("isError").is_none());
    assert!(doctor["structuredContent"].is_object());

    // MockBackend::memory_status is unavailable -> 503 -> wired hint.
    let memory = call_tool(&client, &base, "strixd_memory_status", json!({})).await;
    assert_eq!(memory["isError"], true);
    assert_eq!(
        memory["structuredContent"]["error"]["code"],
        "backend_error"
    );
    assert_eq!(memory["structuredContent"]["error"]["http_status"], 503);
    assert!(
        memory["structuredContent"]["error"]["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("backend or slot unavailable"))
    );
    assert_eq!(
        hint_for_status(503),
        "backend or slot unavailable; check strixd_status and GET /api/v1/health, then retry"
    );
    handle.abort();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn tool_defaults_crud_validation_injection_and_reset() {
    let mock = spawn_mock(FnResponder::new(|request, _body| {
        response_for(&request.path)
    }))
    .await;
    let backend = Arc::new(
        MockBackend::new(&mock, Engine::LlamaCpp)
            .with_recipes(vec![
                recipe("recipes/embed", RecipeTask::Embedding),
                recipe("recipes/rerank", RecipeTask::Rerank),
            ])
            .with_assignments(vec![
                assignment("embed-assignment", "recipes/embed"),
                assignment("rerank-assignment", "recipes/rerank"),
            ])
            .with_slots(vec![
                running_slot("slot-embed", "recipes/embed"),
                running_slot("slot-rerank", "recipes/rerank"),
            ]),
    );
    let path = temp_config_path("tool-defaults");
    std::fs::write(
        &path,
        "bind_addr = \"127.0.0.1:8080\"\n\n[mcp]\nenabled = true\nexpose_organ_tools = true\n",
    )
    .expect("seed config");
    let config = StrixdConfig::load_or_default(&path).expect("config loads");
    let state = GatewayState::new(
        vec![
            route("embed-alias", "embed-assignment"),
            route("rerank-alias", "rerank-assignment"),
        ],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend,
    )
    .expect("state")
    .with_config(config)
    .with_config_path(Some(path.clone()));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Invalid writes fail closed with field-specific details.
    let cases = vec![
        (
            json!({"capability": "embedding", "model_id": "embed-assignment", "params": {"steps": 4}}),
            "params.steps",
        ),
        (
            json!({"capability": "embedding", "model_id": "embed-assignment", "params": {"dimensions": 0}}),
            "params.dimensions",
        ),
        (
            json!({"capability": "embedding", "model_id": "embed-assignment", "params": {"dimensions": "512"}}),
            "params.dimensions",
        ),
        (
            json!({"capability": "embedding", "model_id": "embed-assignment", "params": {"dimensions": true}}),
            "params.dimensions",
        ),
        (
            json!({"capability": "embedding", "model_id": "embed-assignment", "params": {"encoding_format": "xml"}}),
            "params.encoding_format",
        ),
        (
            json!({"capability": "image_generation", "model_id": "embed-assignment", "params": {}}),
            "capability",
        ),
        (
            json!({"capability": "embedding", "model_id": "bad id", "params": {}}),
            "model_id",
        ),
    ];
    for (body, expected_loc) in &cases {
        let response = client
            .put(format!("{base}/api/v1/tool-defaults"))
            .json(body)
            .send()
            .await
            .expect("invalid tool defaults");
        assert_eq!(response.status().as_u16(), 400, "{body}");
        let error: Value = response.json().await.expect("error body");
        assert_eq!(error["error"]["code"], "invalid_request");
        assert_eq!(
            error["error"]["details"]["fields"][0]["loc"][0],
            if expected_loc.starts_with("params") {
                "params"
            } else {
                *expected_loc
            }
        );
        if let Some(key) = expected_loc.strip_prefix("params.") {
            assert_eq!(error["error"]["details"]["fields"][0]["loc"][1], key);
        }
    }
    let before_put = std::fs::read_to_string(&path).expect("read seeded config");
    assert!(!before_put.contains("tool_defaults"));

    // Valid override via PUT (and POST alias) validates and persists.
    let valid = json!({
        "capability": "embedding",
        "model_id": "embed-assignment",
        "params": {"dimensions": 512, "encoding_format": "base64"}
    });
    let response = client
        .put(format!("{base}/api/v1/tool-defaults"))
        .json(&valid)
        .send()
        .await
        .expect("valid tool defaults");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("upsert body");
    assert_eq!(body["requires_restart"], false);
    assert_eq!(body["entry"]["using_defaults"], false);
    assert_eq!(body["entry"]["effective"]["dimensions"], 512);
    assert_eq!(body["entry"]["effective"]["encoding_format"], "base64");
    let disk_config = StrixdConfig::load_or_default(&path).expect("disk config");
    assert_eq!(disk_config.mcp.tool_defaults.len(), 1);
    assert_eq!(
        disk_config.mcp.tool_defaults[0].capability,
        ToolCapability::Embedding
    );
    assert_eq!(
        disk_config.mcp.tool_defaults[0].model_id,
        "embed-assignment"
    );

    let response = client
        .post(format!("{base}/api/v1/tool-defaults"))
        .json(&json!({
            "capability": "rerank",
            "model_id": "rerank-assignment",
            "params": {"return_documents": true, "top_n": 2}
        }))
        .send()
        .await
        .expect("post rerank defaults");
    assert_eq!(response.status().as_u16(), 200);

    let listed: Value = client
        .get(format!("{base}/api/v1/tool-defaults"))
        .send()
        .await
        .expect("list defaults")
        .json()
        .await
        .expect("defaults body");
    let defaults = listed["defaults"].as_array().expect("defaults");
    assert_eq!(defaults.len(), 2);
    assert!(
        defaults
            .iter()
            .any(|entry| entry["capability"] == "embedding" && entry["using_defaults"] == false)
    );

    // Next tool call injects the operator defaults without restart.
    let embed = call_tool(&client, &base, "strixd_embed", json!({"input": "hello"})).await;
    assert!(embed.get("isError").is_none(), "{embed}");
    assert_eq!(embed["structuredContent"]["using_default_params"], false);
    assert_eq!(
        embed["structuredContent"]["response"]["data"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].method, "POST");
    assert_eq!(captured[0].path, "/v1/embeddings");
    let sent: Value = serde_json::from_slice(&captured[0].body).expect("sent json");
    assert_eq!(sent["model"], "embed-alias");
    assert_eq!(sent["input"], "hello");
    assert_eq!(sent["dimensions"], 512);
    assert_eq!(sent["encoding_format"], "base64");

    // LLM-supplied operator arg is rejected before any upstream call.
    let rejected = call_tool(
        &client,
        &base,
        "strixd_embed",
        json!({"input": "hello", "dimensions": 256}),
    )
    .await;
    assert_eq!(rejected["isError"], true);
    assert_eq!(
        rejected["structuredContent"]["error"]["code"],
        "invalid_args"
    );
    assert_eq!(
        mock.captured().len(),
        1,
        "rejected call must not reach upstream"
    );

    let status = call_tool(&client, &base, "strixd_status", json!({})).await;
    let embedding = &status["structuredContent"]["capabilities"]["embedding"];
    assert_eq!(embedding["using_defaults"], false);
    assert_eq!(embedding["effective_params"]["dimensions"], 512);

    // Rerank tool injects its own defaults and returns structured results.
    let rerank = call_tool(
        &client,
        &base,
        "strixd_rerank",
        json!({"query": "best", "documents": ["a", "b"]}),
    )
    .await;
    assert!(rerank.get("isError").is_none(), "{rerank}");
    assert_eq!(rerank["structuredContent"]["using_default_params"], false);
    assert_eq!(
        rerank["structuredContent"]["response"]["results"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );
    let captured = mock.captured();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[1].path, "/v1/rerank");
    let sent: Value = serde_json::from_slice(&captured[1].body).expect("rerank sent");
    assert_eq!(sent["model"], "rerank-alias");
    assert_eq!(sent["query"], "best");
    assert_eq!(sent["return_documents"], true);
    assert_eq!(sent["top_n"], 2);

    // Reset-to-defaults removes the override and applies immediately.
    let reset = client
        .delete(format!(
            "{base}/api/v1/tool-defaults?capability=embedding&model_id=embed-assignment"
        ))
        .send()
        .await
        .expect("reset defaults");
    assert_eq!(reset.status().as_u16(), 200);
    let reset_body: Value = reset.json().await.expect("reset body");
    assert_eq!(reset_body["removed"], true);
    assert_eq!(reset_body["entry"]["using_defaults"], true);
    assert_eq!(reset_body["requires_restart"], false);
    let disk_config = StrixdConfig::load_or_default(&path).expect("disk config after reset");
    assert!(
        disk_config
            .mcp
            .tool_defaults
            .iter()
            .all(|entry| entry.capability != ToolCapability::Embedding)
    );

    let embed = call_tool(&client, &base, "strixd_embed", json!({"input": "hello"})).await;
    assert!(embed.get("isError").is_none());
    assert_eq!(embed["structuredContent"]["using_default_params"], true);
    let captured = mock.captured();
    let sent: Value =
        serde_json::from_slice(&captured.last().expect("last request").body).expect("sent json");
    assert_eq!(sent["encoding_format"], "float", "schema default applies");
    assert!(sent.get("dimensions").is_none(), "reset removes override");

    // Reset of an absent card is a safe no-op.
    let noop = client
        .delete(format!(
            "{base}/api/v1/tool-defaults?capability=embedding&model_id=embed-assignment"
        ))
        .send()
        .await
        .expect("noop reset");
    assert_eq!(noop.status().as_u16(), 200);
    let noop_body: Value = noop.json().await.expect("noop body");
    assert_eq!(noop_body["removed"], false);
    handle.abort();
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}

#[tokio::test]
async fn config_update_snapshot_composes_with_tool_defaults_api() {
    let path = temp_config_path("tool-defaults-config-seq");
    std::fs::write(
        &path,
        "bind_addr = \"127.0.0.1:8080\"\n\n[mcp]\nenabled = true\nexpose_organ_tools = true\n",
    )
    .expect("seed config");
    let config = StrixdConfig::load_or_default(&path).expect("config loads");
    let state = GatewayState::new(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(MockBackend::empty()),
    )
    .expect("state")
    .with_config(config)
    .with_config_path(Some(path.clone()));
    let controller = state.clone();
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // A restart-required config write persists to disk and becomes the
    // next settings-API base.
    let response = client
        .put(format!("{base}/api/v1/config"))
        .json(&json!({"patch": {"idle_ttl_secs": 60}}))
        .send()
        .await
        .expect("config put");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("config body");
    assert_eq!(body["requires_restart"], true);

    // The immediate tool-defaults API must still compose after that config
    // write instead of conflicting on the unrelated idle_ttl_secs leaf.
    let response = client
        .put(format!("{base}/api/v1/tool-defaults"))
        .json(&json!({
            "capability": "embedding",
            "model_id": "embed-assignment",
            "params": {"dimensions": 512}
        }))
        .send()
        .await
        .expect("tool defaults put after config put");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(controller.tool_defaults().len(), 1);

    // The same immediate leaf is writable through PUT /api/v1/config and
    // applies to the runtime overlay without restart.
    let response = client
        .put(format!("{base}/api/v1/config"))
        .json(&json!({
            "patch": {
                "mcp": {
                    "tool_defaults": [{
                        "capability": "embedding",
                        "model_id": "embed-assignment",
                        "params": {"dimensions": 256}
                    }]
                }
            }
        }))
        .send()
        .await
        .expect("config mcp tool_defaults put");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("config patch body");
    assert_eq!(body["requires_restart"], false);
    let entries = controller.tool_defaults();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].params.get("dimensions"),
        Some(&strixd_core::tool_defaults::ParamValue::Int(256))
    );
    let disk = StrixdConfig::load_or_default(&path).expect("disk config");
    assert_eq!(disk.mcp.tool_defaults, entries);

    // A follow-up tool-defaults write still succeeds against the updated
    // snapshot.
    let response = client
        .delete(format!(
            "{base}/api/v1/tool-defaults?capability=embedding&model_id=embed-assignment"
        ))
        .send()
        .await
        .expect("reset after config tool_defaults put");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(controller.tool_defaults().len(), 0);
    handle.abort();
    let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
}
