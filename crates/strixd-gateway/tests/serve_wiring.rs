//! S-01 `serve` wiring integration tests: `Route` persistence
//! across a restart (file-backed store + HTTP), and `Slot` load
//! persistence through `SchedulerBackend` — including the
//! store-write-failure injection (closed pool) where the load
//! must still succeed.
//!
//! The restart test drives the real management API against a
//! `MockBackend`-free `UnavailableBackend` state carrying a
//! file store, then rebuilds state from the same database file
//! the way `run_serve` does at boot. The slot test uses a fake
//! `EngineAdapter` (`sleep` argv, the runtime scheduler test
//! pattern) plus a loopback health server on the first
//! scheduler-allocated port.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use strixd_core::{
    ArtifactTier, Engine, FootprintSource, MemoryBudget, Recipe, RecipeArtifact, RecipeCatalog,
    RecipeLaunch, RecipeMemory, Route, TierStore,
};
use strixd_gateway::{
    FIRST_SLOT_PORT, GatewayState, SchedulerBackend, SlotBackend, UnavailableBackend,
};
mod common;

use common::MockBackend;
use strixd_runtime::{
    EngineAdapter, LaunchCommand, LaunchRequest, ReadinessProbeKind, RuntimeError, TierStoreManager,
};
use strixd_store::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tracing_subscriber::prelude::*;

/// Serializes tests that bind the deterministic scheduler ports
/// (19000+): cargo runs integration tests in parallel threads, and
/// two backends allocating from the same port range would race.
static SLOT_PORT_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Serves `state` on an ephemeral loopback port (the shared
/// `common` harness would drag unused mock helpers into this
/// test target; a local spawn keeps it self-contained).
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

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "strixd-gateway-serve-wiring-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

async fn get_json(client: &reqwest::Client, url: &str) -> (u16, Value) {
    let response = client.get(url).send().await.expect("request");
    let status = response.status().as_u16();
    let body = response.json().await.expect("json body");
    (status, body)
}

#[tokio::test]
async fn route_created_via_api_survives_restart() {
    let dir = unique_temp_dir("routes");
    let db_path = dir.join("strixd.db");
    let client = reqwest::Client::new();

    // First boot: create a Route through the management API.
    let store = Store::connect(&db_path).await.expect("first store");
    let state = GatewayState::with_store(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(UnavailableBackend),
        Some(store.clone()),
    )
    .expect("valid state");
    let (base, handle) = spawn_gateway(state).await;
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "persisted-model", "recipe_ids": ["recipes/test"] }))
        .send()
        .await
        .expect("create route");
    assert_eq!(response.status().as_u16(), 201);
    handle.abort();
    store.pool().close().await;

    // Restart: fresh pool on the same file; routes load back the
    // way run_serve loads them (store rows -> core Routes).
    let store = Store::connect(&db_path).await.expect("restarted store");
    let records = store.list_routes().await.expect("list routes");
    assert_eq!(records.len(), 1);
    let routes: Vec<Route> = records
        .iter()
        .map(|record| Route {
            alias: record.alias.clone(),
            recipe_ids: serde_json::from_str(&record.recipe_ids_json).expect("recipe ids json"),
        })
        .collect();
    let state = GatewayState::with_store(
        routes,
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(UnavailableBackend),
        Some(store),
    )
    .expect("valid restarted state");
    let (base, handle) = spawn_gateway(state).await;

    let (status, body) = get_json(&client, &format!("{base}/api/v1/routes")).await;
    assert_eq!(status, 200);
    let aliases: Vec<&str> = body
        .as_array()
        .expect("routes array")
        .iter()
        .map(|route| route["alias"].as_str().expect("alias"))
        .collect();
    assert_eq!(aliases, vec!["persisted-model"]);

    let (_, models) = get_json(&client, &format!("{base}/v1/models")).await;
    let ids: Vec<&str> = models["data"]
        .as_array()
        .expect("models array")
        .iter()
        .map(|model| model["id"].as_str().expect("model id"))
        .collect();
    assert!(
        ids.contains(&"persisted-model"),
        "restarted route must serve /v1/models: {ids:?}"
    );

    // The loaded alias is claimed: re-creating it conflicts.
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "persisted-model", "recipe_ids": ["recipes/test"] }))
        .send()
        .await
        .expect("duplicate create");
    assert_eq!(response.status().as_u16(), 409);
    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake engine: `sleep 30` argv (never exits during the test),
/// health polled at the scheduler-allocated loopback port.
struct FakeAdapter {
    engine: Engine,
}

impl EngineAdapter for FakeAdapter {
    fn engine(&self) -> Engine {
        self.engine
    }

    fn binary_name(&self) -> &'static str {
        "sleep"
    }

    fn health_url(&self, host: &str, port: u16) -> String {
        format!("http://{host}:{port}/health")
    }

    fn readiness_probe_kind(&self) -> ReadinessProbeKind {
        // The fake recipe engine is the verified LlamaCpp, so the
        // fake adapter declares the S-04 models probe and the
        // python engine below serves a nonempty `/v1/models`.
        ReadinessProbeKind::ModelsNonEmpty
    }

    fn build_command(&self, req: &LaunchRequest) -> Result<LaunchCommand, RuntimeError> {
        // The child binds the allocated port itself (python HTTP
        // server): pre-binding health servers would now be
        // skipped by the allocator occupancy probe (finding 2).
        Ok(LaunchCommand {
            program: "python3".to_string(),
            args: vec![
                "-c".to_string(),
                ENGINE_SCRIPT.to_string(),
                req.port.to_string(),
            ],
            env: Vec::new(),
            mode: req.mode,
            container_image: req.container_image.clone(),
            container_name: None,
        })
    }
}

/// Child-process loopback engine for `FakeAdapter`: serves
/// `/health` and one canned chat completion on the port given
/// as argv[2]. Test harness only.
const ENGINE_SCRIPT: &str = r#"
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def do_GET(self):
        if self.path.startswith("/v1/models"):
            body = b'{"object":"list","data":[{"id":"fixture-model","object":"model"}]}'
            ctype = "application/json"
        else:
            body = b"ok"
            ctype = "text/plain"
        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        if length:
            self.rfile.read(length)
        body = (
            b'{"id":"chatcmpl-fixture","object":"chat.completion","created":0,'
            b'"model":"fixture-model","choices":[{"index":0,"message":'
            b'{"role":"assistant","content":"fixture hello"},'
            b'"finish_reason":"stop"}],"usage":{"prompt_tokens":1,'
            b'"completion_tokens":1,"total_tokens":2}}'
        )
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

HTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
"#;

/// Adapter factory returning a `FakeAdapter` that records every
/// built launch command into `recorded` (container-image test).
fn recording_factory(
    recorded: Arc<std::sync::Mutex<Vec<LaunchCommand>>>,
) -> strixd_runtime::AdapterFactory {
    Arc::new(move |engine| {
        Box::new(RecordingAdapter {
            engine,
            recorded: Arc::clone(&recorded),
        }) as Box<dyn EngineAdapter>
    })
}

struct RecordingAdapter {
    engine: Engine,
    recorded: Arc<std::sync::Mutex<Vec<LaunchCommand>>>,
}

impl EngineAdapter for RecordingAdapter {
    fn engine(&self) -> Engine {
        self.engine
    }

    fn binary_name(&self) -> &'static str {
        "python3"
    }

    fn health_url(&self, host: &str, port: u16) -> String {
        format!("http://{host}:{port}/health")
    }

    fn build_command(&self, req: &LaunchRequest) -> Result<LaunchCommand, RuntimeError> {
        // Records the exact request the scheduler worker built
        // (mode + image from backend config), then execs the
        // python engine directly so the load completes without a
        // container runtime on the test host. The real podman
        // argv wrapping (`finish()`: run/--entrypoint/image) is
        // covered by strixd-runtime's adapter tests.
        let command = LaunchCommand {
            program: "python3".to_string(),
            args: vec![
                "-c".to_string(),
                ENGINE_SCRIPT.to_string(),
                req.port.to_string(),
            ],
            env: Vec::new(),
            mode: req.mode,
            container_image: req.container_image.clone(),
            container_name: Some(req.slot_name.clone()),
        };
        self.recorded
            .lock()
            .expect("recorded lock")
            .push(command.clone());
        Ok(command)
    }
}

fn fake_factory() -> strixd_runtime::AdapterFactory {
    Arc::new(|engine| Box::new(FakeAdapter { engine }) as Box<dyn EngineAdapter>)
}

fn fake_recipe() -> Recipe {
    Recipe {
        schema: "strixd.recipe.v1".to_string(),
        id: "recipes/test".to_string(),
        name: "Test Recipe".to_string(),
        engine: Engine::LlamaCpp,
        context_length: 32_768,
        revision: None,
        sha256: None,
        memory: RecipeMemory {
            estimated_ram_gib: 1.0,
            min_host_ram_gib: 32,
            context_assumption: None,
            source: FootprintSource::default(),
            measured_on: None,
        },
        launch: RecipeLaunch::default(),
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

/// Occupies `port` for the allocator probe test: a bare
/// listener that never accepts (a surviving `Engine` from a
/// previous daemon). Kept distinct from the self-binding fake
/// child used elsewhere.
async fn spawn_health_server_on(port: u16) -> tokio::task::JoinHandle<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind health server on slot port");
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut request = [0_u8; 1024];
                let _ = socket.read(&mut request).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = socket.flush().await;
            });
        }
    })
}

fn fake_backend(store: Option<Store>) -> SchedulerBackend {
    fake_backend_with(
        vec![Route {
            alias: "fake-model".to_string(),
            recipe_ids: vec!["recipes/test".to_string()],
        }],
        4 * 1024 * 1024 * 1024,
        store,
    )
}

fn fake_backend_with(routes: Vec<Route>, max_bytes: u64, store: Option<Store>) -> SchedulerBackend {
    let recipe = fake_recipe();
    let mut recipes = HashMap::new();
    recipes.insert(recipe.id.clone(), recipe);
    let mut model_paths = HashMap::new();
    model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
    SchedulerBackend::with_mode_and_store(
        MemoryBudget {
            max_bytes,
            reserve_bytes: 0,
        },
        fake_factory(),
        routes,
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Native,
        None,
        strixd_core::Channel::Nightly,
        store,
    )
}

/// `fake_backend_with` twin on the watchdog-interval
/// constructor (S-05): tests drive the worker `select!` tick with
/// short intervals instead of the 3s production default.
fn fake_backend_with_watchdog_interval(
    routes: Vec<Route>,
    max_bytes: u64,
    store: Option<Store>,
    watchdog_interval: std::time::Duration,
) -> SchedulerBackend {
    let recipe = fake_recipe();
    let mut recipes = HashMap::new();
    recipes.insert(recipe.id.clone(), recipe);
    let mut model_paths = HashMap::new();
    model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
    SchedulerBackend::with_mode_and_store_and_host_memory_and_watchdog_interval(
        MemoryBudget {
            max_bytes,
            reserve_bytes: 0,
        },
        fake_factory(),
        routes,
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Native,
        None,
        strixd_core::Channel::Nightly,
        store,
        None,
        watchdog_interval,
    )
}

fn now_ms_for_watchdog_test() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Field collector for [`RecordingLayer`]: appends
/// `name=value` pairs to the rendered warning line.
struct Collector<'a>(&'a mut String);

impl tracing::field::Visit for Collector<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        let _ = write!(self.0, " {}={value:?}", field.name());
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        use std::fmt::Write as _;
        let _ = write!(self.0, " {}={value}", field.name());
    }
}

/// `tracing` layer recording formatted `WARN` events (finding
/// 13). Installed as the GLOBAL default subscriber for this
/// test process (once, guarded): scoped dispatch does not cross
/// to the scheduler worker thread, but the global default does.
/// Only this test's slot id is asserted, so concurrent test
/// warnings cannot false-positive it.
struct RecordingLayer {
    events: Arc<std::sync::Mutex<Vec<String>>>,
}

impl<S> tracing_subscriber::layer::Layer<S> for RecordingLayer
where
    S: tracing::Subscriber,
{
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut line = format!("WARN {}", event.metadata().target());
        event.record(&mut Collector(&mut line));
        // `message` is a record_debug field for literal messages:
        // it lands in the collected line via record_debug above.
        self.events.lock().expect("events lock").push(line);
    }
}

#[tokio::test]
async fn slot_load_succeeds_when_store_write_fails_and_persists_when_healthy() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;

    // Failure injection (recoverable): a trigger rejecting
    // INSERTs into `slots` makes every persistence-sink write
    // fail while reads keep working — cleaner teardown than a
    // closed pool, and the same warn-path coverage (finding 13
    // captures the warning below).
    let dir = unique_temp_dir("store-failure");
    let broken = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");
    sqlx::query(
        "CREATE TRIGGER fail_slot_insert BEFORE INSERT ON slots \
         BEGIN SELECT RAISE(ABORT, 'injected slot-write failure'); END",
    )
    .execute(broken.pool())
    .await
    .expect("install slot-write trigger");

    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let layer = RecordingLayer {
        events: Arc::clone(&events),
    };
    // Global default (once): the worker thread inherits it,
    // unlike scoped task-local dispatch.
    let subscriber = tracing_subscriber::registry().with(layer);
    let _installed = tracing::subscriber::set_global_default(subscriber);
    let dead_backend = fake_backend(Some(broken.clone()));
    let target = dead_backend
        .ensure_loaded("fake-model")
        .await
        .expect("load must succeed despite store-write failure");
    // Unload so teardown completes cleanly (trigger only blocks
    // INSERTs; deletes still work).
    let _ = dead_backend.unload_slot("fake-model").await;
    drop(dead_backend);
    assert!(
        target.base_url.starts_with("http://127.0.0.1:"),
        "target: {}",
        target.base_url
    );
    assert_eq!(target.engine, Engine::LlamaCpp);
    // Finding 13: the sink's best-effort warning naming this
    // Slot must have been emitted (worker thread event).
    let captured = events.lock().expect("events lock").clone();
    assert!(
        captured
            .iter()
            .any(|line| line.contains("fake-model")
                && line.contains("failed to persist slot record")),
        "expected a WARN naming slot fake-model, captured: {captured:?}"
    );
    broken.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
    // Healthy store: the load persists a Running row, pin mirrors
    // into it, and unload deletes it. File-backed (production
    // shape): the 1-connection memory pool stalls backend drop()
    // for 30s (see the shutdown test's note).
    let dir = unique_temp_dir("healthy-load");
    let store = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");
    let backend = fake_backend(Some(store.clone()));
    backend
        .ensure_loaded("fake-model")
        .await
        .expect("load with healthy store");
    let record = store
        .get_slot("fake-model")
        .await
        .expect("get persisted slot")
        .expect("slot row persisted on load");
    assert_eq!(record.state, "running");
    assert_eq!(record.recipe_id, "recipes/test");
    assert_eq!(record.engine, "llama-cpp");
    assert!(record.pid.is_some_and(|pid| pid > 0));

    assert!(backend.pin_slot("fake-model", true).await.expect("pin"));
    let record = store
        .get_slot("fake-model")
        .await
        .expect("get pinned slot")
        .expect("slot row present");
    assert!(record.pinned, "pin must mirror into the persisted row");

    assert!(backend.unload_slot("fake-model").await.expect("unload"));
    assert_eq!(
        store
            .get_slot("fake-model")
            .await
            .expect("get after unload"),
        None,
        "unload must delete the persisted row"
    );
    drop(backend);
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Acceptance #1 end-to-end (S-01 fix round): a fixture catalog
/// on disk feeds the real `SchedulerBackend` (fake adapter +
/// loopback engine answering health and chat on the first slot
/// port), reachable through `GatewayState` at
/// `POST /v1/chat/completions`, and the load persists a
/// `running` Slot row.
/// Writes the fixture catalog under `dir/dist`, loads it the way
/// `run_serve` does (directory form), derives the model path
/// through the Tier Store, and builds the scheduler backend.
/// Returns `(backend, recipe, route)`.
fn fixture_catalog_backend(
    dir: &std::path::Path,
    store: Store,
) -> (Arc<SchedulerBackend>, Recipe, Route) {
    let dist = dir.join("dist");
    std::fs::create_dir_all(&dist).expect("create catalog dist dir");
    std::fs::write(
        dist.join("catalog.json"),
        r#"{
  "recipes": [
    {
      "artifacts": [
        {"kind": "weights", "source": "hf://example/fixture.gguf", "tier": "model_dir"}
      ],
      "context_length": 32768,
      "engine": "llama-cpp",
      "id": "recipes/fixture-chat",
      "launch": {"extra_args": []},
      "memory": {"estimated_ram_gib": 1.0, "min_host_ram_gib": 32},
      "name": "Fixture Chat Recipe",
      "schema": "strixd.recipe.v1"
    }
  ],
  "schema": "strixd.catalog.v1"
}"#,
    )
    .expect("write fixture catalog");

    let catalog = RecipeCatalog::load_from_path(&dist).expect("load fixture catalog");
    assert_eq!(catalog.recipes.len(), 1);
    let recipe = catalog.recipes[0].clone();
    let tier_store = TierStore {
        model_dir: dir.join("models"),
        nvme_tier_dir: None,
    };
    let weights = recipe
        .artifacts
        .iter()
        .find(|artifact| artifact.kind == "weights")
        .expect("fixture weights artifact");
    let model_path = TierStoreManager::new(tier_store)
        .resolve(weights)
        .expect("derive model path in Tier Store");
    let mut recipes = HashMap::new();
    recipes.insert(recipe.id.clone(), recipe.clone());
    let mut model_paths = HashMap::new();
    model_paths.insert(recipe.id.clone(), model_path);
    let route = Route {
        alias: "fixture-model".to_string(),
        recipe_ids: vec![recipe.id.clone()],
    };
    let backend = Arc::new(SchedulerBackend::with_mode_and_store(
        MemoryBudget {
            max_bytes: 4 * 1024 * 1024 * 1024,
            reserve_bytes: 0,
        },
        fake_factory(),
        vec![route.clone()],
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Native,
        None,
        strixd_core::Channel::Nightly,
        Some(store),
    ));
    (backend, recipe, route)
}

#[tokio::test]
async fn fixture_catalog_slot_serves_chat_completion_and_persists_running_row() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("e2e-catalog");
    // File-backed store: see the shutdown test for why the
    // single-connection memory pool is avoided around drop().
    let store = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");

    let (backend, recipe, route) = fixture_catalog_backend(&dir, store.clone());
    let state = GatewayState::with_store(
        vec![route],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
        Some(store.clone()),
    )
    .expect("valid gateway state");
    let (base, handle) = spawn_gateway(state).await;

    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": "fixture-model",
            "messages": [{ "role": "user", "content": "hello" }],
        }))
        .send()
        .await
        .expect("chat completion request");
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.expect("chat completion json");
    assert_eq!(body["model"], "fixture-model");
    assert_eq!(
        body["choices"][0]["message"]["content"], "fixture hello",
        "completion body: {body}"
    );

    let record = store
        .get_slot("fixture-model")
        .await
        .expect("get persisted slot")
        .expect("slot row persisted by catalog-driven load");
    assert_eq!(record.state, "running");
    assert_eq!(record.recipe_id, recipe.id);
    assert_eq!(record.engine, "llama-cpp");

    drop(client);
    handle.abort();
    let _ = handle.await;
    drop(backend);
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Eviction sweep (S-01 fix round): loading a second Slot under
/// a Memory Budget that fits only one evicts the first, and its
/// persisted `running` row is deleted.
#[tokio::test]
async fn evicted_slot_row_is_deleted_after_next_load() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("eviction");
    let store = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");
    // Budget fits one 1.0 GiB recipe (1.5 GiB max), never two.
    let backend = fake_backend_with(
        vec![
            Route {
                alias: "model-a".to_string(),
                recipe_ids: vec!["recipes/test".to_string()],
            },
            Route {
                alias: "model-b".to_string(),
                recipe_ids: vec!["recipes/test".to_string()],
            },
        ],
        3 * 1024 * 1024 * 1024 / 2,
        Some(store.clone()),
    );
    backend.ensure_loaded("model-a").await.expect("load a");
    assert_eq!(
        store
            .get_slot("model-a")
            .await
            .expect("get a")
            .expect("a persisted")
            .state,
        "running"
    );

    backend
        .ensure_loaded("model-b")
        .await
        .expect("load b evicts a");
    assert_eq!(
        store
            .get_slot("model-a")
            .await
            .expect("get a after eviction"),
        None,
        "evicted slot row must be deleted by the post-load sweep"
    );
    assert_eq!(
        store
            .get_slot("model-b")
            .await
            .expect("get b")
            .expect("b persisted")
            .state,
        "running"
    );
    let live: Vec<String> = backend
        .list_slots()
        .await
        .iter()
        .map(|slot| slot.id.clone())
        .collect();
    assert_eq!(live, vec!["model-b".to_string()]);

    drop(backend);
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Shutdown sink (S-01 fix round): dropping the backend drains
/// (unloads) every Slot and deletes their persisted rows, like
/// the unload handler does.
///
/// Uses a file-backed store (the production shape): with the
/// single-connection in-memory pool, release bookkeeping is
/// bound to this test's runtime thread, which blocks inside
/// `drop()` waiting for the drain — the worker's delete then
/// starves on pool acquire (verified empirically:
/// `PoolTimedOut`, idle=0 before drop). A file pool opens a
/// fresh connection for the delete instead.
#[tokio::test]
async fn slot_row_is_deleted_on_backend_shutdown() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("shutdown");
    let store = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");
    let backend = fake_backend(Some(store.clone()));
    backend.ensure_loaded("fake-model").await.expect("load");
    assert!(
        store
            .get_slot("fake-model")
            .await
            .expect("get slot")
            .is_some()
    );

    drop(backend);
    assert_eq!(
        store
            .get_slot("fake-model")
            .await
            .expect("get after shutdown"),
        None,
        "shutdown drain must delete the persisted row"
    );
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Port probe (`CodeRabbit` #93 finding 2): with 19000 occupied by
/// a surviving listener, allocation skips it and the load lands
/// on the next port — never adopts/reuses the stale listener.
#[tokio::test]
async fn occupied_first_slot_port_is_skipped_by_allocator() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let occupant = spawn_health_server_on(FIRST_SLOT_PORT).await;
    let backend = fake_backend(None);
    let target = backend
        .ensure_loaded("fake-model")
        .await
        .expect("load with 19000 occupied");
    assert_eq!(
        target.base_url,
        format!("http://127.0.0.1:{}", FIRST_SLOT_PORT + 1),
        "allocator must skip the occupied first slot port"
    );
    drop(backend);
    occupant.abort();
}

/// Container launch reaches the adapter with an image
/// (`CodeRabbit` #93 finding 1): a container-mode backend built
/// with a configured image hands that image to every launch, and
/// the load succeeds through the real scheduler path. The
/// recording adapter plays the container runtime's role of
/// exec'ing the engine directly.
#[tokio::test]
async fn container_mode_launch_carries_configured_image() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recipe = fake_recipe();
    let mut recipes = HashMap::new();
    recipes.insert(recipe.id.clone(), recipe);
    let mut model_paths = HashMap::new();
    model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
    let backend = SchedulerBackend::with_mode_and_store(
        MemoryBudget {
            max_bytes: 4 * 1024 * 1024 * 1024,
            reserve_bytes: 0,
        },
        recording_factory(Arc::clone(&recorded)),
        vec![Route {
            alias: "container-model".to_string(),
            recipe_ids: vec!["recipes/test".to_string()],
        }],
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Container,
        Some("example.test/runner:1".to_string()),
        strixd_core::Channel::Nightly,
        None,
    );
    assert_eq!(
        backend.container_image(),
        Some("example.test/runner:1"),
        "configured image must reach the backend"
    );
    backend
        .ensure_loaded("container-model")
        .await
        .expect("container-mode load with configured image");
    // Kill the child directly: supervisor stop of the python
    // child proved host-flaky in teardown (leaked listener);
    // this test asserts launch configuration, not drain.
    let child_pid = backend
        .list_slots()
        .await
        .iter()
        .find(|slot| slot.id == "container-model")
        .and_then(|slot| slot.pid)
        .expect("live slot pid");
    let _ = tokio::process::Command::new("kill")
        .args(["-KILL", &child_pid.to_string()])
        .status()
        .await;
    let commands = recorded.lock().expect("recorded lock");
    assert_eq!(commands.len(), 1);
    assert_eq!(
        commands[0].container_image.as_deref(),
        Some("example.test/runner:1")
    );
    assert_eq!(commands[0].mode, strixd_core::ExecutionMode::Container);
    drop(commands);
    drop(backend);
}

/// S-05 acceptance through the real worker loop: kill the fake
/// child -> the background tick (50ms interval) tombstones it
/// with NO further backend call in between (the tombstone's
/// `died_at_ms` predates the first post-kill query by a wide
/// margin — a query-prune stamp would land at query time);
/// reload clears it; a repeat death increments the flap count;
/// explicit unload of the live reload records no tombstone.
#[tokio::test]
async fn watchdog_tick_tombstones_killed_child_without_api_call() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let backend = fake_backend_with_watchdog_interval(
        vec![Route {
            alias: "fake-model".to_string(),
            recipe_ids: vec!["recipes/test".to_string()],
        }],
        4 * 1024 * 1024 * 1024,
        None,
        std::time::Duration::from_millis(50),
    );
    backend
        .ensure_loaded("fake-model")
        .await
        .expect("load fake slot");
    let child_pid = backend
        .list_slots()
        .await
        .iter()
        .find(|slot| slot.id == "fake-model")
        .and_then(|slot| slot.pid)
        .expect("live slot pid");

    // Kill, then make NO backend call for several ticks.
    let _ = tokio::process::Command::new("kill")
        .args(["-KILL", &child_pid.to_string()])
        .status()
        .await
        .expect("kill child");
    tokio::time::sleep(std::time::Duration::from_millis(750)).await;
    let query_ms = now_ms_for_watchdog_test();
    let tombstones = backend.tombstones().await;
    assert_eq!(tombstones.len(), 1, "tick tombstone: {tombstones:?}");
    let first = &tombstones[0];
    assert_eq!(first.slot_id, "fake-model");
    assert_eq!(first.recipe_id.as_deref(), Some("recipes/test"));
    assert_eq!(first.pid, Some(child_pid));
    assert_eq!(first.flap_count, 1);
    assert_eq!(first.exit_signal, Some(9), "SIGKILL captured: {first:?}");
    assert!(
        first.died_at_ms < query_ms - 250,
        "tombstone must predate the first post-kill query (tick, not \
         query-prune): died_at={} query_at={query_ms}",
        first.died_at_ms
    );
    assert!(
        backend.list_slots().await.is_empty(),
        "dead slot leaves the live list"
    );

    // Reload clears the tombstone (live wins)...
    backend
        .ensure_loaded("fake-model")
        .await
        .expect("reload after death");
    assert!(
        backend.tombstones().await.is_empty(),
        "reload must clear the tombstone"
    );
    let child_pid2 = backend
        .list_slots()
        .await
        .iter()
        .find(|slot| slot.id == "fake-model")
        .and_then(|slot| slot.pid)
        .expect("reloaded slot pid");

    // ...and a repeat death increments the flap count, again via
    // the background tick alone.
    let _ = tokio::process::Command::new("kill")
        .args(["-KILL", &child_pid2.to_string()])
        .status()
        .await
        .expect("kill reloaded child");
    tokio::time::sleep(std::time::Duration::from_millis(750)).await;
    let second_query_ms = now_ms_for_watchdog_test();
    let tombstones2 = backend.tombstones().await;
    assert_eq!(
        tombstones2.len(),
        1,
        "second tick tombstone: {tombstones2:?}"
    );
    assert_eq!(tombstones2[0].flap_count, 2, "repeat death increments flap");
    assert_eq!(tombstones2[0].pid, Some(child_pid2));
    assert!(
        tombstones2[0].died_at_ms < second_query_ms - 250,
        "second tombstone must predates its first query: died_at={} query_at={second_query_ms}",
        tombstones2[0].died_at_ms
    );

    // Reload once more, then explicit unload of the LIVE slot:
    // an operator action, never a tombstone.
    backend
        .ensure_loaded("fake-model")
        .await
        .expect("second reload");
    assert_eq!(backend.tombstones().await.len(), 0, "tombstone cleared");
    assert!(
        backend
            .unload_slot("fake-model")
            .await
            .expect("unload live"),
        "live slot unloads"
    );
    assert!(
        backend.tombstones().await.is_empty(),
        "explicit unload must not tombstone"
    );
    assert_eq!(backend.list_slots().await.len(), 0, "no live slots left");
    drop(backend);
}

/// Polls `backend.tombstones()` until non-empty (bounded) and
/// returns them — the S-05 tick tests' discovery wait.
async fn poll_tombstones(backend: &SchedulerBackend) -> Vec<strixd_core::SlotTombstone> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let tombstones = backend.tombstones().await;
        if !tombstones.is_empty() {
            return tombstones;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "tick never tombstoned the killed child"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// S-05 review M-3 end-to-end WITH a file-backed store: a death
/// discovered by an ENTRY-POINT prune (`list_slots` command, not
/// the tick) still gets its persisted `running` row swept by the
/// NEXT tick — the tick that sweeps it records no new tombstone
/// itself, so only the unacked-count signal can trigger the sweep.
/// The 2s tick interval keeps the post-discovery window
/// tick-free long enough to assert the row survives discovery,
/// then disappears with no further backend call.
#[tokio::test]
async fn tick_sweeps_row_for_entry_prune_discovered_death() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("sweep-entry-prune");
    let store = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");
    let backend = fake_backend_with_watchdog_interval(
        vec![Route {
            alias: "fake-model".to_string(),
            recipe_ids: vec!["recipes/test".to_string()],
        }],
        4 * 1024 * 1024 * 1024,
        Some(store.clone()),
        std::time::Duration::from_secs(2),
    );
    backend
        .ensure_loaded("fake-model")
        .await
        .expect("load fake slot");
    let row = store
        .get_slot("fake-model")
        .await
        .expect("get persisted slot")
        .expect("load must persist a row");
    assert_eq!(row.state, "running");
    let child_pid = backend
        .list_slots()
        .await
        .iter()
        .find(|slot| slot.id == "fake-model")
        .and_then(|slot| slot.pid)
        .expect("live slot pid");
    let _ = tokio::process::Command::new("kill")
        .args(["-KILL", &child_pid.to_string()])
        .status()
        .await
        .expect("kill child");

    // Entry-point discovery: `list_slots` prunes the corpse (the
    // death is recorded by the ListSlots command, not by a tick).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !backend.list_slots().await.is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "entry prune never discovered the death"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(backend.tombstones().await.len(), 1);
    // Not yet swept: the next tick boundary has not fired (2s
    // interval; we are well inside the first window after load).
    let row = store
        .get_slot("fake-model")
        .await
        .expect("get persisted slot after entry prune");
    assert!(
        row.as_ref().is_some_and(|record| record.state == "running"),
        "row must survive entry-prune discovery until the next tick: {row:?}"
    );

    // No further backend calls: the next tick (which records no
    // new tombstone) sweeps the row via the unacked count.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
    loop {
        if store
            .get_slot("fake-model")
            .await
            .expect("poll row")
            .is_none()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "next tick never swept the entry-prune-discovered death's row"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    drop(backend);
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// S-05 review M-2 end-to-end: a reload that inherits its pin
/// from the persisted row uses state-restoration pinning (not
/// operator pinning), so the flap count survives: die (flap 1) ->
/// reload with stored pin -> die again reads flap 2, never 1.
#[tokio::test]
async fn stored_pin_restore_on_reload_preserves_flap_count() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("restore-flap");
    let store = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");
    let backend = fake_backend_with_watchdog_interval(
        vec![Route {
            alias: "fake-model".to_string(),
            recipe_ids: vec!["recipes/test".to_string()],
        }],
        4 * 1024 * 1024 * 1024,
        Some(store.clone()),
        std::time::Duration::from_millis(50),
    );
    backend
        .ensure_loaded("fake-model")
        .await
        .expect("load fake slot");
    assert!(backend.pin_slot("fake-model", true).await.expect("pin"));
    let child_pid = backend
        .list_slots()
        .await
        .iter()
        .find(|slot| slot.id == "fake-model")
        .and_then(|slot| slot.pid)
        .expect("live slot pid");
    let _ = tokio::process::Command::new("kill")
        .args(["-KILL", &child_pid.to_string()])
        .status()
        .await
        .expect("kill child");
    let tombstones = poll_tombstones(&backend).await;
    assert_eq!(tombstones[0].flap_count, 1);

    // The tick sweep deletes the pinned `running` row with the
    // death (wait for that sweep to actually land — the tombstone
    // poll above can return from an entry-prune before the tick
    // acks/sweeps, and a row inserted now would be swept with it).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while store
        .get_slot("fake-model")
        .await
        .expect("poll row")
        .is_some()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "tick sweep never deleted the dead slot's row"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    // Re-stamp a reconciled-style pinned row (the same shape boot
    // reconciliation leaves) so the reload's stored-pin restore
    // path fires.
    store
        .upsert_slot(&strixd_store::SlotRecord {
            id: "fake-model".to_string(),
            recipe_id: "recipes/test".to_string(),
            engine: "llama-cpp".to_string(),
            state: "running".to_string(),
            pinned: true,
            estimated_ram_bytes: 1024 * 1024 * 1024,
            pid: Some(999_999),
            last_used_at_unix_ms: 1_700_000_100_000,
            created_at: 1_700_000_000_000,
            failure_reason: None,
        })
        .await
        .expect("insert reconciled-style pinned row");
    backend
        .ensure_loaded("fake-model")
        .await
        .expect("reload with stored pin");
    let live = backend.list_slots().await;
    assert!(
        live.iter()
            .any(|slot| slot.id == "fake-model" && slot.pinned),
        "stored pin must be restored on reload: {live:?}"
    );
    let child_pid2 = live
        .iter()
        .find(|slot| slot.id == "fake-model")
        .and_then(|slot| slot.pid)
        .expect("reloaded pid");
    let _ = tokio::process::Command::new("kill")
        .args(["-KILL", &child_pid2.to_string()])
        .status()
        .await
        .expect("kill reloaded child");
    let tombstones2 = poll_tombstones(&backend).await;
    assert_eq!(
        tombstones2[0].flap_count, 2,
        "state-restoration pin must not reset flap (M-2)"
    );
    drop(backend);
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// S-02 end-to-end through the gateway worker: a `Recipe` with
/// `min_host_ram_gib = 128` on an injected 64 `GiB` host is
/// refused by the scheduler before any adapter build, and the
/// refusal names both numbers. The injected snapshot carries
/// `GTT`/`VRAM` totals that must not be summed into host RAM.
#[tokio::test]
async fn host_memory_refusal_names_both_numbers_and_builds_nothing() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut recipe = fake_recipe();
    recipe.memory.min_host_ram_gib = 128;
    let mut recipes = HashMap::new();
    recipes.insert(recipe.id.clone(), recipe);
    let mut model_paths = HashMap::new();
    model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
    let gib = 1024 * 1024 * 1024_u64;
    let backend = SchedulerBackend::with_mode_and_store_and_host_memory(
        MemoryBudget {
            max_bytes: 100 * gib,
            reserve_bytes: 0,
        },
        recording_factory(Arc::clone(&recorded)),
        vec![Route {
            alias: "big-model".to_string(),
            recipe_ids: vec!["recipes/test".to_string()],
        }],
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Native,
        None,
        strixd_core::Channel::Nightly,
        None,
        Some(strixd_sysfs::HostMemory {
            mem_total_bytes: Some(64 * gib),
            cgroup_limit_bytes: None,
            gtt_total_bytes: Some(32 * gib),
            vram_total_bytes: Some(64 * gib),
        }),
    );
    let error = backend
        .ensure_loaded("big-model")
        .await
        .expect_err("128 GiB minimum must be refused on a 64 GiB host");
    let message = error.to_string();
    assert!(
        message.contains("128") && message.contains("64"),
        "refusal must name both numbers: {message}"
    );
    assert!(
        recorded.lock().expect("recorded lock").is_empty(),
        "refusal must happen before any adapter build"
    );
    assert!(
        backend.list_slots().await.is_empty(),
        "refusal must not leave a slot behind"
    );
    drop(backend);
}

/// Pin persistence (`CodeRabbit` #93 findings 4+7): a pin whose
/// load-time row write was lost is persisted from the live
/// snapshot on pin; and a stored pin survives a reload (fresh
/// Slot starts unpinned, stored row wins and re-pins live).
#[tokio::test]
async fn pin_persists_from_live_snapshot_and_survives_reload() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("pin-persist");
    let store = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");
    let backend = fake_backend(Some(store.clone()));
    backend.ensure_loaded("fake-model").await.expect("load");
    // Simulate the lost load-time write, then pin: the pin path
    // must build the row from the live scheduler snapshot.
    store.delete_slot("fake-model").await.expect("delete row");
    assert!(backend.pin_slot("fake-model", true).await.expect("pin"));
    let record = store
        .get_slot("fake-model")
        .await
        .expect("get slot")
        .expect("pin must persist a row built from the live slot");
    assert!(record.pinned);
    assert_eq!(record.state, "running");

    // Unload + reload: the stored pin is deleted with the row on
    // unload, so re-stamp a reconciled-style row (failed+pinned,
    // as boot reconcile leaves it) and reload — the new Slot
    // must come back pinned, in scheduler and store.
    assert!(backend.unload_slot("fake-model").await.expect("unload"));
    store
        .insert_slot(&strixd_store::SlotRecord {
            id: "fake-model".to_string(),
            recipe_id: "recipes/test".to_string(),
            engine: "llama-cpp".to_string(),
            state: "running".to_string(),
            pinned: true,
            estimated_ram_bytes: 1024,
            pid: Some(999_999),
            last_used_at_unix_ms: 1_700_000_100_000,
            created_at: 1_700_000_000_000,
            failure_reason: None,
        })
        .await
        .expect("insert reconciled-style pinned row");
    backend.ensure_loaded("fake-model").await.expect("reload");
    let record = store
        .get_slot("fake-model")
        .await
        .expect("get slot")
        .expect("row present");
    assert!(record.pinned, "stored pin must survive reload");
    assert_eq!(record.state, "running");
    let live = backend.list_slots().await;
    assert!(
        live.iter()
            .any(|slot| slot.id == "fake-model" && slot.pinned),
        "live slot must be re-pinned after reload: {live:?}"
    );
    drop(backend);
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Adapter whose child exits immediately for one recipe id
/// (post-eviction spawn failure for the finding-6 test).
struct FlakyAdapter {
    engine: Engine,
}

impl EngineAdapter for FlakyAdapter {
    fn engine(&self) -> Engine {
        self.engine
    }

    fn binary_name(&self) -> &'static str {
        "python3"
    }

    fn health_url(&self, host: &str, port: u16) -> String {
        format!("http://{host}:{port}/health")
    }

    fn build_command(&self, req: &LaunchRequest) -> Result<LaunchCommand, RuntimeError> {
        if req.recipe.id == "recipes/broken" {
            // Exits at once: the supervisor's health wait fails
            // AFTER the scheduler already evicted the victim.
            return Ok(LaunchCommand {
                program: "/bin/false".to_string(),
                args: Vec::new(),
                env: Vec::new(),
                mode: req.mode,
                container_image: req.container_image.clone(),
                container_name: None,
            });
        }
        Ok(LaunchCommand {
            program: "python3".to_string(),
            args: vec![
                "-c".to_string(),
                ENGINE_SCRIPT.to_string(),
                req.port.to_string(),
            ],
            env: Vec::new(),
            mode: req.mode,
            container_image: req.container_image.clone(),
            container_name: None,
        })
    }
}

/// Failed-load sweep (`CodeRabbit` #93 finding 6): the scheduler
/// evicts A to make room for B, then B's spawn fails — A's
/// persisted row must still be swept, and the original load
/// error must propagate unchanged.
#[tokio::test]
async fn evicted_row_is_swept_even_when_replacement_load_fails() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("sweep-fail");
    let store = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");

    let mut broken_recipe = fake_recipe();
    broken_recipe.id = "recipes/broken".to_string();
    let mut recipes = HashMap::new();
    recipes.insert("recipes/test".to_string(), fake_recipe());
    recipes.insert(broken_recipe.id.clone(), broken_recipe);
    let mut model_paths = HashMap::new();
    model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
    model_paths.insert("recipes/broken".to_string(), PathBuf::from("broken.gguf"));
    let backend = SchedulerBackend::with_mode_and_store(
        MemoryBudget {
            // Fits one 1.0 GiB recipe, never two: B evicts A.
            max_bytes: 3 * 1024 * 1024 * 1024 / 2,
            reserve_bytes: 0,
        },
        Arc::new(|engine| Box::new(FlakyAdapter { engine }) as Box<dyn EngineAdapter>),
        vec![
            Route {
                alias: "model-a".to_string(),
                recipe_ids: vec!["recipes/test".to_string()],
            },
            Route {
                alias: "model-b".to_string(),
                recipe_ids: vec!["recipes/broken".to_string()],
            },
        ],
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Native,
        None,
        strixd_core::Channel::Nightly,
        Some(store.clone()),
    );

    backend.ensure_loaded("model-a").await.expect("load a");
    assert!(
        store.get_slot("model-a").await.expect("get a").is_some(),
        "A row persisted after load"
    );

    // B evicts A, then its child exits pre-health: error surfaces…
    let failed = backend.ensure_loaded("model-b").await;
    assert!(
        failed.is_err(),
        "broken child must fail the load: {failed:?}"
    );
    // …but A's evicted row was still swept (finding 6).
    assert_eq!(
        store
            .get_slot("model-a")
            .await
            .expect("get a after failed b"),
        None,
        "evicted row must be swept even when the replacement load fails"
    );
    assert_eq!(
        store.get_slot("model-b").await.expect("get b"),
        None,
        "failed load must not persist its own row"
    );
    drop(backend);
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stale-row sweep (`CodeRabbit` #93 finding 5): a `running` row
/// for a slot the scheduler already pruned (dead child) is
/// deleted by an explicit unload returning `Ok(false)`, and by
/// the shutdown drain; historical `failed` rows are kept.
#[tokio::test]
async fn stale_running_row_swept_by_unload_false_and_shutdown() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("stale-sweep");
    let store = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");
    let backend = fake_backend(Some(store.clone()));
    backend.ensure_loaded("fake-model").await.expect("load");

    // Ghost rows: one running (stale claim), one failed (history).
    for (id, state) in [("ghost-running", "running"), ("ghost-failed", "failed")] {
        store
            .insert_slot(&strixd_store::SlotRecord {
                id: id.to_string(),
                recipe_id: "recipes/test".to_string(),
                engine: "llama-cpp".to_string(),
                state: state.to_string(),
                pinned: false,
                estimated_ram_bytes: 1024,
                pid: Some(999_997),
                last_used_at_unix_ms: 1_700_000_100_000,
                created_at: 1_700_000_000_000,
                failure_reason: None,
            })
            .await
            .expect("insert ghost row");
    }

    // Explicit unload of the non-live id: scheduler says false,
    // row still deleted (finding 5); the failed history stays.
    assert!(
        !backend
            .unload_slot("ghost-running")
            .await
            .expect("unload ghost")
    );
    assert_eq!(
        store.get_slot("ghost-running").await.expect("get ghost"),
        None
    );
    assert!(
        store
            .get_slot("ghost-failed")
            .await
            .expect("get failed")
            .is_some(),
        "historical failed rows must be kept"
    );

    // Shutdown drain sweeps the remaining live slot's row and
    // any other stale running rows, still keeping failed history.
    store
        .insert_slot(&strixd_store::SlotRecord {
            id: "ghost-running-2".to_string(),
            recipe_id: "recipes/test".to_string(),
            engine: "llama-cpp".to_string(),
            state: "running".to_string(),
            pinned: false,
            estimated_ram_bytes: 1024,
            pid: Some(999_996),
            last_used_at_unix_ms: 1_700_000_100_000,
            created_at: 1_700_000_000_000,
            failure_reason: None,
        })
        .await
        .expect("insert second ghost");
    drop(backend);
    assert_eq!(
        store.get_slot("fake-model").await.expect("get live"),
        None,
        "shutdown must delete the live slot row"
    );
    assert_eq!(
        store.get_slot("ghost-running-2").await.expect("get ghost2"),
        None,
        "shutdown sweep must delete stale running rows"
    );
    assert!(
        store
            .get_slot("ghost-failed")
            .await
            .expect("get failed")
            .is_some(),
        "failed history survives shutdown sweep"
    );
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Failed-row survival (`CodeRabbit` #93 finding 10): unload of a
/// boot-reconciled `failed` Slot (which the scheduler does not
/// hold, so unload answers `Ok(false)`/404) must NOT delete its
/// row — it carries the operator's saved pin. A stale `running`
/// row still gets deleted by the same `Ok(false)` path.
#[tokio::test]
async fn failed_row_survives_unload_ok_false_attempt() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("failed-row");
    let store = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");
    let backend = fake_backend(Some(store.clone()));
    // No live load: both ids are absent from the scheduler.
    for (id, state, pinned) in [
        ("reconciled-model", "failed", true),
        ("stale-running", "running", false),
    ] {
        store
            .upsert_slot(&strixd_store::SlotRecord {
                id: id.to_string(),
                recipe_id: "recipes/test".to_string(),
                engine: "llama-cpp".to_string(),
                state: state.to_string(),
                pinned,
                estimated_ram_bytes: 1024,
                pid: None,
                last_used_at_unix_ms: 1_700_000_100_000,
                created_at: 1_700_000_000_000,
                failure_reason: Some("daemon_restart".to_string()),
            })
            .await
            .expect("insert row");
    }

    assert!(
        !backend
            .unload_slot("reconciled-model")
            .await
            .expect("unload failed row"),
        "scheduler holds no such slot"
    );
    let row = store
        .get_slot("reconciled-model")
        .await
        .expect("get failed row")
        .expect("failed row must survive an unload attempt");
    assert_eq!(row.state, "failed");
    assert!(row.pinned, "saved pin must survive");
    assert_eq!(row.failure_reason.as_deref(), Some("daemon_restart"));

    assert!(
        !backend
            .unload_slot("stale-running")
            .await
            .expect("unload stale running")
    );
    assert_eq!(
        store.get_slot("stale-running").await.expect("get stale"),
        None,
        "stale running row is still deleted on Ok(false)"
    );
    drop(backend);
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Unpin durability (`CodeRabbit` #93 findings 12+17+18): an
/// acknowledged unpin whose store write fails must NOT be
/// reversed by a later REUSE load restoring the stale stored
/// pin. Failure is injected RECOVERABLY (a trigger rejecting
/// pinned-column updates), so the stored row stays READABLE and
/// provably still pinned while the live Slot is unpinned —
/// before reuse. Removing the identity-based reuse guard must
/// fail this test (the reuse would re-pin live + overwrite the
/// row through the now-healthy store).
#[tokio::test]
async fn acknowledged_unpin_survives_reuse_despite_store_write_failure() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("unpin-reuse");
    let store = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");
    let backend = fake_backend(Some(store.clone()));
    backend.ensure_loaded("fake-model").await.expect("load");
    assert!(backend.pin_slot("fake-model", true).await.expect("pin"));
    assert!(
        store
            .get_slot("fake-model")
            .await
            .expect("get slot")
            .expect("row present")
            .pinned
    );

    // Inject a RECOVERABLE write failure scoped to pinned flips:
    // RAISE(ABORT) on UPDATE of pinned only. Reads keep working.
    sqlx::query(
        "CREATE TRIGGER fail_pin_update BEFORE UPDATE OF pinned ON slots \
         BEGIN SELECT RAISE(ABORT, 'injected pin-write failure'); END",
    )
    .execute(store.pool())
    .await
    .expect("install pin-write trigger");

    // Unpin: acknowledged live, but the persisted write fails.
    assert!(
        backend
            .pin_slot("fake-model", false)
            .await
            .expect("unpin still acknowledged"),
        "unpin must succeed live despite store failure"
    );

    // Pre-reuse divergence proven READABLE: live unpinned,
    // stored row still pinned=true.
    assert!(
        backend.list_slots().await.iter().all(|slot| !slot.pinned),
        "live slot must be unpinned after acknowledged unpin"
    );
    assert!(
        store
            .get_slot("fake-model")
            .await
            .expect("stored row still readable")
            .expect("row present")
            .pinned,
        "stored row must still claim pinned (write was rejected)"
    );

    // Remove the injection: the reuse load's reads must now see
    // stored pinned=true — THIS is what makes the test fail if
    // the reuse pin-restore guard is removed.
    sqlx::query("DROP TRIGGER fail_pin_update")
        .execute(store.pool())
        .await
        .expect("drop pin-write trigger");

    // Reuse the SAME live Slot through a chat-style ensure.
    backend
        .ensure_loaded("fake-model")
        .await
        .expect("reuse live slot");
    let live = backend.list_slots().await;
    assert!(
        live.iter().all(|slot| !slot.pinned),
        "acknowledged unpin must not be reversed on reuse: {live:?}"
    );
    // And the persisted row must now reflect the live pin (the
    // reuse upsert wrote pinned=false), not a restored true.
    assert!(
        !store
            .get_slot("fake-model")
            .await
            .expect("get slot after reuse")
            .expect("row present")
            .pinned,
        "reuse persist must keep the live (unpinned) state"
    );
    drop(backend);
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Finding 20 regression: a create cancelled while its backend
/// registration is DELAYED (gated mock `add_route`) must settle
/// through the lifecycle task — conditional backend removal,
/// own-row delete, claim release — so a successor create with
/// different `recipe_ids` is the ONLY entry left in backend, DB,
/// and gateway memory. The stale delayed registration lands
/// after the cancel; settlement removes it by exact match, and
/// the successor (registered before settlement runs) is never
/// overwritten or deleted.
#[tokio::test]
async fn cancelled_create_with_delayed_registration_then_successor_wins() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let backend = Arc::new(MockBackend::empty().with_add_gate(gate_rx));
    let store = Store::connect_memory().await.expect("memory store");
    let state = GatewayState::with_store(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
        Some(store.clone()),
    )
    .expect("valid state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // First create: registration is gated (delayed). Drop the
    // request mid-confirm (handler cancellation).
    let first = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "race-model", "recipe_ids": ["recipes/first"] }))
        .send();
    let first = tokio::spawn(first);
    // Bounded wait until the first create claimed + persisted
    // (its row visible in the store).
    let mut claimed = false;
    for _ in 0..100 {
        if store
            .get_route("race-model")
            .await
            .expect("get route")
            .is_some()
        {
            claimed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(claimed, "first create must persist before cancellation");
    first.abort();
    let _ = first.await;

    // Open the gate: the stale registration now lands in the
    // mock backend. Settlement must remove exactly it.
    let _ = gate_tx.send(());

    // Successor create (different recipe_ids) once the alias is
    // released by settlement. Retry while 409 (claim held until
    // settlement finishes) with a bounded wait.
    let mut successor_status = 0_u16;
    for _ in 0..100 {
        let response = client
            .post(format!("{base}/api/v1/routes"))
            .json(&json!({ "alias": "race-model", "recipe_ids": ["recipes/second"] }))
            .send()
            .await
            .expect("successor create");
        successor_status = response.status().as_u16();
        if successor_status == 201 {
            break;
        }
        assert_eq!(
            successor_status, 409,
            "only 409 (claim held) or 201 expected"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        successor_status, 201,
        "successor create must eventually succeed"
    );

    // Bounded settle wait: lifecycle registration of the
    // successor enqueues via the (ungated now) mock; poll the
    // backend registry until the successor is the sole entry.
    let mut settled = false;
    for _ in 0..100 {
        let registered = backend.registered_routes();
        if registered.len() == 1
            && registered
                .get("race-model")
                .is_some_and(|route| route.recipe_ids == ["recipes/second"])
        {
            settled = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        settled,
        "backend must hold successor only, got: {:?}",
        backend.registered_routes()
    );

    // DB + memory also hold the successor only.
    let stored = store
        .get_route("race-model")
        .await
        .expect("get route")
        .expect("successor row present");
    assert_eq!(stored.recipe_ids_json, r#"["recipes/second"]"#);
    let (_, routes) = get_json(&client, &format!("{base}/api/v1/routes")).await;
    let aliases: Vec<&str> = routes
        .as_array()
        .expect("routes array")
        .iter()
        .map(|route| route["alias"].as_str().expect("alias"))
        .collect();
    assert_eq!(aliases, vec!["race-model"]);
    let (_, one) = get_json(&client, &format!("{base}/api/v1/routes/race-model")).await;
    assert_eq!(one["recipe_ids"], json!(["recipes/second"]));

    handle.abort();
}
