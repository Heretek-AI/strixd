//! Issue #283: gateway endpoint <-> `RecipeTask` dispatch compatibility.
//!
//! Every HTTP modality endpoint must only dispatch to a model whose
//! resolved Recipe declares the matching task; a mismatch is a clear
//! `400` before any Slot load/upstream call.

mod common;

use std::sync::Arc;

use serde_json::{Value, json};
use strixd_core::{
    ArtifactTier, Assignment, Engine, FootprintSource, Recipe, RecipeArtifact, RecipeMemory,
    RecipeTask, TuneOverrides,
};
use strixd_gateway::GatewayState;

use common::{
    FnResponder, MockBackend, MockUpstream, loopback_state, spawn_gateway, spawn_mock, test_route,
};

fn recipe(id: &str, engine: Engine, task: RecipeTask) -> Recipe {
    Recipe {
        schema: strixd_core::RECIPE_SCHEMA.to_string(),
        id: id.to_string(),
        name: id.to_string(),
        engine,
        task,
        revision: None,
        sha256: None,
        memory: RecipeMemory {
            estimated_ram_gib: 1.0,
            min_host_ram_gib: 16,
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

fn state_with_task(
    mock: &MockUpstream,
    alias: &str,
    task: RecipeTask,
) -> (GatewayState, Arc<MockBackend>) {
    let recipe_id = format!("recipes/{alias}");
    let backend = Arc::new(
        MockBackend::new(mock, Engine::Gufo)
            .with_recipes(vec![recipe(&recipe_id, Engine::Gufo, task)])
            .with_assignments(vec![assignment(alias, &recipe_id)]),
    );
    let state = loopback_state(vec![test_route(alias)], backend.clone(), Vec::new());
    (state, backend)
}

fn multipart_body(boundary: &str, model: &str) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\nabc\r\n--{boundary}--\r\n"
        )
        .as_bytes(),
    );
    body
}

async fn mismatch_cases() -> (MockUpstream, Vec<(&'static str, &'static str, RecipeTask)>) {
    let mock = spawn_mock(FnResponder::new(|_, _| {
        (200_u16, "application/json", br#"{"ok":true}"#.to_vec())
    }))
    .await;
    (
        mock,
        vec![
            ("/v1/embeddings", "embed-route", RecipeTask::Llm),
            ("/v1/rerank", "rank-route", RecipeTask::Llm),
            ("/v2/rerank", "rank2-route", RecipeTask::Llm),
            ("/v1/audio/speech", "tts-route", RecipeTask::Llm),
            ("/v1/audio/transcriptions", "asr-route", RecipeTask::Llm),
            ("/v1/audio/translations", "asr2-route", RecipeTask::Llm),
            ("/v1/images/generations", "img-route", RecipeTask::Llm),
            ("/v1/images/edits", "img2-route", RecipeTask::Llm),
            ("/v1/systemone", "dec-route", RecipeTask::Llm),
            ("/v1/classify", "dec2-route", RecipeTask::Llm),
            ("/v1/chat/completions", "chat-route", RecipeTask::Embedding),
            ("/v1/responses", "resp-route", RecipeTask::Rerank),
            ("/v1/messages", "msg-route", RecipeTask::Tts),
            ("/v1/messages/count_tokens", "count-route", RecipeTask::Asr),
        ],
    )
}

#[tokio::test]
async fn endpoint_task_mismatches_are_rejected_before_load_or_upstream() {
    let (mock, cases) = mismatch_cases().await;
    for (path, alias, task) in &cases {
        let (state, backend) = state_with_task(&mock, alias, *task);
        let (base, handle) = spawn_gateway(state).await;
        let client = reqwest::Client::new();
        let response = if matches!(*path, "/v1/audio/transcriptions" | "/v1/audio/translations") {
            let boundary = "strixd-task-compat";
            client
                .post(format!("{base}{path}"))
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(multipart_body(boundary, alias))
                .send()
                .await
                .expect("multipart request")
        } else if path == &"/v1/images/edits" {
            client
                .post(format!("{base}{path}"))
                .json(&json!({"model": alias, "prompt": "edit"}))
                .send()
                .await
                .expect("image edit request")
        } else {
            let body = if *path == "/v1/audio/speech" {
                json!({"model": alias, "input": "hi", "voice": "alloy"})
            } else if *path == "/v1/classify" {
                json!({"model": alias, "input": "hi", "labels": ["a", "b"]})
            } else if *path == "/v1/systemone" {
                json!({"model": alias, "input": "hi"})
            } else if path.starts_with("/v1/messages") {
                json!({"model": alias, "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}]})
            } else {
                json!({"model": alias, "input": "hi", "query": "q", "documents": ["a"]})
            };
            client
                .post(format!("{base}{path}"))
                .json(&body)
                .send()
                .await
                .expect("json request")
        };
        let status = response.status().as_u16();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        handle.abort();
        assert_eq!(status, 400, "{path} {alias}: {body}");
        if path.starts_with("/v1/messages") {
            assert_eq!(body["type"], "error", "{path}: {body}");
            assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
        } else {
            assert_eq!(
                body["error"]["code"], "endpoint_task_mismatch",
                "{path}: {body}"
            );
            assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
        }
        assert!(
            backend.ensure_calls().is_empty(),
            "{path} mismatch must not attempt Slot load: {:?}",
            backend.ensure_calls()
        );
    }
    assert!(
        mock.captured().is_empty(),
        "mismatch requests must not reach upstream"
    );
    mock.stop();
}

#[tokio::test]
async fn matching_endpoint_task_dispatches_normally() {
    let mock = spawn_mock(FnResponder::new(|request, _| {
        if request.path == "/v1/embeddings" {
            (
                200_u16,
                "application/json",
                br#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.1]}],"usage":{"prompt_tokens":1,"total_tokens":1}}"#.to_vec(),
            )
        } else {
            (
                200_u16,
                "application/json",
                br#"{"id":"chatcmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#.to_vec(),
            )
        }
    }))
    .await;
    let (state, backend) = state_with_task(&mock, "embed-model", RecipeTask::Embedding);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/v1/embeddings"))
        .json(&json!({"model": "embed-model", "input": "hi"}))
        .send()
        .await
        .expect("embedding request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("embedding json");
    assert_eq!(body["data"][0]["object"], "embedding");
    let models: Value = client
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .expect("models")
        .json()
        .await
        .expect("models json");
    assert_eq!(models["data"][0]["task"], "embedding");
    assert_eq!(backend.ensure_calls(), vec!["embed-model".to_string()]);
    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/embeddings");
    handle.abort();
    mock.stop();
}
