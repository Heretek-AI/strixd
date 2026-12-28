//! S-11 fix-round integration tests: runners synthesized-error
//! redaction (MINOR), gate-report stored + re-echo redaction
//! (LOW 4), and recipe / runner-manifest text-tree echoes (LOW 5).
//!
//! Kept in their own suite (rather than `tests/api.rs`) so the
//! redaction cases live together; harness is the shared
//! `tests/common/` mock backend.

mod common;

use std::sync::Arc;

use serde_json::{Value, json};
use strixd_core::{
    ArtifactTier, EffectiveTune, Engine, FootprintSource, Recipe, RecipeArtifact, RecipeMemory,
    Tune, TuneLaunch, TuneSource, TuneSources,
};
use strixd_gateway::GatewayState;
use strixd_store::Store;

use common::{MockBackend, loopback_state, spawn_gateway, test_route};

async fn get_json(client: &reqwest::Client, url: &str) -> (u16, Value) {
    let response = client.get(url).send().await.expect("request");
    let status = response.status().as_u16();
    let body = response.json().await.expect("json body");
    (status, body)
}

fn sample_recipe_with_secrets() -> Recipe {
    Recipe {
        schema: "strixd.recipe.v2".to_string(),
        id: "recipes/leaky".to_string(),
        name: "Leaky Recipe".to_string(),
        engine: Engine::LlamaCpp,
        task: strixd_core::RecipeTask::Llm,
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
            source: "https://user:sourcepassword1@example.invalid/model.gguf".to_string(),
            revision: None,
            sha256: None,
        }],
        overlays: Vec::new(),
        drafter: None,
        vision: None,
    }
}

#[tokio::test]
async fn recipes_echo_redacts_source_userinfo() {
    // LOW 5: secrets hide in string arrays / innocent keys; the
    // text-tree pass masks them while legitimate values stay
    // intact. Slim `strixd.recipe.v2` Recipes carry no launch
    // fields (S-26); argv redaction is covered on the S-27
    // effective-tune echo below.
    let backend = Arc::new(MockBackend::empty().with_recipes(vec![sample_recipe_with_secrets()]));
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/recipes")).await;
    handle.abort();
    assert_eq!(status, 200);
    let serialized = body.to_string();
    assert!(
        !serialized.contains("sourcepassword1"),
        "source password must not echo: {serialized}"
    );
    let recipe = &body[0];
    assert_eq!(recipe["schema"], "strixd.recipe.v2");
    assert!(
        recipe.get("launch").is_none() && recipe.get("context_length").is_none(),
        "slim Recipe echo carries no tune fields: {serialized}"
    );
    assert_eq!(
        recipe["artifacts"][0]["source"],
        "https://user:***REDACTED***@example.invalid/model.gguf"
    );
}

fn sample_effective_tune_with_secret_args() -> EffectiveTune {
    EffectiveTune {
        tune: Tune {
            schema: "strixd.tune.v1".to_string(),
            id: "leaky-tune".to_string(),
            name: "Leaky Tune".to_string(),
            engine: None,
            context_length: 32_768,
            launch: TuneLaunch {
                extra_args: vec![
                    "--api-key".to_string(),
                    "extraargssecret1".to_string(),
                    "--api_key".to_string(),
                    "underscoresecret2".to_string(),
                    "--password=alpha beta".to_string(),
                    "--speculative".to_string(),
                    "--flash-attn".to_string(),
                    "on".to_string(),
                ],
                sentinel: false,
                runner_configuration: None,
            },
            vision: false,
            speculation: false,
            speculation_mode: None,
            kv_cache_quant: None,
            enable_thinking: false,
        },
        sources: TuneSources::all(TuneSource::Tune),
        restart_required: false,
        restart_required_keys: Vec::new(),
    }
}

#[tokio::test]
async fn effective_tune_echo_redacts_extra_args() {
    // S-27 read contract: the resolved tune echoes its effective
    // extra_args (argv secrets masked, legitimate args intact) and
    // per-key sources provenance.
    let backend = Arc::new(
        MockBackend::empty().with_effective_tune(sample_effective_tune_with_secret_args()),
    );
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new());
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(
        &client,
        &format!("{base}/api/v1/assignments/leaky/effective-tune"),
    )
    .await;
    handle.abort();
    assert_eq!(status, 200);
    let serialized = body.to_string();
    assert!(
        !serialized.contains("extraargssecret1")
            && !serialized.contains("underscoresecret2")
            && !serialized.contains("alpha")
            && !serialized.contains(" beta"),
        "extra_arg secrets (including inline spaces) must not echo: {serialized}"
    );
    assert_eq!(
        body["launch"]["extra_args"],
        json!([
            "--api-key",
            "***REDACTED***",
            "--api_key",
            "***REDACTED***",
            "--password=***REDACTED***",
            "--speculative",
            "--flash-attn",
            "on"
        ]),
        "legitimate extra_args intact, secrets masked: {serialized}"
    );
    assert_eq!(body["sources"]["context_length"], "tune");
    assert_eq!(body["restart_required"], false);
}

#[tokio::test]
async fn runners_fetch_error_message_is_redacted() {
    // MINOR: the synthesized `failed to fetch runners manifest: …`
    // message embeds the runtime error, which here carries the
    // configured URL's userinfo password (non-https scheme makes
    // URL validation fail before any network I/O).
    let backend = Arc::new(MockBackend::empty());
    let state = loopback_state(vec![test_route("test-model")], backend, Vec::new())
        .with_runners_url(Some(
            "ftp://user:runnersecret99@example.invalid/runners.json".to_string(),
        ));
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (status, body) = get_json(&client, &format!("{base}/api/v1/runners")).await;
    handle.abort();
    assert_eq!(status, 503, "body: {body}");
    let message = body["error"]["message"]
        .as_str()
        .expect("error message")
        .to_string();
    assert!(
        !message.contains("runnersecret99"),
        "password from error text must be redacted: {message}"
    );
    assert!(
        message.contains("***REDACTED***") || !message.contains("example.invalid"),
        "url userinfo masked: {message}"
    );
}

async fn store_state() -> GatewayState {
    let store = Store::connect_memory().await.expect("memory store");
    GatewayState::with_store(
        vec![test_route("test-model")],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(MockBackend::empty()),
        Some(store),
    )
    .expect("valid store state")
}

#[tokio::test]
async fn gate_report_redacts_response_stored_and_refetched() {
    // LOW 4: userinfo in `url` + a secret-looking hardware value
    // must appear in neither the create response nor the stored /
    // re-fetched benchmark echo.
    let state = store_state().await;
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let payload = json!({
        "runner_id": "leaky-runner",
        "version": "1.0.0",
        "sha256": "a".repeat(64),
        "result": "pass",
        "url": "https://user:gatepassword1@example.invalid/report",
        "engine": "llama-cpp",
        "hardware": { "api_key_hint": "hardwareSecretValue1", "gpu": "gfx1151" },
        "metrics": { "decode_tok_s": 42.0 },
    });
    let response = client
        .post(format!("{base}/api/v1/benchmarks/gate-report"))
        .json(&payload)
        .send()
        .await
        .expect("gate report request");
    assert_eq!(response.status().as_u16(), 200);
    let created: Value = response.json().await.expect("gate report json");
    let created_text = created.to_string();
    assert!(
        !created_text.contains("gatepassword1"),
        "url password in response: {created_text}"
    );
    assert!(
        !created_text.contains("hardwareSecretValue1"),
        "hardware secret in response: {created_text}"
    );
    assert_eq!(created["hardware"]["gpu"], "gfx1151");

    let (status, list) = get_json(&client, &format!("{base}/api/v1/benchmarks")).await;
    handle.abort();
    assert_eq!(status, 200, "body: {list}");
    let serialized = list.to_string();
    assert!(
        !serialized.contains("gatepassword1"),
        "url password in stored/refetched echo: {serialized}"
    );
    assert!(
        !serialized.contains("hardwareSecretValue1"),
        "hardware secret in stored/refetched echo: {serialized}"
    );
}
