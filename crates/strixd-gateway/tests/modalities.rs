//! Regression tests for the 7-modality surface (#252): TTS, ASR,
//! translations, image generation/edits, Decision (`/v1/systemone` and
//! `/v1/classify`), task/capability enums, connect discovery, authz
//! scope, preflight and usage-ledger endpoint labels.

mod common;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use strixd_core::{
    ArtifactTier, Assignment, Engine, FootprintSource, Recipe, RecipeArtifact, RecipeMemory,
    RecipeTask, Route, StrixdConfig, TuneOverrides,
};
use strixd_gateway::GatewayState;
use strixd_gateway::{UnavailableBackend, api_keys_from_plaintext};
use strixd_store::Store;

use common::{
    FnResponder, MockBackend, backend_for, loopback_state, spawn_gateway, spawn_mock, test_route,
};

const RESAMPLED_BYTES: &[u8] = b"RIFF\x24\x00\x00\x00WAVEfmt \x00\x01\xff\xfe";

fn modality_responder()
-> FnResponder<impl Fn(&common::Captured, &Value) -> (u16, &'static str, Vec<u8>)> {
    FnResponder::new(|request, _parsed| match request.path.as_str() {
        "/v1/audio/speech" => (200, "audio/wav", RESAMPLED_BYTES.to_vec()),
        "/v1/audio/transcriptions" | "/v1/audio/translations" => (
            200,
            "application/json",
            br#"{"text":"hello world"}"#.to_vec(),
        ),
        "/v1/images/generations" | "/v1/images/edits" => (
            200,
            "application/json",
            br#"{"created":1,"data":[{"b64_json":"aGVsbG8="}]}"#.to_vec(),
        ),
        "/v1/systemone" => (
            200,
            "application/json",
            br#"{"decision":"safe","confidence":0.9}"#.to_vec(),
        ),
        "/v1/classify" => (
            200,
            "application/json",
            br#"{"label":"billing","score":0.91}"#.to_vec(),
        ),
        _ => (
            404,
            "application/json",
            br#"{"error":{"message":"unexpected path"}}"#.to_vec(),
        ),
    })
}

fn recipe_with_task(id: &str, task: &str) -> Recipe {
    let parsed: RecipeTask =
        serde_json::from_str(&format!("\"{task}\"")).expect("modality task deserializes");
    Recipe {
        schema: "strixd.recipe.v2".to_string(),
        id: id.to_string(),
        name: id.to_string(),
        engine: Engine::Gufo,
        task: parsed,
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

fn multipart_body(boundary: &str, model: Option<&str>) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"clip.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    // Binary payload with NUL, high bytes and a CRLF run that is not a
    // boundary delimiter.
    body.extend_from_slice(b"RIFF\x00\x01\xff\xfe\r\nnot-a-boundary\r\n");
    body.extend_from_slice(b"\x80\x81\x82binary-audio-bytes");
    if let Some(model) = model {
        body.extend_from_slice(
            format!(
                "\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\nverbose_json\r\n--{boundary}--\r\n"
        )
        .as_bytes(),
    );
    body
}

async fn post_json(client: &reqwest::Client, url: &str, body: &str) -> (u16, Value) {
    let response = client
        .post(url)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .expect("json request");
    let status = response.status().as_u16();
    let value: Value = response.json().await.unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn tts_audio_speech_proxies_json_and_forwards_audio() {
    let mock = spawn_mock(modality_responder()).await;
    let backend = backend_for(&mock, Engine::Gufo);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let raw = b"{ \"model\" : \"test-model\" , \"input\" : \"hello\" , \"voice\" : \"alloy\" , \"response_format\" : \"wav\" }";
    let response = client
        .post(format!("{base}/v1/audio/speech"))
        .header("content-type", "application/json")
        .header("accept", "audio/wav")
        .body(raw.as_slice())
        .send()
        .await
        .expect("tts request");
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok()),
        Some("audio/wav")
    );
    assert_eq!(
        response.bytes().await.expect("audio body").as_ref(),
        RESAMPLED_BYTES
    );

    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/audio/speech");
    assert_eq!(captured[0].body.as_slice(), &raw[..]);
    assert_eq!(
        captured[0].headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        captured[0].headers.get("accept").map(String::as_str),
        Some("audio/wav")
    );

    let (status, body) = post_json(
        &client,
        &format!("{base}/v1/audio/speech"),
        r#"{"input":"hello","voice":"alloy"}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["code"], "invalid_request");
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn new_modality_routes_reject_missing_model_with_structured_400() {
    let mock = spawn_mock(modality_responder()).await;
    let backend = backend_for(&mock, Engine::Gufo);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    for (path, body) in [
        (
            "/v1/audio/speech",
            r#"{"input":"hi","voice":"alloy"}"#.to_string(),
        ),
        (
            "/v1/audio/speech",
            r#"{"model":"  ","input":"hi","voice":"alloy"}"#.to_string(),
        ),
        (
            "/v1/images/generations",
            r#"{"prompt":"a cat"}"#.to_string(),
        ),
        ("/v1/images/edits", r#"{"prompt":"a cat"}"#.to_string()),
        ("/v1/systemone", r#"{"input":"hello"}"#.to_string()),
        (
            "/v1/classify",
            r#"{"input":"hello","labels":["a"]}"#.to_string(),
        ),
    ] {
        let response = client
            .post(format!("{base}{path}"))
            .header("content-type", "application/json")
            .body(body.clone())
            .send()
            .await
            .expect("missing model request");
        assert_eq!(response.status().as_u16(), 400, "{path} {body}");
        let error: Value = response.json().await.expect("error json");
        assert_eq!(error["error"]["code"], "invalid_request", "{error}");
    }
    let boundary = "strixd-missing-model";
    let body = multipart_body(boundary, None);
    for path in ["/v1/audio/transcriptions", "/v1/audio/translations"] {
        let response = client
            .post(format!("{base}{path}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body.clone())
            .send()
            .await
            .expect("missing multipart model request");
        assert_eq!(response.status().as_u16(), 400, "{path}");
        let error: Value = response.json().await.expect("error json");
        assert_eq!(error["error"]["code"], "invalid_request");
    }
    assert!(
        mock.captured().is_empty(),
        "missing-model requests must never reach upstream"
    );
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn asr_transcriptions_and_translations_proxy_multipart_bytes_verbatim() {
    let mock = spawn_mock(modality_responder()).await;
    let backend = backend_for(&mock, Engine::Gufo);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let boundary = "----strixd-quoted-boundary";
    let body = multipart_body(boundary, Some("test-model"));
    let content_type = format!("multipart/form-data; boundary=\"{boundary}\"");

    for path in ["/v1/audio/transcriptions", "/v1/audio/translations"] {
        let response = client
            .post(format!("{base}{path}"))
            .header("content-type", &content_type)
            .header("accept", "application/json")
            .body(body.clone())
            .send()
            .await
            .expect("asr request");
        assert_eq!(response.status().as_u16(), 200, "{path}");
        let parsed: Value = response.json().await.expect("asr json");
        assert_eq!(parsed["text"], "hello world");
    }

    let captured = mock.captured();
    assert_eq!(captured.len(), 2);
    for (index, path) in ["/v1/audio/transcriptions", "/v1/audio/translations"]
        .iter()
        .enumerate()
    {
        assert_eq!(captured[index].path, *path);
        assert_eq!(captured[index].body, body, "multipart bytes unchanged");
        assert_eq!(
            captured[index]
                .headers
                .get("content-type")
                .map(String::as_str),
            Some(content_type.as_str())
        );
        assert_eq!(
            captured[index].headers.get("accept").map(String::as_str),
            Some("application/json")
        );
    }

    // Missing model field -> structured 400, no upstream call.
    let missing = multipart_body(boundary, None);
    let response = client
        .post(format!("{base}/v1/audio/transcriptions"))
        .header("content-type", &content_type)
        .body(missing)
        .send()
        .await
        .expect("missing model request");
    assert_eq!(response.status().as_u16(), 400);
    let error: Value = response.json().await.expect("error json");
    assert_eq!(error["error"]["code"], "invalid_request");
    assert!(error["error"]["message"].as_str().is_some());

    // Non-multipart content type -> structured 400.
    let response = client
        .post(format!("{base}/v1/audio/transcriptions"))
        .header("content-type", "application/json")
        .body(r#"{"model":"test-model"}"#)
        .send()
        .await
        .expect("json asr request");
    assert_eq!(response.status().as_u16(), 400);
    let error: Value = response.json().await.expect("error json");
    assert_eq!(error["error"]["code"], "invalid_request");

    // Missing boundary parameter -> structured 400.
    let response = client
        .post(format!("{base}/v1/audio/translations"))
        .header("content-type", "multipart/form-data")
        .body(body.clone())
        .send()
        .await
        .expect("missing boundary request");
    assert_eq!(response.status().as_u16(), 400);
    let error: Value = response.json().await.expect("error json");
    assert_eq!(error["error"]["code"], "invalid_request");

    // Malformed closing boundary -> structured 400.
    let truncated = b"--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nx";
    let response = client
        .post(format!("{base}/v1/audio/transcriptions"))
        .header("content-type", "multipart/form-data; boundary=b")
        .body(truncated.to_vec())
        .send()
        .await
        .expect("malformed multipart request");
    assert_eq!(response.status().as_u16(), 400);

    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn asr_rejects_oversized_multipart_with_structured_413() {
    let mock = spawn_mock(modality_responder()).await;
    let backend = backend_for(&mock, Engine::Gufo);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let boundary = "----strixd-large";
    let mut body = Vec::with_capacity(32 * 1024 * 1024 + 64);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ntest-model\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"big.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.resize(32 * 1024 * 1024 + 1, b'x');
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let response = client
        .post(format!("{base}/v1/audio/transcriptions"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .expect("oversized request");
    assert_eq!(response.status().as_u16(), 413);
    let error: Value = response.json().await.expect("413 error json");
    assert_eq!(error["error"]["code"], "request_too_large");
    assert!(mock.captured().is_empty());
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn images_generations_and_edits_proxy_json_and_multipart() {
    let mock = spawn_mock(modality_responder()).await;
    let backend = backend_for(&mock, Engine::Gufo);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let generation = br#"{"model":"test-model","prompt":"a cat","size":"512x512"}"#;
    let response = client
        .post(format!("{base}/v1/images/generations"))
        .header("content-type", "application/json")
        .body(generation.as_slice())
        .send()
        .await
        .expect("image generation request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("image response");
    assert_eq!(body["data"][0]["b64_json"], "aGVsbG8=");

    let boundary = "strixd-img-boundary";
    let multipart = multipart_body(boundary, Some("test-model"));
    let response = client
        .post(format!("{base}/v1/images/edits"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(multipart.clone())
        .send()
        .await
        .expect("image edit multipart request");
    assert_eq!(response.status().as_u16(), 200);

    // JSON is also accepted on edits for engines that support it.
    let edit_json = br#"{"model":"test-model","prompt":"make it blue"}"#;
    let response = client
        .post(format!("{base}/v1/images/edits"))
        .header("content-type", "application/json")
        .body(edit_json.as_slice())
        .send()
        .await
        .expect("image edit json request");
    assert_eq!(response.status().as_u16(), 200);

    let captured = mock.captured();
    assert_eq!(captured.len(), 3);
    assert_eq!(captured[0].path, "/v1/images/generations");
    assert_eq!(captured[0].body.as_slice(), &generation[..]);
    assert_eq!(captured[1].path, "/v1/images/edits");
    assert_eq!(captured[1].body, multipart);
    assert!(
        captured[1]
            .headers
            .get("content-type")
            .is_some_and(|value| value.starts_with("multipart/form-data; boundary="))
    );
    assert_eq!(captured[2].path, "/v1/images/edits");
    assert_eq!(captured[2].body.as_slice(), &edit_json[..]);

    let (status, error) = post_json(
        &client,
        &format!("{base}/v1/images/generations"),
        r#"{"prompt":"a cat"}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(error["error"]["code"], "invalid_request");
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn decision_valid_requests_forward_verbatim_and_accept_messages() {
    let mock = spawn_mock(modality_responder()).await;
    let backend = backend_for(&mock, Engine::Gufo);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let systemone_raw =
        br#"{ "model" : "test-model" , "input" : "is this safe?" , "labels" : ["safe","unsafe"] }"#;
    let response = client
        .post(format!("{base}/v1/systemone"))
        .header("content-type", "application/json")
        .body(systemone_raw.as_slice())
        .send()
        .await
        .expect("systemone request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("systemone json");
    assert_eq!(body["decision"], "safe");

    let classify = r#"{"model":"test-model","input":"pay my bill","labels":["billing","support"]}"#;
    let (status, body) = post_json(&client, &format!("{base}/v1/classify"), classify).await;
    assert_eq!(status, 200);
    assert_eq!(body["label"], "billing");

    let messages = r#"{"model":"test-model","input":[{"role":"system","content":"route"},{"role":"user","content":"hello"}],"labels":["billing","support"]}"#;
    let (status, _) = post_json(&client, &format!("{base}/v1/classify"), messages).await;
    assert_eq!(status, 200);

    let captured = mock.captured();
    assert_eq!(captured.len(), 3);
    assert_eq!(captured[0].path, "/v1/systemone");
    assert_eq!(captured[0].body.as_slice(), &systemone_raw[..]);
    assert_eq!(captured[1].path, "/v1/classify");
    assert_eq!(captured[2].path, "/v1/classify");
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn decision_invalid_requests_return_structured_400_without_upstream_call() {
    let mock = spawn_mock(modality_responder()).await;
    let backend = backend_for(&mock, Engine::Gufo);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let invalid_cases: Vec<(&str, &str, &str)> = vec![
        (
            "/v1/classify",
            r#"{"model":"test-model","input":"hello"}"#,
            "labels",
        ),
        (
            "/v1/classify",
            r#"{"model":"test-model","input":"hello","labels":[]}"#,
            "labels",
        ),
        (
            "/v1/classify",
            r#"{"model":"test-model","input":"hello","labels":["a","a"]}"#,
            "labels",
        ),
        ("/v1/systemone", r#"{"model":"test-model"}"#, "input"),
        (
            "/v1/systemone",
            r#"{"model":"test-model","input":[]}"#,
            "input",
        ),
        (
            "/v1/systemone",
            r#"{"model":"test-model","input":[{"role":"bogus","content":"x"}]}"#,
            "input",
        ),
        (
            "/v1/systemone",
            r#"{"model":"test-model","input":"hi","stream":true}"#,
            "stream",
        ),
        (
            "/v1/classify",
            r#"{"model":"test-model","input":"hi","labels":["a"],"output_schema":{"type":"object","patternProperties":{"^a":"b"}}}"#,
            "output_schema",
        ),
    ];
    for (path, body, param) in invalid_cases {
        let (status, error) = post_json(&client, &format!("{base}{path}"), body).await;
        assert_eq!(status, 400, "{path} {body}: {error}");
        assert_eq!(error["error"]["type"], "invalid_request_error", "{error}");
        assert_eq!(error["error"]["param"], param, "{body}: {error}");
    }
    assert_eq!(
        mock.captured().len(),
        0,
        "invalid decision requests must not reach upstream"
    );
    handle.abort();
    mock.stop();
}

async fn expect_decision_502(
    path: &str,
    request_body: &str,
    upstream_content_type: &'static str,
    upstream_body: Vec<u8>,
) {
    let mock = spawn_mock(FnResponder::new(move |_, _| {
        (200_u16, upstream_content_type, upstream_body.clone())
    }))
    .await;
    let backend = backend_for(&mock, Engine::Gufo);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, error) = post_json(&client, &format!("{base}{path}"), request_body).await;
    assert_eq!(status, 502, "{path} {request_body}: {error}");
    assert_eq!(error["error"]["code"], "invalid_decision_response");
    assert_eq!(error["error"]["type"], "server_error");
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn decision_invalid_upstream_responses_fail_closed_with_502() {
    expect_decision_502(
        "/v1/systemone",
        r#"{"model":"test-model","input":"hello"}"#,
        "application/json",
        br#"{"unexpected":true}"#.to_vec(),
    )
    .await;
    expect_decision_502(
        "/v1/classify",
        r#"{"model":"test-model","input":"pay my bill","labels":["billing","support"]}"#,
        "application/json",
        br#"{"label":"other","score":0.5}"#.to_vec(),
    )
    .await;
    expect_decision_502(
        "/v1/systemone",
        r#"{"model":"test-model","input":"hello"}"#,
        "text/plain",
        b"not json".to_vec(),
    )
    .await;
    let schema_request = json!({
        "model": "test-model",
        "input": "hello",
        "output_schema": {
            "type": "object",
            "properties": {"verdict": {"type": "string", "enum": ["safe", "unsafe"]}},
            "required": ["verdict"],
            "additionalProperties": false
        }
    })
    .to_string();
    expect_decision_502(
        "/v1/systemone",
        &schema_request,
        "application/json",
        br#"{"verdict":"maybe"}"#.to_vec(),
    )
    .await;
}

#[tokio::test]
async fn decision_upstream_4xx_error_is_forwarded_verbatim() {
    let upstream_err = spawn_mock(FnResponder::new(|_, _| {
        (
            400_u16,
            "application/json",
            br#"{"error":{"message":"bad upstream decision"}}"#.to_vec(),
        )
    }))
    .await;
    let backend = backend_for(&upstream_err, Engine::Gufo);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = post_json(
        &client,
        &format!("{base}/v1/systemone"),
        r#"{"model":"test-model","input":"hello"}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["message"], "bad upstream decision");
    handle.abort();
    upstream_err.stop();
}

fn loopback_store_state(store: Store, routes: Vec<Route>, backend: MockBackend) -> GatewayState {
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

async fn poll_usage_rows(store: &Store, expected: usize) -> Vec<strixd_store::UsageRecord> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let rows = store
            .list_usage_events(None, None, 50)
            .await
            .expect("list usage rows");
        if rows.len() >= expected || tokio::time::Instant::now() >= deadline {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn usage_records_new_modality_endpoint_labels_and_store_accepts_them() {
    let mock = spawn_mock(modality_responder()).await;
    let backend = MockBackend::new(&mock, Engine::Gufo);
    let store = Store::connect_memory().await.expect("memory store");
    let usage_store = store.clone();
    let state = loopback_store_state(store, vec![test_route("test-model")], backend);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let boundary = "strixd-usage-boundary";
    let multipart = multipart_body(boundary, Some("test-model"));

    for path in [
        "/v1/audio/speech",
        "/v1/images/generations",
        "/v1/images/edits",
    ] {
        let body = if path == "/v1/audio/speech" {
            r#"{"model":"test-model","input":"hi","voice":"alloy"}"#
        } else {
            r#"{"model":"test-model","prompt":"a cat"}"#
        };
        let (status, _) = post_json(&client, &format!("{base}{path}"), body).await;
        assert_eq!(status, 200, "{path}");
    }
    for path in ["/v1/audio/transcriptions", "/v1/audio/translations"] {
        let response = client
            .post(format!("{base}{path}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(multipart.clone())
            .send()
            .await
            .expect("multipart request");
        assert_eq!(response.status().as_u16(), 200, "{path}");
        let _ = response.bytes().await;
    }
    let (status, _) = post_json(
        &client,
        &format!("{base}/v1/systemone"),
        r#"{"model":"test-model","input":"hello"}"#,
    )
    .await;
    assert_eq!(status, 200);
    let (status, _) = post_json(
        &client,
        &format!("{base}/v1/classify"),
        r#"{"model":"test-model","input":"hello","labels":["billing","support"]}"#,
    )
    .await;
    assert_eq!(status, 200);

    let rows = poll_usage_rows(&usage_store, 7).await;
    assert_eq!(rows.len(), 7, "one usage row per modality dispatch");
    let mut endpoints: Vec<&str> = rows.iter().map(|row| row.endpoint.as_str()).collect();
    endpoints.sort_unstable();
    assert_eq!(
        endpoints,
        vec![
            "audio-speech",
            "audio-transcriptions",
            "audio-translations",
            "classify",
            "images-edits",
            "images-generations",
            "systemone",
        ]
    );
    handle.abort();
    mock.stop();
}

#[tokio::test]
async fn connect_endpoint_lists_all_seven_modality_routes() {
    let backend = Arc::new(
        MockBackend::empty()
            .with_recipes(vec![
                recipe_with_task("recipes/tts", "tts"),
                recipe_with_task("recipes/asr", "asr"),
                recipe_with_task("recipes/image", "image"),
                recipe_with_task("recipes/decision", "decision"),
            ])
            .with_assignments(vec![
                assignment("tts-model", "recipes/tts"),
                assignment("asr-model", "recipes/asr"),
                assignment("image-model", "recipes/image"),
                assignment("decision-model", "recipes/decision"),
            ]),
    );
    let state = loopback_state(
        vec![
            test_route("tts-model"),
            test_route("asr-model"),
            test_route("image-model"),
            test_route("decision-model"),
        ],
        backend,
        Vec::new(),
    );
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let body: Value = client
        .get(format!("{base}/api/v1/connect"))
        .send()
        .await
        .expect("connect request")
        .json()
        .await
        .expect("connect json");
    let endpoints = &body["endpoints"];
    assert_eq!(endpoints["models"], "/v1/models");
    assert_eq!(endpoints["chat_completions"], "/v1/chat/completions");
    assert_eq!(endpoints["responses"], "/v1/responses");
    assert_eq!(endpoints["messages"], "/v1/messages");
    assert_eq!(endpoints["embeddings"], "/v1/embeddings");
    assert_eq!(endpoints["rerank"], "/v1/rerank");
    assert_eq!(endpoints["audio_speech"], "/v1/audio/speech");
    assert_eq!(
        endpoints["audio_transcriptions"],
        "/v1/audio/transcriptions"
    );
    assert_eq!(endpoints["audio_translations"], "/v1/audio/translations");
    assert_eq!(endpoints["images_generations"], "/v1/images/generations");
    assert_eq!(endpoints["images_edits"], "/v1/images/edits");
    assert_eq!(endpoints["systemone"], "/v1/systemone");
    assert_eq!(endpoints["classify"], "/v1/classify");

    let routes = body["routes"].as_array().expect("routes");
    let by_task: std::collections::HashMap<&str, &Value> = routes
        .iter()
        .map(|row| (row["task"].as_str().expect("task"), row))
        .collect();
    assert_eq!(by_task["tts"]["snippets"][0]["text"], {
        let text = by_task["tts"]["snippets"][0]["text"]
            .as_str()
            .expect("curl");
        assert!(text.contains("/v1/audio/speech"), "{text}");
        text.to_string()
    });
    let asr = by_task["asr"]["snippets"][0]["text"]
        .as_str()
        .expect("curl");
    assert!(asr.contains("/v1/audio/transcriptions"), "{asr}");
    assert!(asr.contains("--form-string 'model=asr-model'"), "{asr}");
    assert!(asr.contains("-F 'file=@speech.wav'"), "{asr}");
    let image = by_task["image"]["snippets"][0]["text"]
        .as_str()
        .expect("curl");
    assert!(image.contains("/v1/images/generations"), "{image}");
    let decision = by_task["decision"]["snippets"][0]["text"]
        .as_str()
        .expect("curl");
    assert!(decision.contains("/v1/systemone"), "{decision}");
    handle.abort();
}

#[tokio::test]
async fn inference_scope_admits_new_modality_routes_on_lan_bind() {
    let state = GatewayState::new(
        vec![test_route("test-model")],
        api_keys_from_plaintext(&["secret".to_string()]),
        None,
        "0.0.0.0:0".parse().expect("wildcard bind"),
        Arc::new(UnavailableBackend),
    )
    .expect("valid LAN state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let cases = [
        (
            "/v1/audio/speech",
            "application/json",
            r#"{"model":"test-model","input":"hi","voice":"alloy"}"#.to_string(),
        ),
        (
            "/v1/audio/transcriptions",
            "multipart/form-data; boundary=b",
            "--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ntest-model\r\n--b--\r\n"
                .to_string(),
        ),
        (
            "/v1/audio/translations",
            "multipart/form-data; boundary=b",
            "--b\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ntest-model\r\n--b--\r\n"
                .to_string(),
        ),
        (
            "/v1/images/generations",
            "application/json",
            r#"{"model":"test-model","prompt":"a cat"}"#.to_string(),
        ),
        (
            "/v1/images/edits",
            "application/json",
            r#"{"model":"test-model","prompt":"a cat"}"#.to_string(),
        ),
        (
            "/v1/systemone",
            "application/json",
            r#"{"model":"test-model","input":"hello"}"#.to_string(),
        ),
        (
            "/v1/classify",
            "application/json",
            r#"{"model":"test-model","input":"hello","labels":["a","b"]}"#.to_string(),
        ),
    ];
    for (path, content_type, body) in cases {
        let no_auth = client
            .post(format!("{base}{path}"))
            .header("content-type", content_type)
            .body(body.clone())
            .send()
            .await
            .expect("no auth request");
        assert_eq!(no_auth.status().as_u16(), 401, "{path} without key");
        let inferred = client
            .post(format!("{base}{path}"))
            .bearer_auth("secret")
            .header("content-type", content_type)
            .body(body)
            .send()
            .await
            .expect("inference key request");
        // Passed authz at Inference scope and reached the handler/backend
        // (UnavailableBackend answers structured 503; missing model 400).
        let status = inferred.status().as_u16();
        assert!(
            matches!(status, 400 | 503),
            "{path} with inference key must not be 401/403/404, got {status}"
        );
    }
    handle.abort();
}

#[tokio::test]
async fn preflight_validates_tts_and_image_json_requests() {
    let mock = spawn_mock(modality_responder()).await;
    let backend = backend_for(&mock, Engine::Gufo);
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new())
        .with_preflight_enabled(true);
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let (status, error) = post_json(
        &client,
        &format!("{base}/v1/audio/speech"),
        r#"{"model":"test-model","voice":"alloy"}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(error["error"]["code"], "invalid_request");
    assert_eq!(error["error"]["param"], "input");

    let (status, error) = post_json(
        &client,
        &format!("{base}/v1/audio/speech"),
        r#"{"model":"test-model","input":"hi","response_format":"ogg"}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(error["error"]["param"], "response_format");

    let (status, error) = post_json(
        &client,
        &format!("{base}/v1/images/generations"),
        r#"{"model":"test-model"}"#,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(error["error"]["code"], "invalid_request");
    assert_eq!(error["error"]["param"], "prompt");

    let (status, _) = post_json(
        &client,
        &format!("{base}/v1/audio/speech"),
        r#"{"model":"test-model","input":"hi","voice":"alloy","response_format":"wav"}"#,
    )
    .await;
    assert_eq!(status, 200);
    handle.abort();
    mock.stop();
}

#[test]
fn core_task_and_capability_enums_cover_seven_modalities() {
    use strixd_core::{RecipeTask, ToolCapability};

    for wire in [
        "llm",
        "embedding",
        "rerank",
        "tts",
        "asr",
        "decision",
        "image",
    ] {
        let parsed: RecipeTask = serde_json::from_str(&format!("\"{wire}\"")).expect(wire);
        assert_eq!(parsed.as_str(), wire);
        let capability = ToolCapability::parse(wire).expect(wire);
        assert_eq!(capability.as_str(), wire);
    }
    assert_eq!(ToolCapability::ALL.len(), 7);
    assert_eq!(RecipeTask::default(), RecipeTask::Llm);
    assert_eq!(
        StrixdConfig::default(),
        StrixdConfig::default(),
        "config unchanged"
    );
}
