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

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use strixd_core::{
    Assignment, Engine, MemoryBudget, Recipe, RecipeCatalog, Route, TierStore, Tune,
    TuneLaunchOverrides, TuneOverrides, TuneResolver,
};
use strixd_gateway::{
    FIRST_SLOT_PORT, GatewayState, SchedulerBackend, SlotBackend, UnavailableBackend,
};
mod common;

use common::{
    ENGINE_SCRIPT, MockBackend, ScriptAdapter, SleepAdapter, fake_recipe, python_engine_command,
    script_factory,
};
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
            assignment_name: record
                .assignment_name
                .clone()
                .unwrap_or_else(|| record.alias.clone()),
            fallback_assignment_names: record
                .fallback_assignment_names_json
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
                .unwrap_or_default(),
            owns_assignments: record.owns_assignments,
            legacy_recipe_ids_json: record.legacy_recipe_ids_json.clone(),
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

/// Adapter factory returning a `RecordingAdapter` that records
/// every built launch command into `recorded` (container-image test).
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
        // shared python engine directly so the load completes
        // without a container runtime on the test host. The real
        // podman argv wrapping (`finish()`: run/--entrypoint/
        // image) is covered by strixd-runtime's adapter tests.
        let mut command = ScriptAdapter {
            engine: self.engine,
        }
        .build_command(req)?;
        command.container_name = Some(req.slot_name.clone());
        self.recorded
            .lock()
            .expect("recorded lock")
            .push(command.clone());
        Ok(command)
    }
}

/// Occupies `port` for the allocator probe test: a bare
/// listener that never accepts (a surviving `Engine` from a
/// previous daemon). Kept distinct from the self-binding fake
/// child used elsewhere.
async fn spawn_health_server_on(port: u16) -> Option<tokio::task::JoinHandle<()>> {
    // Bounded retry: a just-dropped predecessor backend's child
    // may still hold the slot port briefly while its supervisor
    // stop drains (observed flake under parallel load). If the
    // port is persistently held by an external process (e.g. a
    // live daemon on the test host/runner), treat it as already
    // occupied instead of panicking: the test premise still holds.
    const ATTEMPTS: u32 = 30;
    let mut attempt = 0;
    let listener = loop {
        attempt += 1;
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => break listener,
            Err(_) if attempt < ATTEMPTS => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(_) => return None,
        }
    };
    Some(tokio::spawn(async move {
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
    }))
}

/// Bare persistent `Assignment` for `SchedulerBackend` tests
/// (S-25): most fixtures bind one assignment per route to the
/// fixture recipe.
fn test_assignment(name: &str, recipe_id: &str) -> Assignment {
    Assignment {
        name: name.to_string(),
        recipe_id: recipe_id.to_string(),
        tune_ref: Some("test-tune".to_string()),
        execution_mode: None,
        pinned: false,
        priority: None,
        overrides: TuneOverrides::default(),
        max_inflight: None,
    }
}

fn test_tune() -> Tune {
    Tune {
        schema: strixd_core::TUNE_SCHEMA.to_string(),
        id: "test-tune".to_string(),
        name: "Test Tune".to_string(),
        engine: None,
        context_length: 32_768,
        launch: strixd_core::TuneLaunch::default(),
        vision: false,
        speculation: false,
        speculation_mode: None,
        kv_cache_quant: None,
        enable_thinking: false,
    }
}

fn test_resolver() -> TuneResolver {
    TuneResolver::from_tunes(vec![test_tune()])
}

/// Assignments map binding every route's `assignment_name` to
/// `recipe_id` (the helpers' single fixture recipe).
fn assignments_for_routes(routes: &[Route], recipe_id: &str) -> HashMap<String, Assignment> {
    routes
        .iter()
        .map(|route| {
            (
                route.assignment_name.clone(),
                test_assignment(&route.assignment_name, recipe_id),
            )
        })
        .collect()
}

fn fake_backend(store: Option<Store>) -> SchedulerBackend {
    fake_backend_with(
        vec![Route {
            alias: "fake-model".to_string(),
            assignment_name: "fake-model".to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        }],
        4 * 1024 * 1024 * 1024,
        store,
    )
}

fn fake_backend_with(routes: Vec<Route>, max_bytes: u64, store: Option<Store>) -> SchedulerBackend {
    fake_backend_with_resolver(routes, max_bytes, store, test_resolver())
}

fn fake_backend_with_resolver(
    routes: Vec<Route>,
    max_bytes: u64,
    store: Option<Store>,
    resolver: TuneResolver,
) -> SchedulerBackend {
    let recipe = fake_recipe();
    let mut recipes = HashMap::new();
    recipes.insert(recipe.id.clone(), recipe);
    let mut model_paths = HashMap::new();
    model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
    let assignments = assignments_for_routes(&routes, "recipes/test");
    SchedulerBackend::with_mode_and_store_and_host_memory_and_assignments_and_resolver(
        MemoryBudget {
            max_bytes,
            reserve_bytes: 0,
        },
        script_factory(),
        routes,
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Native,
        None,
        strixd_core::Channel::Nightly,
        store,
        None,
        assignments,
        resolver,
        std::time::Duration::ZERO,
        std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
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
    let assignments = assignments_for_routes(&routes, "recipes/test");
    SchedulerBackend::with_tune_resolver(
        MemoryBudget {
            max_bytes,
            reserve_bytes: 0,
        },
        script_factory(),
        routes,
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Native,
        None,
        strixd_core::Channel::Nightly,
        store,
        None,
        watchdog_interval,
        strixd_core::budget::HEALTH_TIMEOUT,
        strixd_core::budget::HEALTH_INTERVAL,
        assignments,
        test_resolver(),
        std::time::Duration::ZERO,
        std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
        Vec::new(),
        Vec::new(),
        strixd_core::host_guard::HostGuardPolicy::default(),
        None,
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
        dist.join("catalog-v2.json"),
        r#"{
  "recipes": [
    {
      "artifacts": [
        {"kind": "weights", "source": "hf://example/fixture.gguf", "tier": "model_dir"}
      ],
      "engine": "llama-cpp",
      "id": "recipes/fixture-chat",
      "memory": {"estimated_ram_gib": 1.0, "min_host_ram_gib": 32},
      "name": "Fixture Chat Recipe",
      "schema": "strixd.recipe.v2"
    }
  ],
  "schema": "strixd.catalog.v2",
  "tunes": [
    {
      "context_length": 32768,
      "id": "test-tune",
      "launch": {"extra_args": [], "sentinel": false},
      "name": "Fixture Chat Tune",
      "schema": "strixd.tune.v1"
    }
  ]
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
        assignment_name: "fixture-model".to_string(),
        fallback_assignment_names: Vec::new(),
        owns_assignments: false,
        legacy_recipe_ids_json: None,
    };
    let mut assignments = HashMap::new();
    assignments.insert(
        route.assignment_name.clone(),
        test_assignment(&route.assignment_name, &recipe.id),
    );
    let backend = Arc::new(
        SchedulerBackend::with_mode_and_store_and_host_memory_and_assignments_and_resolver(
            MemoryBudget {
                max_bytes: 4 * 1024 * 1024 * 1024,
                reserve_bytes: 0,
            },
            script_factory(),
            vec![route.clone()],
            recipes,
            model_paths,
            strixd_core::ExecutionMode::Native,
            None,
            strixd_core::Channel::Nightly,
            Some(store),
            None,
            assignments,
            catalog.tune_resolver(),
            std::time::Duration::ZERO,
            std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
        ),
    );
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
                assignment_name: "model-a".to_string(),
                fallback_assignment_names: Vec::new(),
                owns_assignments: false,
                legacy_recipe_ids_json: None,
            },
            Route {
                alias: "model-b".to_string(),
                assignment_name: "model-b".to_string(),
                fallback_assignment_names: Vec::new(),
                owns_assignments: false,
                legacy_recipe_ids_json: None,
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
    // If an external process already owns the first slot port, that
    // is an equally valid occupied-port premise; only our own
    // occupant (when bound) needs abort cleanup.
    let occupant = spawn_health_server_on(FIRST_SLOT_PORT).await;
    let backend = fake_backend(None);
    let target = backend
        .ensure_loaded("fake-model")
        .await
        .expect("load with 19000 occupied");
    // The allocator must skip the occupied first port. It may
    // land beyond FIRST+1 when a sibling lane test's detached
    // starter orphan still holds the next port(s) — the skip,
    // not the exact landing port, is the invariant here.
    let allocated_port: u16 = target
        .base_url
        .rsplit(':')
        .next()
        .and_then(|port| port.parse().ok())
        .expect("numeric allocated port");
    assert!(
        allocated_port > FIRST_SLOT_PORT,
        "allocator must skip the occupied first slot port, got {}",
        target.base_url
    );
    drop(backend);
    if let Some(occupant) = occupant {
        occupant.abort();
    }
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
    let mut assignments = HashMap::new();
    assignments.insert(
        "container-model".to_string(),
        test_assignment("container-model", "recipes/test"),
    );
    let backend =
        SchedulerBackend::with_mode_and_store_and_host_memory_and_assignments_and_resolver(
            MemoryBudget {
                max_bytes: 4 * 1024 * 1024 * 1024,
                reserve_bytes: 0,
            },
            recording_factory(Arc::clone(&recorded)),
            vec![Route {
                alias: "container-model".to_string(),
                assignment_name: "container-model".to_string(),
                fallback_assignment_names: Vec::new(),
                owns_assignments: false,
                legacy_recipe_ids_json: None,
            }],
            recipes,
            model_paths,
            strixd_core::ExecutionMode::Container,
            Some("example.test/runner:1".to_string()),
            strixd_core::Channel::Nightly,
            None,
            None,
            assignments,
            test_resolver(),
            std::time::Duration::ZERO,
            std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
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
        vec![assignment_route("fake-model", "fake-model")],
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
            assignment_name: "fake-model".to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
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
            assignment_name: "fake-model".to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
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
    let mut assignments = HashMap::new();
    assignments.insert(
        "big-model".to_string(),
        test_assignment("big-model", "recipes/test"),
    );
    let backend =
        SchedulerBackend::with_mode_and_store_and_host_memory_and_assignments_and_resolver(
            MemoryBudget {
                max_bytes: 100 * gib,
                reserve_bytes: 0,
            },
            recording_factory(Arc::clone(&recorded)),
            vec![Route {
                alias: "big-model".to_string(),
                assignment_name: "big-model".to_string(),
                fallback_assignment_names: Vec::new(),
                owns_assignments: false,
                legacy_recipe_ids_json: None,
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
                ..strixd_sysfs::HostMemory::default()
            }),
            assignments,
            test_resolver(),
            std::time::Duration::ZERO,
            std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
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
        ScriptAdapter {
            engine: self.engine,
        }
        .build_command(req)
    }
}

async fn wait_restored_row_pid(backend: &SchedulerBackend, store: &Store) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let live = backend
            .list_slots()
            .await
            .into_iter()
            .find(|slot| slot.id == "model-a" && slot.state == strixd_core::SlotState::Running);
        if let Some(live) = live {
            let stored = store
                .get_slot("model-a")
                .await
                .expect("get restored a row")
                .expect("restored row present");
            if stored.pid == live.pid {
                return;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "restored slot row never refreshed with the new Running PID"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

/// Failed-load transactional restore (MB-06, correcting `MBufo`'s
/// evict-before-load defect): the scheduler evicts A to make room for B,
/// then B's spawn fails — A is respawned and its persisted row survives,
/// while the failed B never persists a row and the original error
/// propagates unchanged.
#[tokio::test]
async fn failed_load_restores_evicted_slot_row() {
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
    let mut assignments = HashMap::new();
    assignments.insert(
        "model-a".to_string(),
        test_assignment("model-a", "recipes/test"),
    );
    assignments.insert(
        "model-b".to_string(),
        test_assignment("model-b", "recipes/broken"),
    );
    let backend =
        SchedulerBackend::with_mode_and_store_and_host_memory_and_assignments_and_resolver(
            MemoryBudget {
                // Fits one 1.0 GiB recipe, never two: B evicts A.
                max_bytes: 3 * 1024 * 1024 * 1024 / 2,
                reserve_bytes: 0,
            },
            Arc::new(|engine| Box::new(FlakyAdapter { engine }) as Box<dyn EngineAdapter>),
            vec![
                Route {
                    alias: "model-a".to_string(),
                    assignment_name: "model-a".to_string(),
                    fallback_assignment_names: Vec::new(),
                    owns_assignments: false,
                    legacy_recipe_ids_json: None,
                },
                Route {
                    alias: "model-b".to_string(),
                    assignment_name: "model-b".to_string(),
                    fallback_assignment_names: Vec::new(),
                    owns_assignments: false,
                    legacy_recipe_ids_json: None,
                },
            ],
            recipes,
            model_paths,
            strixd_core::ExecutionMode::Native,
            None,
            strixd_core::Channel::Nightly,
            Some(store.clone()),
            None,
            assignments,
            test_resolver(),
            std::time::Duration::ZERO,
            std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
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
    // …but A was transactionally restored, so its persisted row remains.
    let restored = store
        .get_slot("model-a")
        .await
        .expect("get a after failed b");
    assert!(
        restored.is_some(),
        "evicted victim model-a must be restored and keep its row"
    );
    assert!(
        backend
            .list_slots()
            .await
            .iter()
            .any(|slot| slot.id == "model-a"),
        "restored victim must be present in the scheduler"
    );
    wait_restored_row_pid(&backend, &store).await;
    assert_eq!(
        store.get_slot("model-b").await.expect("get b"),
        None,
        "failed load must not persist its own row"
    );
    drop(backend);
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// In-use unload guard (MB-06): the scheduler worker refuses to
/// unload a Slot with in-flight requests as one serialized command,
/// so a request cannot start between the HTTP precheck and unload.
#[tokio::test]
async fn unload_refuses_busy_slot_atomically_in_scheduler_worker() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let backend = fake_backend(None);
    backend
        .ensure_loaded("fake-model")
        .await
        .expect("load fake-model");
    let slot_id = backend
        .mark_in_use_slot("fake-model")
        .await
        .expect("slot id");
    let error = backend
        .unload_slot(&slot_id)
        .await
        .expect_err("busy slot unload must be refused");
    assert!(
        matches!(
            &error,
            strixd_gateway::GatewayError::SlotInUse { in_use: 1, .. }
        ),
        "expected SlotInUse with in_use=1, got {error:?}"
    );
    assert!(
        backend
            .list_slots()
            .await
            .iter()
            .any(|slot| slot.id == "fake-model"),
        "busy slot must stay loaded"
    );
    backend.unmark_in_use_slot(&slot_id).await;
    assert!(
        backend
            .unload_slot("fake-model")
            .await
            .expect("unload after drain")
    );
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
                .is_some_and(|route| route.assignment_name == "race-model")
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
    assert_eq!(one["assignment_name"], json!("race-model"));
    assert_eq!(one["recipe_id"], json!("recipes/second"));

    handle.abort();
}

// ---------------------------------------------------------------------------
// S-29 command-lane tests: a gated-health load of A must not block
// commands for other Slots. The fake engine answers `/health` (and
// `/v1/models`) only once its per-slot gate file exists; the
// adapter derives the gate path from the sanitized slot name.
// ---------------------------------------------------------------------------

/// Adapter whose engine stays unhealthy until `<slot>.gate`
/// appears in `gate_dir`; factory constructions are counted.
struct GatedAdapter {
    engine: Engine,
    gate_dir: PathBuf,
}

impl EngineAdapter for GatedAdapter {
    fn engine(&self) -> Engine {
        self.engine
    }

    fn binary_name(&self) -> &'static str {
        "python3"
    }

    fn health_url(&self, host: &str, port: u16) -> String {
        format!("http://{host}:{port}/health")
    }

    fn readiness_probe_kind(&self) -> ReadinessProbeKind {
        ReadinessProbeKind::ModelsNonEmpty
    }

    fn build_command(&self, req: &LaunchRequest) -> Result<LaunchCommand, RuntimeError> {
        let gate = self.gate_dir.join(format!("{}.gate", req.slot_name));
        let pid_file = self.gate_dir.join(format!("{}.pid", req.slot_name));
        Ok(python_engine_command(
            ENGINE_SCRIPT,
            &[
                gate.to_string_lossy().into_owned(),
                pid_file.to_string_lossy().into_owned(),
            ],
            req,
        ))
    }
}

fn gated_factory(
    gate_dir: PathBuf,
    builds: Arc<std::sync::atomic::AtomicUsize>,
) -> strixd_runtime::AdapterFactory {
    use std::sync::atomic::Ordering;
    Arc::new(move |engine| {
        builds.fetch_add(1, Ordering::SeqCst);
        Box::new(GatedAdapter {
            engine,
            gate_dir: gate_dir.clone(),
        }) as Box<dyn EngineAdapter>
    })
}

/// Builds a gated-health backend (S-29 lane tests): short
/// watchdog tick, caller-chosen health window, huge budget so
/// every alias gets its own lane without eviction.
fn gated_backend(
    routes: Vec<Route>,
    store: Option<Store>,
    gate_dir: PathBuf,
    builds: Arc<std::sync::atomic::AtomicUsize>,
    health_timeout: std::time::Duration,
    health_interval: std::time::Duration,
) -> Arc<SchedulerBackend> {
    let recipe = fake_recipe();
    let mut recipes = HashMap::new();
    recipes.insert(recipe.id.clone(), recipe);
    let mut model_paths = HashMap::new();
    model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
    let assignments = assignments_for_routes(&routes, "recipes/test");
    Arc::new(SchedulerBackend::with_tune_resolver(
        MemoryBudget {
            max_bytes: 200 * 1024 * 1024 * 1024,
            reserve_bytes: 0,
        },
        gated_factory(gate_dir, builds),
        routes,
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Native,
        None,
        strixd_core::Channel::Nightly,
        store,
        None,
        std::time::Duration::from_millis(50),
        health_timeout,
        health_interval,
        assignments,
        test_resolver(),
        std::time::Duration::ZERO,
        std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
        Vec::new(),
        Vec::new(),
        strixd_core::host_guard::HostGuardPolicy::default(),
        None,
    ))
}

fn lane_routes(aliases: &[&str]) -> Vec<Route> {
    aliases
        .iter()
        .map(|alias| Route {
            alias: (*alias).to_string(),
            assignment_name: (*alias).to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        })
        .collect()
}

/// Opens one slot's health gate.
fn release_lane_gate(gate_dir: &std::path::Path, alias: &str) {
    std::fs::write(gate_dir.join(format!("{alias}.gate")), b"").expect("release lane gate");
}

/// Polls `list_slots` until `slot_id` appears (pending counts).
async fn wait_lane_listed(backend: &SchedulerBackend, slot_id: &str) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if backend
            .list_slots()
            .await
            .iter()
            .any(|slot| slot.id == slot_id)
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "slot {slot_id} never appeared in list_slots"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Polls the fake engine's pidfile (pending snapshots carry no
/// pid — supervisor snapshots emit only on transitions) and
/// returns the child pid.
async fn wait_lane_child_pid(gate_dir: &std::path::Path, alias: &str) -> u32 {
    let pid_file = gate_dir.join(format!("{alias}.pid"));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Ok(text) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
            && pid > 0
        {
            return pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "lane child pidfile never appeared for {alias}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Polls until the slot's live pid is observable (pending
/// snapshot drained) and returns it.
async fn wait_lane_pid(backend: &SchedulerBackend, slot_id: &str) -> u32 {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(pid) = backend
            .list_slots()
            .await
            .iter()
            .find(|slot| slot.id == slot_id)
            .and_then(|slot| slot.pid)
        {
            return pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "slot {slot_id} pid never became observable"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// S-29 acceptance 1+6: A's gated load in flight — B's
/// list/pin/touch and the HTTP slots list complete in <1s, the
/// watchdog tick tombstones a killed B child while A is still
/// gated, and A finalizes after its gate opens.
#[tokio::test]
async fn gated_load_does_not_block_other_slot_commands() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("lane-nonblocking");
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backend = gated_backend(
        lane_routes(&["lane-a", "lane-b"]),
        None,
        dir.clone(),
        Arc::clone(&builds),
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(25),
    );

    // Load B first (its own gate), so B commands have a live slot.
    let b_backend = Arc::clone(&backend);
    let b_load = tokio::spawn(async move { b_backend.ensure_loaded("lane-b").await });
    wait_lane_listed(&backend, "lane-b").await;
    release_lane_gate(&dir, "lane-b");
    let b_target = tokio::time::timeout(std::time::Duration::from_secs(10), b_load)
        .await
        .expect("B load must not hang")
        .expect("B load task")
        .expect("B load must succeed");
    assert!(b_target.base_url.starts_with("http://127.0.0.1:"));

    // Gateway HTTP surface over the same backend.
    let backend_clone = Arc::clone(&backend);
    let dyn_backend: Arc<dyn SlotBackend> = backend_clone;
    let state = GatewayState::with_store(
        lane_routes(&["lane-a", "lane-b"]),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        dyn_backend,
        None,
    )
    .expect("valid gateway state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Start A's gated load; wait until its pending reservation is
    // visible, then prove B + HTTP lanes stay responsive.
    let a_backend = Arc::clone(&backend);
    let a_load = tokio::spawn(async move { a_backend.ensure_loaded("lane-a").await });
    wait_lane_listed(&backend, "lane-a").await;

    let started = tokio::time::Instant::now();
    let slots = backend.list_slots().await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "list_slots blocked behind gated load: {:?}",
        started.elapsed()
    );
    assert!(slots.iter().any(|slot| slot.id == "lane-a"));

    let started = tokio::time::Instant::now();
    assert!(backend.pin_slot("lane-b", true).await.expect("pin B"));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "pin blocked behind gated load: {:?}",
        started.elapsed()
    );

    let started = tokio::time::Instant::now();
    backend.touch("lane-b").await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "touch blocked behind gated load: {:?}",
        started.elapsed()
    );

    let started = tokio::time::Instant::now();
    let (status, _) = get_json(&client, &format!("{base}/api/v1/slots")).await;
    assert_eq!(status, 200);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "HTTP slots blocked behind gated load: {:?}",
        started.elapsed()
    );

    // Tick during gated load (improved S-05 behavior): kill B's
    // child; the 50ms tick tombstones it with no further call
    // while A is still gated.
    let b_pid = wait_lane_pid(&backend, "lane-b").await;
    let _ = tokio::process::Command::new("kill")
        .args(["-KILL", &b_pid.to_string()])
        .status()
        .await
        .expect("kill B child");
    let tombstones = poll_tombstones(&backend).await;
    assert!(
        tombstones.iter().any(|t| t.slot_id == "lane-b"),
        "tick must tombstone B during A's gated load: {tombstones:?}"
    );
    assert!(
        !a_load.is_finished(),
        "A load must still be gated when B tombstones"
    );

    // Release A: the lane completes normally.
    release_lane_gate(&dir, "lane-a");
    let a_target = tokio::time::timeout(std::time::Duration::from_secs(10), a_load)
        .await
        .expect("A load must not hang")
        .expect("A load task")
        .expect("A load must succeed after gate release");
    assert_ne!(a_target.base_url, b_target.base_url);

    handle.abort();
    drop(client);
    drop(backend);
    let _ = std::fs::remove_dir_all(&dir);
}

/// S-29 acceptance 2: cancelling A's caller (abort mid-wait)
/// leaves B unaffected and A still finalizes to Running once
/// its gate opens (detached starter survives caller cancel).
#[tokio::test]
async fn cancelled_ensure_caller_leaves_other_slots_and_finalizes() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("lane-cancel");
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backend = gated_backend(
        lane_routes(&["lane-a", "lane-b"]),
        None,
        dir.clone(),
        Arc::clone(&builds),
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(25),
    );

    let a_backend = Arc::clone(&backend);
    let a_load = tokio::spawn(async move { a_backend.ensure_loaded("lane-a").await });
    wait_lane_listed(&backend, "lane-a").await;
    a_load.abort();
    assert!(a_load.await.is_err(), "aborted caller task must cancel");

    // B loads and serves while A remains gated.
    release_lane_gate(&dir, "lane-b");
    let started = tokio::time::Instant::now();
    backend
        .ensure_loaded("lane-b")
        .await
        .expect("B load must succeed while cancelled A starter runs");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "B load slowed by cancelled A starter: {:?}",
        started.elapsed()
    );

    // A finalizes detached once released.
    release_lane_gate(&dir, "lane-a");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let running = backend
            .list_slots()
            .await
            .iter()
            .any(|slot| slot.id == "lane-a" && slot.state == strixd_core::SlotState::Running);
        if running {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "cancelled A load never finalized to Running"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    drop(backend);
    let _ = std::fs::remove_dir_all(&dir);
}

/// S-29 acceptance 3: 70 concurrent gated Ensures (distinct
/// aliases) complete deadlock-free after release, with the
/// worker responsive mid-storm.
#[tokio::test]
async fn seventy_concurrent_ensures_complete_without_deadlock() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("lane-storm");
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let aliases: Vec<String> = (0..70).map(|index| format!("storm-{index}")).collect();
    let alias_refs: Vec<&str> = aliases.iter().map(String::as_str).collect();
    let backend = gated_backend(
        lane_routes(&alias_refs),
        None,
        dir.clone(),
        Arc::clone(&builds),
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(25),
    );

    let started = tokio::time::Instant::now();
    let mut tasks = Vec::new();
    for alias in &aliases {
        let task_backend = Arc::clone(&backend);
        let alias = alias.clone();
        tasks.push(tokio::spawn(async move {
            task_backend.ensure_loaded(&alias).await
        }));
    }

    // Mid-storm responsiveness: every starter registered (two
    // factory builds per load), then a list completes in <1s
    // while all 70 health waits are still gated.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    while builds.load(std::sync::atomic::Ordering::SeqCst) < 140 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "storm starters never all registered (builds={})",
            builds.load(std::sync::atomic::Ordering::SeqCst)
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let list_started = tokio::time::Instant::now();
    let slots = backend.list_slots().await;
    assert!(
        list_started.elapsed() < std::time::Duration::from_secs(1),
        "list blocked mid-storm: {:?}",
        list_started.elapsed()
    );
    assert_eq!(slots.len(), 70, "all storm slots must be listed");

    for alias in &aliases {
        release_lane_gate(&dir, alias);
    }

    let mut targets = Vec::new();
    for task in tasks {
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), task)
            .await
            .expect("storm ensure hung")
            .expect("storm task")
            .expect("storm ensure must succeed after release");
        targets.push(result.base_url);
    }
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "storm exceeded bounded time: {:?}",
        started.elapsed()
    );
    targets.sort();
    targets.dedup();
    assert_eq!(targets.len(), 70, "every storm slot needs a distinct port");

    drop(backend);
    let _ = std::fs::remove_dir_all(&dir);
}

/// S-29 acceptance 4: a health-timeout failure resolves the
/// SAME error to the original caller and a pending joiner, the
/// breaker is fed exactly once (factory builds stay at the
/// single attempt's two, and the next refusal carries the
/// first-failure base backoff, not the doubled one). Uses the
/// short injected health window ("fast lane").
#[tokio::test]
async fn pending_failure_resolves_original_and_joiner_once() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("lane-joiner-fail");
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backend = gated_backend(
        lane_routes(&["lane-a"]),
        None,
        dir.clone(),
        Arc::clone(&builds),
        std::time::Duration::from_millis(600),
        std::time::Duration::from_millis(25),
    );

    let a_backend = Arc::clone(&backend);
    let original = tokio::spawn(async move { a_backend.ensure_loaded("lane-a").await });
    // Wait for the single attempt's two builds (begin + starter).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while builds.load(std::sync::atomic::Ordering::SeqCst) < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "starter never built its adapter"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Joiner attaches to the same pending completion.
    let j_backend = Arc::clone(&backend);
    let joiner = tokio::spawn(async move { j_backend.ensure_loaded("lane-a").await });

    let original_result = tokio::time::timeout(std::time::Duration::from_secs(10), original)
        .await
        .expect("original ensure hung")
        .expect("original task");
    let joiner_result = tokio::time::timeout(std::time::Duration::from_secs(10), joiner)
        .await
        .expect("joiner ensure hung")
        .expect("joiner task");

    let original_error = original_result.expect_err("gated health must time out");
    let joiner_error = joiner_result.expect_err("joiner must get the same failure");
    assert!(
        original_error.to_string().contains("timed out"),
        "original must carry the starter health-timeout error: {original_error}"
    );
    assert_eq!(
        joiner_error.to_string(),
        original_error.to_string(),
        "joiner must resolve the identical error"
    );
    assert_eq!(
        builds.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "joiner must not build/spawn a second attempt"
    );

    // Breaker fed once: the immediate retry is refused with the
    // first-failure backoff (~30s), not the doubled ~60s.
    let retry_error = backend
        .ensure_loaded("lane-a")
        .await
        .expect_err("breaker must refuse the immediate retry");
    match retry_error {
        strixd_gateway::GatewayError::CrashLooping {
            retry_after_secs, ..
        } => {
            assert!(
                (20..=35).contains(&retry_after_secs),
                "breaker must be fed once (base backoff), got retry_after={retry_after_secs}"
            );
        }
        other => panic!("retry must be a crash-loop refusal, got {other:?}"),
    }
    assert_eq!(
        builds.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "breaker refusal must build nothing"
    );
    assert_eq!(backend.list_slots().await.len(), 0);

    drop(backend);
    let _ = std::fs::remove_dir_all(&dir);
}

/// S-29 acceptance 5: shutdown with an in-flight gated load —
/// the caller is cancelled, then backend drop drains within
/// budget (short health window settles the starter), acks, and
/// leaves no orphan child pid alive.
#[tokio::test]
async fn shutdown_with_inflight_gated_load_leaves_no_orphan() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("lane-shutdown");
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backend = gated_backend(
        lane_routes(&["lane-a"]),
        None,
        dir.clone(),
        Arc::clone(&builds),
        std::time::Duration::from_secs(5),
        std::time::Duration::from_millis(25),
    );

    let a_backend = Arc::clone(&backend);
    let load = tokio::spawn(async move { a_backend.ensure_loaded("lane-a").await });
    let pid = wait_lane_child_pid(&dir, "lane-a").await;

    // Cancel the caller so its Arc clone cannot hold the backend
    // (and thus the Drop shutdown) hostage; the starter settles
    // detached on its short health window during the drain.
    load.abort();
    assert!(load.await.is_err(), "aborted caller task must cancel");

    let started = tokio::time::Instant::now();
    drop(backend);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(15),
        "shutdown drain exceeded its test budget: {:?}",
        started.elapsed()
    );

    // No orphan: the gated child pid must be gone (kill -0 fails).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let status = tokio::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .await
            .expect("kill -0 probe");
        if !status.success() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "orphan child pid {pid} still alive after shutdown"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// #239 regression: a pending starter with a long health budget
/// (300s) must be cancelled and its child killed promptly on
/// backend shutdown (not waits for drain deadline or detaches).
#[tokio::test]
async fn shutdown_cancels_long_pending_load_and_kills_child() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("lane-shutdown-cancel");
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backend = gated_backend(
        lane_routes(&["lane-cancel"]),
        None,
        dir.clone(),
        Arc::clone(&builds),
        std::time::Duration::from_secs(300),
        std::time::Duration::from_millis(100),
    );

    let a_backend = Arc::clone(&backend);
    let load = tokio::spawn(async move { a_backend.ensure_loaded("lane-cancel").await });
    let pid = wait_lane_child_pid(&dir, "lane-cancel").await;
    load.abort();
    assert!(load.await.is_err(), "aborted caller task must cancel");

    let started = tokio::time::Instant::now();
    drop(backend);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "shutdown with long pending load must cancel promptly: {:?}",
        started.elapsed()
    );
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let status = tokio::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .await
            .expect("kill -0 probe");
        if !status.success() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "pending-load child pid {pid} still alive after shutdown"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// S-29 acceptance 6 (sink + idempotence): the S-01 persisted
/// row lands when the lane completes, and a second Ensure for
/// the now-Running alias returns the same target without a
/// second spawn.
#[tokio::test]
async fn lane_completion_persists_row_and_ensure_is_idempotent() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("lane-persist");
    let store = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backend = gated_backend(
        lane_routes(&["lane-a"]),
        Some(store.clone()),
        dir.clone(),
        Arc::clone(&builds),
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(25),
    );

    let a_backend = Arc::clone(&backend);
    let load = tokio::spawn(async move { a_backend.ensure_loaded("lane-a").await });
    wait_lane_listed(&backend, "lane-a").await;
    release_lane_gate(&dir, "lane-a");
    let target = tokio::time::timeout(std::time::Duration::from_secs(10), load)
        .await
        .expect("lane load hung")
        .expect("lane load task")
        .expect("lane load must succeed");

    let record = store
        .get_slot("lane-a")
        .await
        .expect("get persisted slot")
        .expect("lane completion must persist a row");
    assert_eq!(record.state, "running");

    let again = backend
        .ensure_loaded("lane-a")
        .await
        .expect("idempotent re-ensure");
    assert_eq!(
        again, target,
        "re-ensure of a Running slot returns same target"
    );

    drop(backend);
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// S-25 Assignment object tests: boot backfill, recipe swap behind
// a stable alias/assignment name, two-aliases-one-Assignment slot
// sharing, assignment pin mirroring, and `/v1/models` identity.

/// Backend over the two fixture recipes (`recipes/test`,
/// `recipes/other`) for swap tests: assignments come from the
/// caller's map (the boot-loaded snapshot shape).
fn two_recipe_backend(
    routes: Vec<Route>,
    assignments: HashMap<String, Assignment>,
    factory: strixd_runtime::AdapterFactory,
) -> SchedulerBackend {
    let mut recipes = HashMap::new();
    recipes.insert("recipes/test".to_string(), fake_recipe());
    let mut other = fake_recipe();
    other.id = "recipes/other".to_string();
    recipes.insert(other.id.clone(), other);
    let mut model_paths = HashMap::new();
    model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
    model_paths.insert("recipes/other".to_string(), PathBuf::from("other.gguf"));
    SchedulerBackend::with_mode_and_store_and_host_memory_and_assignments_and_resolver(
        MemoryBudget {
            max_bytes: 4 * 1024 * 1024 * 1024,
            reserve_bytes: 0,
        },
        factory,
        routes,
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Native,
        None,
        strixd_core::Channel::Nightly,
        None,
        None,
        assignments,
        test_resolver(),
        std::time::Duration::ZERO,
        std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
    )
}

fn assignment_route(alias: &str, assignment_name: &str) -> Route {
    Route {
        alias: alias.to_string(),
        assignment_name: assignment_name.to_string(),
        fallback_assignment_names: Vec::new(),
        owns_assignments: false,
        legacy_recipe_ids_json: None,
    }
}

async fn post_chat_status(client: &reqwest::Client, base: &str, model: &str) -> u16 {
    client
        .post(format!("{base}/v1/chat/completions"))
        .json(&json!({
            "model": model,
            "messages": [{ "role": "user", "content": "hello" }],
        }))
        .send()
        .await
        .expect("chat completion request")
        .status()
        .as_u16()
}

#[tokio::test]
async fn backfill_rewires_legacy_rows_and_is_idempotent() {
    let store = Store::connect_memory().await.expect("memory store");
    // Persisted pin under the assignment-derived slot id seeds
    // the backfilled Assignment's pinned intent.
    store
        .insert_slot(&strixd_store::SlotRecord {
            id: "legacy-model".to_string(),
            recipe_id: "recipes/test".to_string(),
            engine: "llama-cpp".to_string(),
            state: "running".to_string(),
            pinned: true,
            estimated_ram_bytes: 1024,
            pid: None,
            last_used_at_unix_ms: 1_700_000_000_000,
            created_at: 1_700_000_000_000,
            failure_reason: None,
        })
        .await
        .expect("seed slot row");
    store
        .insert_route(&strixd_store::RouteRecord {
            alias: "legacy-model".to_string(),
            recipe_ids_json: r#"["recipes/test","recipes/tail"]"#.to_string(),
            assignment_name: None,
            fallback_assignment_names_json: None,
            owns_assignments: false,
            legacy_recipe_ids_json: None,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
        })
        .await
        .expect("seed legacy route");
    store
        .insert_route(&strixd_store::RouteRecord {
            alias: "broken-model".to_string(),
            recipe_ids_json: "[]".to_string(),
            assignment_name: None,
            fallback_assignment_names_json: None,
            owns_assignments: false,
            legacy_recipe_ids_json: None,
            created_at: 1_700_000_000_001,
            updated_at: 1_700_000_000_001,
        })
        .await
        .expect("seed broken route");

    let outcome = strixd_gateway::backfill_assignments(&store)
        .await
        .expect("backfill");
    assert_eq!(outcome.assignments_upserted, 1);
    assert_eq!(outcome.routes_updated, 1);
    assert_eq!(outcome.skipped, 1, "empty-list row skipped and counted");

    let assignment = store
        .get_assignment("legacy-model")
        .await
        .expect("get assignment")
        .expect("backfilled assignment");
    assert_eq!(assignment.recipe_id, "recipes/test");
    assert!(assignment.pinned, "pin seeded from persisted slot row");

    let route = store
        .get_route("legacy-model")
        .await
        .expect("get route")
        .expect("route row");
    assert_eq!(route.assignment_name.as_deref(), Some("legacy-model"));
    assert_eq!(
        route.legacy_recipe_ids_json.as_deref(),
        Some(r#"["recipes/tail"]"#)
    );
    let broken = store
        .get_route("broken-model")
        .await
        .expect("get broken route")
        .expect("broken row kept");
    assert_eq!(
        broken.assignment_name, None,
        "broken row stays unresolvable"
    );

    // Idempotent: a second pass rewires nothing (the broken row
    // is still skipped and counted).
    let second = strixd_gateway::backfill_assignments(&store)
        .await
        .expect("second backfill");
    assert_eq!(second.assignments_upserted, 0);
    assert_eq!(second.routes_updated, 0);
    assert_eq!(second.skipped, 1);
}

#[tokio::test]
async fn validate_assignment_binding_defaults_derived_tune_and_refuses_unbound() {
    let derived = Tune {
        id: "recipes-test".to_string(),
        ..test_tune()
    };
    let backend = fake_backend_with_resolver(
        Vec::new(),
        4 * 1024 * 1024 * 1024,
        None,
        TuneResolver::from_tunes(vec![derived, test_tune()]),
    );
    let mut unbound = test_assignment("shared", "recipes/test");
    unbound.tune_ref = None;
    let validated = backend
        .validate_assignment(unbound.clone())
        .await
        .expect("derived tune defaults the binding");
    assert_eq!(validated.tune_ref.as_deref(), Some("recipes-test"));
    let explicit = test_assignment("shared", "recipes/test");
    let validated = backend
        .validate_assignment(explicit.clone())
        .await
        .expect("explicit tune_ref validates");
    assert_eq!(validated.tune_ref.as_deref(), Some("test-tune"));
    // A slim recipe with no derived tune and no explicit tune_ref is
    // refused before registration.
    let no_derived = fake_backend_with_resolver(
        Vec::new(),
        4 * 1024 * 1024 * 1024,
        None,
        TuneResolver::default(),
    );
    let err = no_derived
        .validate_assignment(unbound)
        .await
        .expect_err("unbound slim recipe must be refused");
    assert!(err.to_string().contains("tune_ref"), "got {err}");
}

#[tokio::test]
async fn bind_unbound_assignments_migrates_to_derived_tune() {
    // S-26 slim-break migration: an existing Assignment with no
    // tune_ref binds to the recipe's derived catalog tune and
    // persists the update; a second pass is a no-op.
    let store = Store::connect_memory().await.expect("memory store");
    let mut unbound = test_assignment("legacy-chat", "recipes/test");
    unbound.tune_ref = None;
    let mut seed = strixd_gateway::assignment_record_from_core(&unbound, 1_700_000_000_000);
    seed.overrides_json = Some("{not-valid-json".to_string());
    store
        .upsert_assignment(&seed)
        .await
        .expect("seed unbound assignment");
    let mut assignments = HashMap::from([(unbound.name.clone(), unbound)]);
    let recipes = HashMap::from([("recipes/test".to_string(), fake_recipe())]);
    let resolver = TuneResolver::from_tunes(vec![Tune {
        id: "recipes-test".to_string(),
        ..test_tune()
    }]);
    let bound = strixd_gateway::bind_unbound_assignments(
        &mut assignments,
        &recipes,
        &resolver,
        Some(&store),
    )
    .await;
    assert_eq!(bound, 1);
    assert_eq!(
        assignments["legacy-chat"].tune_ref.as_deref(),
        Some("recipes-test")
    );
    let stored = store
        .get_assignment("legacy-chat")
        .await
        .expect("get assignment")
        .expect("persisted assignment");
    assert_eq!(stored.tune_ref.as_deref(), Some("recipes-test"));
    assert_eq!(
        stored.overrides_json.as_deref(),
        Some("{not-valid-json"),
        "boot migration must not clobber an operator-edited overrides_json"
    );
    let again = strixd_gateway::bind_unbound_assignments(
        &mut assignments,
        &recipes,
        &resolver,
        Some(&store),
    )
    .await;
    assert_eq!(again, 0, "already-bound assignment is untouched");
}

#[test]
fn assignment_record_round_trips_sparse_overrides() {
    // S-27: sparse Tune overrides persist through overrides_json;
    // an empty override set writes NULL.
    let mut assignment = test_assignment("tuned", "recipes/test");
    assignment.overrides.context_length = Some(4096);
    assignment.overrides.launch = Some(TuneLaunchOverrides {
        extra_args: Some(vec!["--flash-attn".to_string()]),
        sentinel: Some(true),
    });
    assignment.overrides.enable_thinking = Some(true);
    let record = strixd_gateway::assignment_record_from_core(&assignment, 1_700_000_000_000);
    let raw = record
        .overrides_json
        .as_deref()
        .expect("non-empty overrides serialize");
    assert!(raw.contains("\"context_length\":4096"), "got {raw}");
    assert!(raw.contains("\"enable_thinking\":true"), "got {raw}");
    let restored = strixd_gateway::assignment_from_record(&record).expect("valid record decodes");
    assert_eq!(restored, assignment);

    let plain = test_assignment("plain", "recipes/test");
    assert_eq!(
        strixd_gateway::assignment_record_from_core(&plain, 1).overrides_json,
        None,
        "empty overrides must persist as NULL"
    );

    // S-63: corrupt/unknown override JSON is refused with a reason
    // (the loader quarantines the entry) instead of silently
    // defaulting to empty overrides.
    let mut corrupt = record.clone();
    corrupt.overrides_json = Some(r#"{"bogus":1}"#.to_string());
    let err = strixd_gateway::assignment_from_record(&corrupt)
        .expect_err("unknown override key is refused");
    assert!(err.contains("overrides_json"), "got {err}");
    corrupt.overrides_json = Some("{not-json".to_string());
    let err = strixd_gateway::assignment_from_record(&corrupt)
        .expect_err("unparseable overrides JSON is refused");
    assert!(err.contains("overrides_json"), "got {err}");
}

#[tokio::test]
async fn assignment_recipe_swap_leaves_alias_and_model_untouched() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    store
        .upsert_assignment(&strixd_gateway::assignment_record_from_core(
            &test_assignment("shared", "recipes/test"),
            1_700_000_000_000,
        ))
        .await
        .expect("seed assignment");
    let routes = vec![assignment_route("stable-alias", "shared")];
    let assignments_from_store = |records: Vec<strixd_store::AssignmentRecord>| {
        records
            .iter()
            .map(|record| {
                let assignment = strixd_gateway::assignment_from_record(record)
                    .expect("seeded assignment record decodes");
                (assignment.name.clone(), assignment)
            })
            .collect::<HashMap<_, _>>()
    };

    // Before swap: alias resolves to recipes/test (simulated boot
    // snapshot from the store).
    let backend = Arc::new(two_recipe_backend(
        routes.clone(),
        assignments_from_store(store.list_assignments().await.expect("list assignments")),
        script_factory(),
    ));
    let state = GatewayState::with_store(
        routes.clone(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
        Some(store.clone()),
    )
    .expect("valid state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    assert_eq!(post_chat_status(&client, &base, "stable-alias").await, 200);
    let slots = backend.list_slots().await;
    assert_eq!(slots.len(), 1);
    assert_eq!(
        slots[0].id, "shared",
        "slot id derives from assignment name"
    );
    assert_eq!(slots[0].recipe_id, "recipes/test");
    handle.abort();
    drop(client);
    drop(backend);

    // Swap the recipe behind the same Assignment name in the
    // store; a fresh backend (simulated restart) sees only the
    // new binding — alias and clients are untouched.
    let mut swapped = test_assignment("shared", "recipes/other");
    swapped.name = "shared".to_string();
    store
        .upsert_assignment(&strixd_gateway::assignment_record_from_core(
            &swapped,
            1_700_000_100_000,
        ))
        .await
        .expect("swap assignment recipe");
    let backend = Arc::new(two_recipe_backend(
        routes.clone(),
        assignments_from_store(store.list_assignments().await.expect("list assignments")),
        script_factory(),
    ));
    let state = GatewayState::with_store(
        routes,
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
        Some(store.clone()),
    )
    .expect("valid state after swap");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    assert_eq!(post_chat_status(&client, &base, "stable-alias").await, 200);
    assert_eq!(
        post_chat_status(&client, &base, "shared").await,
        200,
        "assignment name itself is a callable model"
    );
    let slots = backend.list_slots().await;
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].recipe_id, "recipes/other", "swapped recipe serves");
    assert_eq!(slots[0].id, "shared");
    handle.abort();
    drop(client);
    drop(backend);
}

#[tokio::test]
async fn two_aliases_one_assignment_share_one_slot() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let builds_in_factory = Arc::clone(&builds);
    let factory: strixd_runtime::AdapterFactory = Arc::new(move |engine| {
        builds_in_factory.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::new(ScriptAdapter { engine }) as Box<dyn EngineAdapter>
    });
    let backend =
        SchedulerBackend::with_mode_and_store_and_host_memory_and_assignments_and_resolver(
            MemoryBudget {
                max_bytes: 4 * 1024 * 1024 * 1024,
                reserve_bytes: 0,
            },
            factory,
            vec![
                assignment_route("alias-one", "shared"),
                assignment_route("alias-two", "shared"),
            ],
            {
                let mut recipes = HashMap::new();
                recipes.insert("recipes/test".to_string(), fake_recipe());
                recipes
            },
            {
                let mut model_paths = HashMap::new();
                model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
                model_paths
            },
            strixd_core::ExecutionMode::Native,
            None,
            strixd_core::Channel::Nightly,
            None,
            None,
            {
                let mut assignments = HashMap::new();
                assignments.insert(
                    "shared".to_string(),
                    test_assignment("shared", "recipes/test"),
                );
                assignments
            },
            test_resolver(),
            std::time::Duration::ZERO,
            std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
        );
    backend
        .ensure_loaded("alias-one")
        .await
        .expect("load via alias-one");
    let builds_after_first = builds.load(std::sync::atomic::Ordering::SeqCst);
    assert!(builds_after_first > 0, "first load must spawn");
    backend
        .ensure_loaded("alias-two")
        .await
        .expect("load via alias-two");
    backend
        .ensure_loaded("shared")
        .await
        .expect("load via assignment name");
    let slots = backend.list_slots().await;
    assert_eq!(slots.len(), 1, "one Assignment = one Slot: {slots:?}");
    assert_eq!(slots[0].id, "shared");
    assert_eq!(
        builds.load(std::sync::atomic::Ordering::SeqCst),
        builds_after_first,
        "no respawn for the second alias or the assignment name"
    );
    drop(backend);
}

#[tokio::test]
async fn assignment_pin_mirrors_onto_loaded_slot() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let store = Store::connect_memory().await.expect("memory store");
    let backend = fake_backend_with(
        vec![assignment_route("pinned-model", "pinned-model")],
        4 * 1024 * 1024 * 1024,
        Some(store.clone()),
    );
    let mut pinned = test_assignment("pinned-model", "recipes/test");
    pinned.pinned = true;
    backend
        .add_assignment(pinned)
        .await
        .expect("register pinned assignment");
    backend
        .ensure_loaded("pinned-model")
        .await
        .expect("load pinned assignment");
    let slots = backend.list_slots().await;
    assert_eq!(slots.len(), 1);
    assert!(slots[0].pinned, "assignment pin mirrored onto live slot");
    let stored = store
        .get_slot("pinned-model")
        .await
        .expect("get slot row")
        .expect("slot persisted");
    assert!(stored.pinned, "mirrored pin persisted with the slot row");
    drop(backend);
}

#[tokio::test]
async fn models_list_assignment_names_and_both_names_callable() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let backend = fake_backend_with(
        vec![
            assignment_route("alias-one", "shared"),
            assignment_route("alias-two", "shared"),
            assignment_route("alias-three", "solo"),
        ],
        4 * 1024 * 1024 * 1024,
        None,
    );
    let state = GatewayState::with_store(
        vec![
            assignment_route("alias-one", "shared"),
            assignment_route("alias-two", "shared"),
            assignment_route("alias-three", "solo"),
        ],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        Arc::new(backend),
        None,
    )
    .expect("valid state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();
    let (_, models) = get_json(&client, &format!("{base}/v1/models")).await;
    let ids: Vec<&str> = models["data"]
        .as_array()
        .expect("models array")
        .iter()
        .map(|entry| entry["id"].as_str().expect("model id"))
        .collect();
    assert_eq!(
        ids,
        vec!["shared", "solo"],
        "distinct assignment names, first-seen order"
    );
    assert_eq!(
        post_chat_status(&client, &base, "shared").await,
        200,
        "assignment name callable"
    );
    assert_eq!(
        post_chat_status(&client, &base, "alias-one").await,
        200,
        "alias compat shim callable"
    );
    handle.abort();
    drop(client);
}

// ---------------------------------------------------------------------------
// S-25 fix-round tests: operator pin writes intent back to the
// Assignment (store + worker map); per-Assignment execution_mode
// overrides the backend default per load.

/// One operator-pin direction (S-25 fix): seed assignment with
/// `initial`, load, HTTP-pin to `target`, assert the store row
/// and the post-reload live slot both carry `target`.
async fn run_pin_direction(client: &reqwest::Client, name: &str, initial: bool, target: bool) {
    let store = Store::connect_memory().await.expect("memory store");
    let mut seeded = test_assignment(name, "recipes/test");
    seeded.pinned = initial;
    store
        .upsert_assignment(&strixd_gateway::assignment_record_from_core(
            &seeded,
            1_700_000_000_000,
        ))
        .await
        .expect("seed assignment");
    let backend = Arc::new(fake_backend_with(
        vec![assignment_route(name, name)],
        4 * 1024 * 1024 * 1024,
        Some(store.clone()),
    ));
    backend
        .add_assignment(seeded)
        .await
        .expect("register assignment");
    backend.ensure_loaded(name).await.expect("load assignment");
    assert_eq!(
        backend.list_slots().await[0].pinned,
        initial,
        "precondition: slot pin = {initial}"
    );
    let state = GatewayState::with_store(
        vec![assignment_route(name, name)],
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
        Some(store.clone()),
    )
    .expect("valid state");
    let (base, handle) = spawn_gateway(state).await;
    let response = client
        .post(format!("{base}/api/v1/slots/{name}/pin"))
        .json(&json!({ "pinned": target }))
        .send()
        .await
        .expect("pin request");
    assert_eq!(response.status().as_u16(), 200);
    // Await the abort so the gateway task drops its backend Arc
    // before the reload/teardown below (and before `drop(backend)`),
    // otherwise the worker + engine child outlive the test and
    // hold the first slot port into the next serialized test.
    handle.abort();
    let _ = handle.await;
    let row = store
        .get_assignment(name)
        .await
        .expect("get assignment")
        .expect("assignment row");
    assert_eq!(row.pinned, target, "operator pin wrote back to store row");
    backend.unload_slot(name).await.expect("unload");
    backend.ensure_loaded(name).await.expect("reload");
    assert_eq!(
        backend.list_slots().await[0].pinned,
        target,
        "reload mirrors written-back intent = {target}"
    );
    drop(backend);
    store.pool().close().await;
}

#[tokio::test]
async fn operator_unpin_writes_back_assignment_intent() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let client = reqwest::Client::new();
    run_pin_direction(&client, "pinned-model", true, false).await;
}

#[tokio::test]
async fn operator_pin_writes_back_assignment_intent() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let client = reqwest::Client::new();
    run_pin_direction(&client, "plain-model", false, true).await;
}

/// Kills a loaded slot's child directly (container-test pattern):
/// supervisor stop of the python child proved host-flaky in
/// teardown (leaked listener), and these tests assert launch
/// configuration, not drain.
async fn kill_live_child(backend: &SchedulerBackend, slot_id: &str) {
    if let Some(pid) = backend
        .list_slots()
        .await
        .iter()
        .find(|slot| slot.id == slot_id)
        .and_then(|slot| slot.pid)
    {
        let _ = tokio::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .await;
    }
}

fn assert_single_launch(
    recorded: &Arc<std::sync::Mutex<Vec<LaunchCommand>>>,
    mode: strixd_core::ExecutionMode,
    image: Option<&str>,
) {
    let recorded = recorded.lock().expect("recorded launches");
    assert_eq!(recorded.len(), 1, "one launch: {recorded:?}");
    assert_eq!(
        recorded[0].mode, mode,
        "assignment mode overrides backend default"
    );
    if let Some(image) = image {
        assert_eq!(recorded[0].container_image.as_deref(), Some(image));
    }
}

#[tokio::test]
async fn per_engine_and_runner_configuration_images_reach_adapter() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut recipes = HashMap::new();
    for (id, engine) in [
        ("recipes/gufo", Engine::Gufo),
        ("recipes/llama", Engine::LlamaCpp),
        ("recipes/fallback", Engine::Libosmos),
    ] {
        let mut recipe = fake_recipe();
        recipe.id = id.to_string();
        recipe.engine = engine;
        recipes.insert(id.to_string(), recipe);
    }
    let model_paths = HashMap::from([
        ("recipes/gufo".to_string(), PathBuf::from("model.gguf")),
        ("recipes/llama".to_string(), PathBuf::from("model.gguf")),
        ("recipes/fallback".to_string(), PathBuf::from("model.gguf")),
    ]);
    let mut config_tune = test_tune();
    config_tune.id = "config-tune".to_string();
    config_tune.launch.runner_configuration = Some("rocm-gfx1151-npu".to_string());
    let resolver = TuneResolver::from_tunes(vec![test_tune(), config_tune]);
    let mut assignments = HashMap::new();
    for (alias, recipe, tune_ref) in [
        ("engine-image", "recipes/gufo", "test-tune"),
        ("config-image", "recipes/llama", "config-tune"),
        ("fallback-image", "recipes/fallback", "test-tune"),
    ] {
        let mut assignment = test_assignment(alias, recipe);
        assignment.tune_ref = Some(tune_ref.to_string());
        assignments.insert(alias.to_string(), assignment);
    }
    let container_images = BTreeMap::from([
        ("gufo".to_string(), "ghcr.io/example/gufo:1".to_string()),
        (
            "llama-cpp/rocm-gfx1151-npu".to_string(),
            "ghcr.io/example/llama-npu:1".to_string(),
        ),
    ]);
    let backend = SchedulerBackend::with_tune_resolver(
        MemoryBudget {
            max_bytes: 40 * 1024 * 1024 * 1024,
            reserve_bytes: 0,
        },
        recording_factory(Arc::clone(&recorded)),
        lane_routes(&["engine-image", "config-image", "fallback-image"]),
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Container,
        Some("ghcr.io/example/fallback:1".to_string()),
        strixd_core::Channel::Nightly,
        None,
        None,
        std::time::Duration::ZERO,
        strixd_core::budget::HEALTH_TIMEOUT,
        strixd_core::budget::HEALTH_INTERVAL,
        assignments,
        resolver,
        std::time::Duration::ZERO,
        std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
        Vec::new(),
        Vec::new(),
        strixd_core::host_guard::HostGuardPolicy::default(),
        None,
    );
    backend.set_container_images(container_images);
    for alias in ["engine-image", "config-image", "fallback-image"] {
        backend
            .ensure_loaded(alias)
            .await
            .unwrap_or_else(|error| panic!("load {alias}: {error}"));
    }
    let commands = recorded.lock().expect("recorded launches");
    let image_for = |slot: &str| {
        commands
            .iter()
            .find(|command| command.container_name.as_deref() == Some(slot))
            .and_then(|command| command.container_image.clone())
    };
    assert_eq!(
        image_for("engine-image").as_deref(),
        Some("ghcr.io/example/gufo:1")
    );
    assert_eq!(
        image_for("config-image").as_deref(),
        Some("ghcr.io/example/llama-npu:1")
    );
    assert_eq!(
        image_for("fallback-image").as_deref(),
        Some("ghcr.io/example/fallback:1")
    );
    drop(commands);
    drop(backend);
}

#[tokio::test]
async fn assignment_execution_mode_overrides_backend_default() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let build = SchedulerBackend::with_mode_and_store_and_host_memory_and_assignments_and_resolver;

    // Container assignment under a Native backend: the launch
    // goes out Container with the configured image.
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut assignment = test_assignment("mode-model", "recipes/test");
    assignment.execution_mode = Some(strixd_core::ExecutionMode::Container);
    let backend = build(
        MemoryBudget {
            max_bytes: 4 * 1024 * 1024 * 1024,
            reserve_bytes: 0,
        },
        recording_factory(Arc::clone(&recorded)),
        vec![assignment_route("mode-model", "mode-model")],
        {
            let mut recipes = HashMap::new();
            recipes.insert("recipes/test".to_string(), fake_recipe());
            recipes
        },
        {
            let mut model_paths = HashMap::new();
            model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
            model_paths
        },
        strixd_core::ExecutionMode::Native,
        Some("example.test/runner:1".to_string()),
        strixd_core::Channel::Nightly,
        None,
        None,
        {
            let mut assignments = HashMap::new();
            assignments.insert("mode-model".to_string(), assignment);
            assignments
        },
        test_resolver(),
        std::time::Duration::ZERO,
        std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
    );
    backend
        .ensure_loaded("mode-model")
        .await
        .expect("container load");
    assert_single_launch(
        &recorded,
        strixd_core::ExecutionMode::Container,
        Some("example.test/runner:1"),
    );
    kill_live_child(&backend, "mode-model").await;
    drop(backend);

    // Reverse direction: Native assignment under a Container
    // backend launches Native.
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut assignment = test_assignment("mode-model", "recipes/test");
    assignment.execution_mode = Some(strixd_core::ExecutionMode::Native);
    let backend = build(
        MemoryBudget {
            max_bytes: 4 * 1024 * 1024 * 1024,
            reserve_bytes: 0,
        },
        recording_factory(Arc::clone(&recorded)),
        vec![assignment_route("mode-model", "mode-model")],
        {
            let mut recipes = HashMap::new();
            recipes.insert("recipes/test".to_string(), fake_recipe());
            recipes
        },
        {
            let mut model_paths = HashMap::new();
            model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
            model_paths
        },
        strixd_core::ExecutionMode::Container,
        Some("example.test/runner:1".to_string()),
        strixd_core::Channel::Nightly,
        None,
        None,
        {
            let mut assignments = HashMap::new();
            assignments.insert("mode-model".to_string(), assignment);
            assignments
        },
        test_resolver(),
        std::time::Duration::ZERO,
        std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
    );
    backend
        .ensure_loaded("mode-model")
        .await
        .expect("native load");
    assert_single_launch(&recorded, strixd_core::ExecutionMode::Native, None);
    kill_live_child(&backend, "mode-model").await;
    drop(backend);
}

#[tokio::test]
async fn gateway_pending_join_with_different_tune_is_refused() {
    // S-27 review fix: a joiner resolving a restart-class different
    // tune while a load is pending must not join and receive the
    // wrong process.
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("lane-tune-mismatch");
    let builds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let backend = gated_backend(
        lane_routes(&["lane-a"]),
        None,
        dir.clone(),
        Arc::clone(&builds),
        std::time::Duration::from_secs(30),
        std::time::Duration::from_millis(25),
    );
    let first_backend = Arc::clone(&backend);
    let first = tokio::spawn(async move { first_backend.ensure_loaded("lane-a").await });
    wait_lane_listed(&backend, "lane-a").await;

    // Rebinding the Assignment to a different context_length while
    // the first load is still pending makes the next ensure resolve
    // a different restart-class tune.
    let mut changed = test_assignment("lane-a", "recipes/test");
    changed.overrides.context_length = Some(65_536);
    backend
        .add_assignment(changed)
        .await
        .expect("refresh assignment binding");
    let error = backend
        .ensure_loaded("lane-a")
        .await
        .expect_err("different-tune pending join must be refused");
    assert!(
        error.to_string().contains("different tune"),
        "error names the tune mismatch: {error}"
    );
    release_lane_gate(&dir, "lane-a");
    first
        .await
        .expect("first load task")
        .expect("first load still succeeds");
    kill_live_child(&backend, "lane-a").await;
    drop(backend);
}

#[tokio::test]
async fn host_guard_probe_is_re_evaluated_for_fit_and_memory_status() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let recipe = fake_recipe();
    let mut recipes = HashMap::new();
    recipes.insert(recipe.id.clone(), recipe);
    let mut model_paths = HashMap::new();
    model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
    let routes = vec![Route {
        alias: "fake-model".to_string(),
        assignment_name: "fake-model".to_string(),
        fallback_assignment_names: Vec::new(),
        owns_assignments: false,
        legacy_recipe_ids_json: None,
    }];
    let assignments = assignments_for_routes(&routes, "recipes/test");
    let gib = 1024 * 1024 * 1024_u64;
    let live = Arc::new(std::sync::Mutex::new(
        strixd_core::host_guard::HostGuardSnapshot::new(Some(gib), Some(0)),
    ));
    let probe_live = Arc::clone(&live);
    let backend = SchedulerBackend::with_tune_resolver(
        MemoryBudget {
            max_bytes: 32 * gib,
            reserve_bytes: 0,
        },
        script_factory(),
        routes,
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Native,
        None,
        strixd_core::Channel::Nightly,
        None,
        None,
        strixd_gateway::DEFAULT_WATCHDOG_INTERVAL,
        strixd_core::budget::HEALTH_TIMEOUT,
        strixd_core::budget::HEALTH_INTERVAL,
        assignments,
        test_resolver(),
        std::time::Duration::ZERO,
        PathBuf::from("/nonexistent-strixd-test-sysfs"),
        Vec::new(),
        Vec::new(),
        strixd_core::host_guard::HostGuardPolicy::default(),
        Some(Arc::new(move || {
            *probe_live.lock().expect("guard probe lock")
        })),
    );
    let refused = backend
        .assess_fit("recipes/test")
        .await
        .expect("assess succeeds");
    assert_eq!(refused.verdict.as_str(), "exceeds");
    assert!(
        refused.reason.contains("host memory guard"),
        "{}",
        refused.reason
    );
    assert_eq!(
        backend
            .memory_status()
            .await
            .expect("memory status")
            .host_guard
            .expect("host guard status")
            .ok,
        Some(false)
    );

    *live.lock().expect("guard probe lock") =
        strixd_core::host_guard::HostGuardSnapshot::new(Some(32 * gib), Some(8 * gib));
    let recovered = backend
        .assess_fit("recipes/test")
        .await
        .expect("assess succeeds");
    assert_eq!(recovered.verdict.as_str(), "unknown");
    assert_eq!(
        backend
            .memory_status()
            .await
            .expect("memory status")
            .host_guard
            .expect("host guard status")
            .ok,
        Some(true)
    );
    drop(backend);
}

#[tokio::test]
async fn assess_fit_reports_unknown_without_live_counters() {
    // S-32: fake_backend injects a nonexistent sysfs root, so
    // the live probe returns None and the assessor reports
    // Unknown (never Fits on estimates alone).
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let backend = fake_backend(None);
    let assessment = backend
        .assess_fit("recipes/test")
        .await
        .expect("assess succeeds");
    assert_eq!(assessment.verdict.as_str(), "unknown");
    assert_eq!(assessment.free_bytes, None);
    drop(backend);
}

// ---------------------------------------------------------------------------
// S-63 persisted Assignment quarantine tests.

#[test]
fn assignment_from_record_rejects_every_invalid_column_with_reason() {
    let valid = test_assignment("tuned", "recipes/test");
    let record = strixd_gateway::assignment_record_from_core(&valid, 1_700_000_000_000);
    assert_eq!(
        strixd_gateway::assignment_from_record(&record).expect("valid record"),
        valid
    );

    let mut bad_mode = record.clone();
    bad_mode.execution_mode = Some("gpu".to_string());
    let reason = strixd_gateway::assignment_from_record(&bad_mode).expect_err("bad mode");
    assert!(reason.contains("execution_mode"), "got {reason}");

    let mut zero_cap = record.clone();
    zero_cap.max_inflight = Some(0);
    let reason = strixd_gateway::assignment_from_record(&zero_cap).expect_err("zero cap");
    assert!(reason.contains("max_inflight"), "got {reason}");

    let mut huge_cap = record.clone();
    huge_cap.max_inflight = Some(i64::from(u32::MAX) + 1);
    let reason = strixd_gateway::assignment_from_record(&huge_cap).expect_err("huge cap");
    assert!(reason.contains("max_inflight"), "got {reason}");

    let mut bad_priority = record.clone();
    bad_priority.priority = Some(256);
    let reason = strixd_gateway::assignment_from_record(&bad_priority).expect_err("priority");
    assert!(reason.contains("priority"), "got {reason}");

    let mut bad_tune = record.clone();
    bad_tune.tune_ref = Some("Bad Tune".to_string());
    let reason = strixd_gateway::assignment_from_record(&bad_tune).expect_err("tune_ref");
    assert!(reason.contains("tune_ref"), "got {reason}");

    let mut bad_recipe = record;
    bad_recipe.recipe_id = "  ".to_string();
    let reason = strixd_gateway::assignment_from_record(&bad_recipe).expect_err("recipe_id");
    assert!(reason.contains("recipe_id"), "got {reason}");
}

#[tokio::test]
async fn load_assignments_quarantines_invalid_store_rows_and_keeps_rest() {
    // S-63: operator-edited rows with a bad override JSON, priority,
    // max_inflight, missing recipe or dangling tune_ref are quarantined
    // with reasons while valid rows (including an unbound row that
    // migrates to its derived tune) keep serving.
    let store = Store::connect_memory().await.expect("memory store");
    let good = test_assignment("good", "recipes/test");
    store
        .upsert_assignment(&strixd_gateway::assignment_record_from_core(&good, 1))
        .await
        .expect("seed good");

    let mut bad_overrides = strixd_gateway::assignment_record_from_core(
        &test_assignment("bad-overrides", "recipes/test"),
        2,
    );
    bad_overrides.overrides_json = Some("{not-json".to_string());
    store
        .upsert_assignment(&bad_overrides)
        .await
        .expect("seed bad overrides");

    let mut bad_priority = strixd_gateway::assignment_record_from_core(
        &test_assignment("bad-priority", "recipes/test"),
        3,
    );
    bad_priority.priority = Some(999);
    store
        .upsert_assignment(&bad_priority)
        .await
        .expect("seed bad priority");

    let mut bad_cap =
        strixd_gateway::assignment_record_from_core(&test_assignment("bad-cap", "recipes/test"), 4);
    bad_cap.max_inflight = Some(5_000_000_000);
    store
        .upsert_assignment(&bad_cap)
        .await
        .expect("seed bad cap");

    let missing_recipe = strixd_gateway::assignment_record_from_core(
        &test_assignment("missing-recipe", "recipes/missing"),
        5,
    );
    store
        .upsert_assignment(&missing_recipe)
        .await
        .expect("seed missing recipe");

    let mut dangling = test_assignment("dangling-tune", "recipes/test");
    dangling.tune_ref = Some("missing-tune".to_string());
    store
        .upsert_assignment(&strixd_gateway::assignment_record_from_core(&dangling, 6))
        .await
        .expect("seed dangling tune");

    let mut unbound = test_assignment("unbound-legacy", "recipes/test");
    unbound.tune_ref = None;
    store
        .upsert_assignment(&strixd_gateway::assignment_record_from_core(&unbound, 7))
        .await
        .expect("seed unbound");

    let recipes = HashMap::from([("recipes/test".to_string(), fake_recipe())]);
    let resolver = TuneResolver::from_tunes(vec![
        test_tune(),
        Tune {
            id: "recipes-test".to_string(),
            ..test_tune()
        },
    ]);
    let records = store.list_assignments().await.expect("list assignments");
    let outcome =
        strixd_gateway::load_assignments_from_store(records, &recipes, &resolver, Some(&store))
            .await;

    let mut active: Vec<&str> = outcome.assignments.keys().map(String::as_str).collect();
    active.sort_unstable();
    assert_eq!(active, vec!["good", "unbound-legacy"]);
    assert_eq!(outcome.bound, 1, "unbound valid row migrated");
    assert_eq!(
        outcome.assignments["unbound-legacy"].tune_ref.as_deref(),
        Some("recipes-test")
    );

    let names: Vec<&str> = outcome
        .quarantined
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "quarantine report is deterministic");
    let reasons: HashMap<&str, &str> = outcome
        .quarantined
        .iter()
        .map(|entry| (entry.name.as_str(), entry.reason.as_str()))
        .collect();
    assert_eq!(reasons.len(), 5, "got {reasons:?}");
    assert!(reasons["bad-overrides"].contains("overrides_json"));
    assert!(reasons["bad-priority"].contains("priority"));
    assert!(reasons["bad-cap"].contains("max_inflight"));
    assert!(reasons["missing-recipe"].contains("recipe recipes/missing not found"));
    assert!(
        reasons["dangling-tune"].contains("tune_ref"),
        "got {}",
        reasons["dangling-tune"]
    );

    // Quarantine never deletes or rewrites the operator's bad row.
    let kept = store
        .get_assignment("bad-overrides")
        .await
        .expect("get assignment")
        .expect("bad row still present");
    assert_eq!(kept.overrides_json.as_deref(), Some("{not-json"));
}

#[tokio::test]
async fn quarantined_assignment_management_surface_is_structured() {
    let routes = vec![
        assignment_route("bad-alias", "bad"),
        assignment_route("good-alias", "good"),
    ];
    let assignments =
        HashMap::from([("good".to_string(), test_assignment("good", "recipes/test"))]);
    let backend = Arc::new(two_recipe_backend(
        routes.clone(),
        assignments,
        script_factory(),
    ));
    let reason = "invalid overrides_json: unknown field `bogus`";
    backend
        .set_quarantined_assignments(vec![strixd_gateway::QuarantinedAssignment {
            name: "bad".to_string(),
            reason: reason.to_string(),
        }])
        .await
        .expect("install quarantine");
    let state = GatewayState::new(
        routes,
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
    )
    .expect("valid state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Read surface: active assignment plus quarantined entry w/ reason.
    let (status, body) = get_json(&client, &format!("{base}/api/v1/assignments")).await;
    assert_eq!(status, 200);
    assert_eq!(body["assignments"][0]["name"], "good");
    assert_eq!(body["quarantined"][0]["name"], "bad");
    assert_eq!(body["quarantined"][0]["reason"], reason);

    // Naming it on management effective-tune: structured 409.
    let (status, body) = get_json(
        &client,
        &format!("{base}/api/v1/assignments/bad/effective-tune"),
    )
    .await;
    assert_eq!(status, 409);
    assert_eq!(body["error"]["code"], "assignment_quarantined");
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("message")
            .contains(reason)
    );

    // The valid assignment's effective tune still serves.
    let (status, body) = get_json(
        &client,
        &format!("{base}/api/v1/assignments/good/effective-tune"),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["id"], "test-tune");

    // Registered route referencing the quarantined Assignment: 409
    // structured refusal (never a route that cannot resolve).
    let response = client
        .post(format!("{base}/api/v1/routes"))
        .json(&json!({ "alias": "new-alias", "assignment_name": "bad" }))
        .send()
        .await
        .expect("create route");
    assert_eq!(response.status().as_u16(), 409);
    let body: Value = response.json().await.expect("json body");
    assert_eq!(body["error"]["code"], "assignment_quarantined");

    handle.abort();
    drop(client);
    drop(backend);
}

#[tokio::test]
async fn quarantined_assignment_inference_refused_and_rest_served() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let routes = vec![
        assignment_route("bad-alias", "bad"),
        assignment_route("good-alias", "good"),
    ];
    let assignments =
        HashMap::from([("good".to_string(), test_assignment("good", "recipes/test"))]);
    let backend = Arc::new(two_recipe_backend(
        routes.clone(),
        assignments,
        script_factory(),
    ));
    let reason = "invalid overrides_json: unknown field `bogus`";
    backend
        .set_quarantined_assignments(vec![strixd_gateway::QuarantinedAssignment {
            name: "bad".to_string(),
            reason: reason.to_string(),
        }])
        .await
        .expect("install quarantine");
    let state = GatewayState::new(
        routes,
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
    )
    .expect("valid state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Naming it on inference (via Route alias or directly as the
    // Assignment-named model): OpenAI-envelope structured 409.
    for model in ["bad-alias", "bad"] {
        let response = client
            .post(format!("{base}/v1/chat/completions"))
            .json(&json!({
                "model": model,
                "messages": [{ "role": "user", "content": "hello" }],
            }))
            .send()
            .await
            .expect("chat completion request");
        assert_eq!(response.status().as_u16(), 409, "model {model}");
        let body: Value = response.json().await.expect("json body");
        assert_eq!(body["error"]["code"], "assignment_quarantined");
        assert!(
            body["error"]["message"]
                .as_str()
                .expect("message")
                .contains(reason)
        );
    }

    // Anthropic surface is a structured 409 too.
    let response = client
        .post(format!("{base}/v1/messages"))
        .json(&json!({
            "model": "bad-alias",
            "max_tokens": 8,
            "messages": [{ "role": "user", "content": "hello" }],
        }))
        .send()
        .await
        .expect("messages request");
    assert_eq!(response.status().as_u16(), 409);
    let body: Value = response.json().await.expect("json body");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("message")
            .contains(reason)
    );

    // /v1/models does not advertise the quarantined assignment.
    let (status, body) = get_json(&client, &format!("{base}/v1/models")).await;
    assert_eq!(status, 200);
    let ids: Vec<&str> = body["data"]
        .as_array()
        .expect("models array")
        .iter()
        .map(|entry| entry["id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["good"]);

    // The rest still serves end-to-end.
    assert_eq!(post_chat_status(&client, &base, "good-alias").await, 200);

    handle.abort();
    drop(client);
    drop(backend);
}

#[tokio::test]
async fn add_assignment_clears_quarantine_for_repaired_name() {
    let backend = Arc::new(two_recipe_backend(
        Vec::new(),
        HashMap::new(),
        script_factory(),
    ));
    backend
        .set_quarantined_assignments(vec![strixd_gateway::QuarantinedAssignment {
            name: "bad".to_string(),
            reason: "invalid overrides_json".to_string(),
        }])
        .await
        .expect("install quarantine");
    assert_eq!(
        backend
            .quarantined_assignments()
            .await
            .expect("quarantine")
            .len(),
        1
    );
    backend
        .add_assignment(test_assignment("bad", "recipes/test"))
        .await
        .expect("repair assignment");
    assert_eq!(
        backend
            .quarantined_assignments()
            .await
            .expect("quarantine")
            .len(),
        0
    );
    let active = backend.list_assignments().await.expect("assignments");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].name, "bad");
    assert_eq!(active[0].tune_ref.as_deref(), Some("test-tune"));
}

// ---------------------------------------------------------------------------
// S-59 portable lineup bundle: export, dry-run plan, converge, per-row report,
// pinned survival, host-path-free envelope.

fn lineup_backend(
    routes: Vec<Route>,
    assignments: HashMap<String, Assignment>,
    store: Option<Store>,
) -> SchedulerBackend {
    let mut recipes = HashMap::new();
    recipes.insert("recipes/test".to_string(), fake_recipe());
    let mut other = fake_recipe();
    other.id = "recipes/other".to_string();
    recipes.insert(other.id.clone(), other);
    let mut model_paths = HashMap::new();
    model_paths.insert("recipes/test".to_string(), PathBuf::from("model.gguf"));
    model_paths.insert("recipes/other".to_string(), PathBuf::from("other.gguf"));
    SchedulerBackend::with_mode_and_store_and_host_memory_and_assignments_and_resolver(
        MemoryBudget {
            max_bytes: 4 * 1024 * 1024 * 1024,
            reserve_bytes: 0,
        },
        script_factory(),
        routes,
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Native,
        None,
        strixd_core::Channel::Nightly,
        store,
        None,
        assignments,
        test_resolver(),
        std::time::Duration::ZERO,
        std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
    )
}

async fn lineup_fixture() -> (
    Store,
    Vec<Route>,
    Vec<Assignment>,
    strixd_core::lineup::LineupBundle,
) {
    let store = Store::connect_memory().await.expect("memory store");
    let mut existing = test_assignment("existing", "recipes/test");
    existing.max_inflight = None;
    let mut pinned = test_assignment("pinned", "recipes/test");
    pinned.pinned = true;
    let stale = test_assignment("stale", "recipes/test");
    let assignments = vec![existing.clone(), pinned.clone(), stale];
    for assignment in &assignments {
        store
            .upsert_assignment(&strixd_gateway::assignment_record_from_core(assignment, 1))
            .await
            .expect("seed assignment");
    }
    let routes = vec![
        assignment_route("existing", "existing"),
        assignment_route("pinned", "pinned"),
        assignment_route("stale", "stale"),
    ];
    for route in &routes {
        store
            .upsert_route(&strixd_store::RouteRecord {
                alias: route.alias.clone(),
                recipe_ids_json: "[\"recipes/test\"]".to_string(),
                assignment_name: Some(route.assignment_name.clone()),
                fallback_assignment_names_json: None,
                owns_assignments: false,
                legacy_recipe_ids_json: None,
                created_at: 1,
                updated_at: 1,
            })
            .await
            .expect("seed route");
    }
    let mut updated = existing.clone();
    updated.max_inflight = Some(2);
    let fresh = test_assignment("fresh", "recipes/other");
    let mut pinned_change = pinned.clone();
    pinned_change.recipe_id = "recipes/other".to_string();
    let bundle = strixd_core::lineup::build_lineup_bundle(
        vec![updated, fresh, pinned_change],
        vec![
            assignment_route("existing", "existing"),
            assignment_route("pinned", "pinned"),
            assignment_route("fresh", "fresh"),
        ],
    )
    .expect("lineup bundle");
    (store, routes, assignments, bundle)
}

async fn post_lineup(
    client: &reqwest::Client,
    base: &str,
    path: &str,
    bundle: &strixd_core::lineup::LineupBundle,
) -> (u16, Value) {
    let response = client
        .post(format!("{base}{path}"))
        .header("content-type", "application/json")
        .body(bundle.to_json().expect("bundle json"))
        .send()
        .await
        .expect("lineup request");
    let status = response.status().as_u16();
    let body = response.json().await.expect("lineup json");
    (status, body)
}

fn row_action<'a>(body: &'a Value, kind: &str, name: &str) -> &'a str {
    body["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .find(|row| row["kind"] == kind && row["name"] == name)
        .unwrap_or_else(|| panic!("missing row {kind}/{name}: {body}"))["action"]
        .as_str()
        .expect("action")
}

#[tokio::test]
async fn lineup_plan_dry_run_touches_nothing_and_rejects_tamper() {
    let (store, routes, assignments, bundle) = lineup_fixture().await;
    let assignment_map: HashMap<String, Assignment> = assignments
        .iter()
        .map(|assignment| (assignment.name.clone(), assignment.clone()))
        .collect();
    let backend = Arc::new(lineup_backend(
        routes.clone(),
        assignment_map,
        Some(store.clone()),
    ));
    let state = GatewayState::with_store(
        routes,
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
        Some(store.clone()),
    )
    .expect("state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let (status, body) = post_lineup(&client, &base, "/api/v1/lineups/plan", &bundle).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["dry_run"], true);
    assert_eq!(body["summary"]["create"], 2);
    assert_eq!(body["summary"]["update"], 1);
    assert_eq!(body["summary"]["delete"], 2);
    assert_eq!(body["summary"]["skipped_pinned"], 1);
    assert_eq!(body["summary"]["unchanged"], 2);
    assert_eq!(body["summary"]["rejected"], 0);
    assert_eq!(row_action(&body, "assignment", "existing"), "update");
    assert_eq!(row_action(&body, "assignment", "fresh"), "create");
    assert_eq!(row_action(&body, "assignment", "stale"), "delete");
    assert_eq!(row_action(&body, "assignment", "pinned"), "skip-pinned");
    assert_eq!(row_action(&body, "route", "fresh"), "create");
    assert_eq!(row_action(&body, "route", "stale"), "delete");
    assert_eq!(
        body["bundle_checksum"].as_str().expect("bundle checksum"),
        bundle.checksum.value
    );

    // Dry-run touched nothing: store, worker maps and gateway routes stand.
    assert_eq!(store.list_assignments().await.expect("list").len(), 3);
    let stored_existing = store
        .get_assignment("existing")
        .await
        .expect("get")
        .expect("existing");
    assert_eq!(stored_existing.max_inflight, None);
    assert_eq!(backend.list_assignments().await.expect("list").len(), 3);
    let (_, routes_body) = get_json(&client, &format!("{base}/api/v1/routes")).await;
    assert_eq!(routes_body.as_array().expect("routes").len(), 3);

    // A tampered envelope is refused at the envelope boundary.
    let mut tampered = bundle.clone();
    tampered.checksum.value = "0".repeat(64);
    let (status, body) = post_lineup(&client, &base, "/api/v1/lineups/plan", &tampered).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["code"], "lineup_invalid");
    assert!(
        body["error"]["message"]
            .as_str()
            .expect("msg")
            .contains("checksum mismatch")
    );

    handle.abort();
    drop(client);
    drop(backend);
}

#[tokio::test]
async fn lineup_converge_applies_per_row_and_pinned_survives_export_is_clean() {
    let (store, routes, assignments, bundle) = lineup_fixture().await;
    let assignment_map: HashMap<String, Assignment> = assignments
        .iter()
        .map(|assignment| (assignment.name.clone(), assignment.clone()))
        .collect();
    let backend = Arc::new(lineup_backend(
        routes.clone(),
        assignment_map,
        Some(store.clone()),
    ));
    let state = GatewayState::with_store(
        routes,
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
        Some(store.clone()),
    )
    .expect("state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let (status, body) = post_lineup(&client, &base, "/api/v1/lineups/converge", &bundle).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["dry_run"], false);
    assert_eq!(body["summary"]["create"], 2);
    assert_eq!(body["summary"]["update"], 1);
    assert_eq!(body["summary"]["delete"], 2);
    assert_eq!(row_action(&body, "assignment", "pinned"), "skip-pinned");

    // Store converged: fresh created, existing updated, stale deleted, pinned
    // kept its original recipe (bundle tried to overwrite it).
    let stored: HashMap<String, strixd_store::AssignmentRecord> = store
        .list_assignments()
        .await
        .expect("list")
        .into_iter()
        .map(|record| (record.name.clone(), record))
        .collect();
    assert_eq!(stored.len(), 3, "{:?}", stored.keys());
    assert!(stored.contains_key("fresh"));
    assert!(!stored.contains_key("stale"));
    assert_eq!(stored["existing"].max_inflight, Some(2));
    assert_eq!(stored["pinned"].recipe_id, "recipes/test");
    assert!(stored["pinned"].pinned);
    let route_aliases: Vec<String> = store
        .list_routes()
        .await
        .expect("routes")
        .into_iter()
        .map(|route| route.alias)
        .collect();
    assert_eq!(route_aliases, vec!["existing", "pinned", "fresh"]);

    // Worker maps converged; pinned route/assignment still resolve.
    let active = backend.list_assignments().await.expect("active");
    let fresh = active
        .iter()
        .find(|assignment| assignment.name == "fresh")
        .expect("fresh active");
    assert_eq!(fresh.recipe_id, "recipes/other");
    assert!(active.iter().any(|assignment| assignment.name == "pinned"));

    // Export returns a checksum-valid host-path-free envelope of the state.
    let response = client
        .get(format!("{base}/api/v1/lineups/export"))
        .send()
        .await
        .expect("export");
    assert_eq!(response.status().as_u16(), 200);
    let text = response.text().await.expect("export text");
    let exported =
        strixd_core::lineup::LineupBundle::from_json(&text).expect("export checksum verifies");
    let names: Vec<&str> = exported
        .assignments
        .iter()
        .map(|assignment| assignment.name.as_str())
        .collect();
    assert_eq!(names, vec!["existing", "fresh", "pinned"]);
    assert!(!names.contains(&"stale"));
    assert_eq!(exported.routes.len(), 3);
    assert!(
        !text.contains("/tmp/") && !text.contains("/home/"),
        "{text}"
    );

    // Re-converging the same bundle is a no-op.
    let (status, body) = post_lineup(&client, &base, "/api/v1/lineups/converge", &bundle).await;
    assert_eq!(status, 200);
    assert_eq!(body["summary"]["create"], 0);
    assert_eq!(body["summary"]["update"], 0);
    assert_eq!(body["summary"]["delete"], 0);

    handle.abort();
    drop(client);
    drop(backend);
}

#[tokio::test]
async fn lineup_converge_rejects_invalid_rows_but_applies_rest() {
    let store = Store::connect_memory().await.expect("memory store");
    let keep = test_assignment("keep", "recipes/test");
    store
        .upsert_assignment(&strixd_gateway::assignment_record_from_core(&keep, 1))
        .await
        .expect("seed keep");
    let routes = vec![assignment_route("keep", "keep")];
    store
        .upsert_route(&strixd_store::RouteRecord {
            alias: "keep".to_string(),
            recipe_ids_json: "[\"recipes/test\"]".to_string(),
            assignment_name: Some("keep".to_string()),
            fallback_assignment_names_json: None,
            owns_assignments: false,
            legacy_recipe_ids_json: None,
            created_at: 1,
            updated_at: 1,
        })
        .await
        .expect("seed route");
    let assignment_map = HashMap::from([("keep".to_string(), keep)]);
    let backend = Arc::new(lineup_backend(
        routes.clone(),
        assignment_map,
        Some(store.clone()),
    ));
    let state = GatewayState::with_store(
        routes,
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
        Some(store.clone()),
    )
    .expect("state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let fresh = test_assignment("fresh", "recipes/other");
    let broken = test_assignment("keep", "recipes/missing");
    let bundle = strixd_core::lineup::build_lineup_bundle(
        vec![fresh, broken],
        vec![
            assignment_route("fresh", "fresh"),
            assignment_route("orphan", "nope"),
        ],
    )
    .expect("bundle structurally valid");
    let (status, body) = post_lineup(&client, &base, "/api/v1/lineups/converge", &bundle).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["summary"]["create"], 2, "{body}");
    assert_eq!(body["summary"]["rejected"], 2, "{body}");
    let rejected = body["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .filter(|row| row["action"] == "rejected")
        .map(|row| row["name"].as_str().expect("name"))
        .collect::<Vec<_>>();
    assert_eq!(rejected, vec!["keep", "orphan"]);
    let store_assignments = store.list_assignments().await.expect("list");
    assert_eq!(store_assignments.len(), 2, "{store_assignments:?}");
    let kept = store_assignments
        .iter()
        .find(|record| record.name == "keep")
        .expect("existing protected");
    assert_eq!(
        kept.recipe_id, "recipes/test",
        "invalid row left existing intact"
    );
    assert!(
        store_assignments
            .iter()
            .any(|record| record.name == "fresh"),
        "valid row still applied"
    );
    let store_routes = store.list_routes().await.expect("routes");
    assert_eq!(store_routes.len(), 1);
    assert_eq!(store_routes[0].alias, "fresh");
    assert!(
        backend
            .list_assignments()
            .await
            .expect("active")
            .iter()
            .any(|assignment| assignment.name == "fresh")
    );

    handle.abort();
    drop(client);
    drop(backend);
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn lineup_protects_stored_pinned_quarantined_rows_and_redacts_secrets() {
    let store = Store::connect_memory().await.expect("memory store");
    let existing = test_assignment("existing", "recipes/test");
    store
        .upsert_assignment(&strixd_gateway::assignment_record_from_core(&existing, 1))
        .await
        .expect("seed existing");
    let mut quarantined_pin = test_assignment("quar", "recipes/test");
    quarantined_pin.pinned = true;
    store
        .upsert_assignment(&strixd_gateway::assignment_record_from_core(
            &quarantined_pin,
            2,
        ))
        .await
        .expect("seed quarantined pinned row");
    let assignment_map = HashMap::from([("existing".to_string(), existing.clone())]);
    let backend = Arc::new(lineup_backend(
        Vec::new(),
        assignment_map,
        Some(store.clone()),
    ));
    let state = GatewayState::with_store(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
        Some(store.clone()),
    )
    .expect("state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let mut secret = test_assignment("fresh", "recipes/other");
    secret.overrides.launch = Some(TuneLaunchOverrides {
        extra_args: Some(vec!["--api-key".to_string(), "example-value".to_string()]),
        sentinel: None,
    });
    let quar_row = test_assignment("quar", "recipes/other");
    // Built manually (with a valid checksum) because the export helper
    // deliberately refuses secret-bearing args; converge must accept
    // the input and redact it in every response/audit output.
    let mut bundle = strixd_core::lineup::LineupBundle {
        schema: strixd_core::lineup::LINEUP_SCHEMA.to_string(),
        checksum: strixd_core::lineup::LineupChecksum {
            algorithm: strixd_core::lineup::LINEUP_CHECKSUM_ALGORITHM.to_string(),
            value: String::new(),
        },
        assignments: vec![existing, secret, quar_row],
        routes: vec![strixd_core::lineup::LineupRoute::from_route(
            &assignment_route("fresh", "fresh"),
        )],
    };
    bundle.sign();
    let (status, body) = post_lineup(&client, &base, "/api/v1/lineups/converge", &bundle).await;
    assert_eq!(status, 200, "{body}");
    let text = body.to_string();
    assert!(
        !text.contains("example-value"),
        "plan response must redact split secret argv: {text}"
    );
    let rows = body["rows"].as_array().expect("rows");
    let quar_row = rows
        .iter()
        .find(|row| row["kind"] == "assignment" && row["name"] == "quar")
        .expect("quarantine row report");
    assert_eq!(quar_row["action"], "skip-pinned", "{quar_row}");
    let fresh_row = rows
        .iter()
        .find(|row| row["kind"] == "assignment" && row["name"] == "fresh")
        .expect("fresh row report");
    assert_eq!(fresh_row["action"], "create");
    let after_args = &fresh_row["after"]["overrides"]["launch"]["extra_args"];
    assert_eq!(after_args[0], "--api-key");
    assert_ne!(after_args[1], "example-value", "arg value masked");

    // The quarantined pinned store row is untouched (same recipe, pinned).
    let stored_quar = store
        .get_assignment("quar")
        .await
        .expect("get")
        .expect("quar kept");
    assert_eq!(stored_quar.recipe_id, "recipes/test");
    assert!(stored_quar.pinned);
    // #262: persisted assignment overrides are redacted at the write
    // edge too (only in-memory live values keep the real secret).
    let stored_fresh = store
        .get_assignment("fresh")
        .await
        .expect("get")
        .expect("fresh created");
    let stored_overrides = stored_fresh
        .overrides_json
        .as_deref()
        .expect("overrides persisted");
    assert!(
        !stored_overrides.contains("example-value"),
        "raw secret persisted in overrides_json: {stored_overrides}"
    );
    assert!(
        stored_overrides.contains("***REDACTED***"),
        "{stored_overrides}"
    );
    assert!(stored_overrides.contains("--api-key"), "{stored_overrides}");
    // The converge audit snapshot is redacted too.
    let audits = store
        .list_audit(None, Some("lineup.converge"), None, 10)
        .await
        .expect("audit rows");
    assert_ne!(audits.len(), 0);
    let after = audits
        .last()
        .and_then(|record| record.after_json.clone())
        .unwrap_or_default();
    assert!(
        !after.contains("example-value"),
        "audit snapshot must not retain secret argv: {after}"
    );

    // Export refuses secret-bearing overrides without echoing the value.
    let (status, export_body) = get_json(&client, &format!("{base}/api/v1/lineups/export")).await;
    assert_eq!(status, 400, "{export_body}");
    assert_eq!(export_body["error"]["code"], "lineup_invalid");
    assert!(
        export_body["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("secret-bearing")),
        "{export_body}"
    );
    assert!(!export_body.to_string().contains("example-value"));

    handle.abort();
    drop(client);
    drop(backend);
}

struct BlockingLineupBackend {
    entered: tokio::sync::mpsc::UnboundedSender<()>,
    gate: Arc<tokio::sync::Semaphore>,
    concurrent: Arc<std::sync::atomic::AtomicUsize>,
    max_concurrent: Arc<std::sync::atomic::AtomicUsize>,
    pin_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl SlotBackend for BlockingLineupBackend {
    fn ensure_loaded(
        &self,
        _alias: &str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<strixd_gateway::UpstreamTarget, strixd_gateway::GatewayError>,
                > + Send
                + 'static,
        >,
    > {
        Box::pin(async {
            Err(strixd_gateway::GatewayError::Backend(
                "not used".to_string(),
            ))
        })
    }

    fn touch(
        &self,
        _alias: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>> {
        Box::pin(async {})
    }

    fn list_assignments(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Vec<Assignment>, strixd_gateway::GatewayError>>
                + Send
                + 'static,
        >,
    > {
        let entered = self.entered.clone();
        let gate = Arc::clone(&self.gate);
        let concurrent = Arc::clone(&self.concurrent);
        let max_concurrent = Arc::clone(&self.max_concurrent);
        Box::pin(async move {
            use std::sync::atomic::Ordering;
            let active = concurrent.fetch_add(1, Ordering::SeqCst) + 1;
            max_concurrent.fetch_max(active, Ordering::SeqCst);
            let _ = entered.send(());
            let _permit = gate.acquire().await;
            concurrent.fetch_sub(1, Ordering::SeqCst);
            Ok(Vec::new())
        })
    }

    fn pin_slot(
        &self,
        _slot_id: &str,
        _pinned: bool,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<bool, strixd_gateway::GatewayError>>
                + Send
                + 'static,
        >,
    > {
        let pin_calls = Arc::clone(&self.pin_calls);
        Box::pin(async move {
            pin_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(false)
        })
    }
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn lineup_export_pin_and_route_create_share_mutation_boundary() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
    let backend = Arc::new(BlockingLineupBackend {
        entered: entered_tx,
        gate: Arc::new(tokio::sync::Semaphore::new(0)),
        concurrent: Arc::new(AtomicUsize::new(0)),
        max_concurrent: Arc::new(AtomicUsize::new(0)),
        pin_calls: Arc::new(AtomicUsize::new(0)),
    });
    let state = GatewayState::with_store(
        Vec::new(),
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
        None,
    )
    .expect("state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Export enters list_assignments and blocks holding the boundary.
    let export_client = client.clone();
    let base_export = base.clone();
    let export_task = tokio::spawn(async move {
        export_client
            .get(format!("{base_export}/api/v1/lineups/export"))
            .send()
            .await
            .expect("export")
            .status()
            .as_u16()
    });
    entered_rx.recv().await.expect("export entered backend");

    // Converge, pin, and route creation all wait for the boundary.
    let bundle =
        strixd_core::lineup::build_lineup_bundle(Vec::<Assignment>::new(), Vec::<Route>::new())
            .expect("empty bundle");
    let converge_client = client.clone();
    let base_converge = base.clone();
    let converge_task = tokio::spawn(async move {
        let response = converge_client
            .post(format!("{base_converge}/api/v1/lineups/converge"))
            .header("content-type", "application/json")
            .body(bundle.to_json().expect("bundle json"))
            .send()
            .await
            .expect("converge");
        response.status().as_u16()
    });
    let pin_client = client.clone();
    let base_pin = base.clone();
    let pin_task = tokio::spawn(async move {
        pin_client
            .post(format!("{base_pin}/api/v1/slots/some-slot/pin"))
            .json(&json!({"pinned": true}))
            .send()
            .await
            .expect("pin")
            .status()
            .as_u16()
    });
    let route_client = client.clone();
    let base_route = base.clone();
    let route_task = tokio::spawn(async move {
        route_client
            .post(format!("{base_route}/api/v1/routes"))
            .json(&json!({"alias": "new-route", "assignment_name": "existing"}))
            .send()
            .await
            .expect("create route")
            .status()
            .as_u16()
    });

    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert_eq!(
        backend.max_concurrent.load(Ordering::SeqCst),
        1,
        "export and converge must not read assignments concurrently"
    );
    assert_eq!(
        backend.pin_calls.load(Ordering::SeqCst),
        0,
        "pin must wait for the lineup boundary"
    );
    let (_, routes_body) = get_json(&client, &format!("{base}/api/v1/routes")).await;
    assert_eq!(
        routes_body.as_array().expect("routes").len(),
        0,
        "route create must wait for the lineup boundary"
    );
    assert!(
        entered_rx.try_recv().is_err(),
        "converge must not enter list_assignments while export holds the boundary"
    );

    backend.gate.add_permits(1);
    assert_eq!(export_task.await.expect("export task"), 200);
    assert_eq!(converge_task.await.expect("converge task"), 200);
    assert_eq!(pin_task.await.expect("pin task"), 404);
    assert_eq!(route_task.await.expect("route task"), 201);
    assert_eq!(
        backend.max_concurrent.load(Ordering::SeqCst),
        1,
        "lineup readers serialized throughout"
    );
    assert_eq!(backend.pin_calls.load(Ordering::SeqCst), 1);
    let (_, routes_body) = get_json(&client, &format!("{base}/api/v1/routes")).await;
    assert!(
        routes_body
            .as_array()
            .expect("routes")
            .iter()
            .any(|route| route["alias"] == "new-route"),
        "{routes_body}"
    );
    handle.abort();
    drop(client);
    drop(backend);
}

#[tokio::test]
async fn lineup_pin_only_converge_updates_live_slot_without_restart() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let dir = unique_temp_dir("lineup-pin-only");
    let store = Store::connect(&dir.join("strixd.db"))
        .await
        .expect("file store");
    let routes = vec![assignment_route("pin-model", "pin-model")];
    let assignment = test_assignment("pin-model", "recipes/test");
    store
        .upsert_assignment(&strixd_gateway::assignment_record_from_core(&assignment, 1))
        .await
        .expect("seed assignment");
    store
        .upsert_route(&strixd_store::RouteRecord {
            alias: "pin-model".to_string(),
            recipe_ids_json: "[\"recipes/test\"]".to_string(),
            assignment_name: Some("pin-model".to_string()),
            fallback_assignment_names_json: None,
            owns_assignments: false,
            legacy_recipe_ids_json: None,
            created_at: 1,
            updated_at: 1,
        })
        .await
        .expect("seed route");
    let backend = Arc::new(fake_backend_with(
        routes.clone(),
        4 * 1024 * 1024 * 1024,
        Some(store.clone()),
    ));
    backend.ensure_loaded("pin-model").await.expect("load slot");
    let before = backend
        .list_slots()
        .await
        .into_iter()
        .find(|slot| slot.id == "pin-model")
        .expect("loaded slot");
    assert!(!before.pinned);
    let state = GatewayState::with_store(
        routes,
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
        Some(store.clone()),
    )
    .expect("state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    let mut pinned = assignment.clone();
    pinned.pinned = true;
    let bundle = strixd_core::lineup::build_lineup_bundle(
        vec![pinned.clone()],
        vec![assignment_route("pin-model", "pin-model")],
    )
    .expect("pinned bundle");
    let (status, body) = post_lineup(&client, &base, "/api/v1/lineups/converge", &bundle).await;
    assert_eq!(status, 200, "{body}");
    let after = backend
        .list_slots()
        .await
        .into_iter()
        .find(|slot| slot.id == "pin-model")
        .expect("slot still live");
    assert_eq!(
        after.pid, before.pid,
        "pin-only change must not restart slot"
    );
    assert!(after.pinned, "live slot pin applied: {after:?}");
    let row = store
        .get_slot("pin-model")
        .await
        .expect("get slot row")
        .expect("slot row");
    assert!(row.pinned, "persisted slot row pin synced");
    let stored = store
        .get_assignment("pin-model")
        .await
        .expect("get assignment")
        .expect("assignment");
    assert!(stored.pinned);

    handle.abort();
    let _ = backend.unload_slot("pin-model").await;
    drop(client);
    drop(backend);
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

struct HangingStartAdapter {
    engine: Engine,
}

impl EngineAdapter for HangingStartAdapter {
    fn engine(&self) -> Engine {
        self.engine
    }

    fn binary_name(&self) -> &'static str {
        "sleep"
    }

    fn health_url(&self, host: &str, port: u16) -> String {
        format!("http://{host}:{port}/health")
    }

    fn build_command(&self, req: &LaunchRequest) -> Result<LaunchCommand, RuntimeError> {
        let mut command = SleepAdapter {
            engine: self.engine,
        }
        .build_command(req)?;
        command.container_name = None;
        Ok(command)
    }
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn lineup_converge_pending_slot_cleanup_is_deferred_and_nonblocking() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let routes = vec![assignment_route("hang-model", "hang-model")];
    let recipe = fake_recipe();
    let recipes = HashMap::from([(recipe.id.clone(), recipe)]);
    let model_paths = HashMap::from([("recipes/test".to_string(), PathBuf::from("model.gguf"))]);
    let assignments = HashMap::from([(
        "hang-model".to_string(),
        test_assignment("hang-model", "recipes/test"),
    )]);
    let factory: strixd_runtime::AdapterFactory =
        Arc::new(|engine| Box::new(HangingStartAdapter { engine }) as Box<dyn EngineAdapter>);
    let backend = Arc::new(SchedulerBackend::with_tune_resolver(
        MemoryBudget {
            max_bytes: 4 * 1024 * 1024 * 1024,
            reserve_bytes: 0,
        },
        factory,
        routes.clone(),
        recipes,
        model_paths,
        strixd_core::ExecutionMode::Native,
        None,
        strixd_core::Channel::Nightly,
        None,
        None,
        std::time::Duration::from_millis(50),
        std::time::Duration::from_millis(1200),
        std::time::Duration::from_millis(25),
        assignments,
        test_resolver(),
        std::time::Duration::ZERO,
        std::path::PathBuf::from("/nonexistent-strixd-test-sysfs"),
        Vec::new(),
        Vec::new(),
        strixd_core::host_guard::HostGuardPolicy::default(),
        None,
    ));
    let state = GatewayState::with_store(
        routes,
        Vec::new(),
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend.clone(),
        None,
    )
    .expect("state");
    let (base, handle) = spawn_gateway(state).await;
    let client = reqwest::Client::new();

    // Start a request whose load hangs on health; it registers a waiter
    // and leaves the starter pending.
    let chat_client = client.clone();
    let chat_base = base.clone();
    let chat_task = tokio::spawn(async move {
        chat_client
            .post(format!("{chat_base}/v1/chat/completions"))
            .json(&json!({
                "model": "hang-model",
                "messages": [{ "role": "user", "content": "hello" }],
            }))
            .send()
            .await
            .expect("chat request")
            .status()
            .as_u16()
    });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut pending = false;
    while tokio::time::Instant::now() < deadline {
        if backend
            .list_slots()
            .await
            .iter()
            .any(|slot| slot.id == "hang-model")
        {
            pending = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(pending, "hanging slot must be pending");

    // Converge removes the assignment+route: must return promptly rather
    // than waiting for the pending starter's health timeout.
    let bundle =
        strixd_core::lineup::build_lineup_bundle(Vec::<Assignment>::new(), Vec::<Route>::new())
            .expect("empty bundle");
    let started = std::time::Instant::now();
    let (status, body) = post_lineup(&client, &base, "/api/v1/lineups/converge", &bundle).await;
    let elapsed = started.elapsed();
    assert_eq!(status, 200, "{body}");
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "converge must not block on pending starter; took {elapsed:?}"
    );

    // The worker stays responsive for unrelated operations while the
    // pending cleanup is still unconfirmed.
    let started = std::time::Instant::now();
    let slots = backend.list_slots().await;
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "worker must remain responsive after deferred cleanup scheduling"
    );
    assert!(
        slots.iter().any(|slot| slot.id == "hang-model"),
        "reservation stays owned until termination is confirmed"
    );
    // The waiter on the old lineup is failed promptly.
    let waiter_status = tokio::time::timeout(std::time::Duration::from_millis(500), chat_task)
        .await
        .expect("waiter must be released promptly")
        .expect("chat task join");
    assert!(
        waiter_status >= 500,
        "old lineup waiter should fail, got {waiter_status}"
    );

    // After the health timeout the queued Stop is processed and the
    // reservation is reaped without blocking the worker.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut cleaned = false;
    while tokio::time::Instant::now() < deadline {
        if backend.list_slots().await.is_empty() {
            cleaned = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(cleaned, "deferred pending cleanup must remove the slot");

    handle.abort();
    drop(client);
    drop(backend);
}
