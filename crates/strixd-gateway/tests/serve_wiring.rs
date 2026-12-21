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
    ArtifactTier, Engine, MemoryBudget, Recipe, RecipeArtifact, RecipeCatalog, RecipeLaunch,
    RecipeMemory, Route, TierStore,
};
use strixd_gateway::{
    FIRST_SLOT_PORT, GatewayState, SchedulerBackend, SlotBackend, UnavailableBackend,
};
use strixd_runtime::{EngineAdapter, LaunchCommand, LaunchRequest, RuntimeError, TierStoreManager};
use strixd_store::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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

    fn build_command(&self, req: &LaunchRequest) -> Result<LaunchCommand, RuntimeError> {
        Ok(LaunchCommand {
            program: "sleep".to_string(),
            args: vec!["30".to_string()],
            env: Vec::new(),
            mode: req.mode,
            container_image: req.container_image.clone(),
            container_name: None,
        })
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

/// Health server on `port`, answering 200 to every poll (the
/// supervisor only needs a 2xx).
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

/// Minimal loopback `Engine` server for the catalog E2E test:
/// answers the supervisor health poll and serves one canned
/// chat completion. Reads each request fully (headers +
/// `Content-Length` body) before responding `Connection: close`.
async fn spawn_engine_server(port: u16) -> tokio::task::JoinHandle<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind engine server on slot port");
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let Some((path, _body)) = read_http_request(&mut socket).await else {
                    return;
                };
                let (content_type, body) = if path.starts_with("/health") {
                    ("text/plain", b"ok".to_vec())
                } else if path.starts_with("/v1/chat/completions") {
                    (
                        "application/json",
                        br#"{"id":"chatcmpl-fixture","object":"chat.completion","created":0,"model":"fixture-model","choices":[{"index":0,"message":{"role":"assistant","content":"fixture hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#
                            .to_vec(),
                    )
                } else {
                    ("text/plain", b"not found".to_vec())
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.flush().await;
            });
        }
    })
}

/// Reads one HTTP request (request line + headers + body) and
/// returns `(path, body)`. Test-harness parsing only.
async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next()?;
    let path = request_line.split_whitespace().nth(1)?.to_string();
    let mut content_length: usize = 0;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
            break;
        }
    }
    while buf.len() < header_end + content_length {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    let body = buf[header_end..(header_end + content_length).min(buf.len())].to_vec();
    Some((path, body))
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

#[tokio::test]
async fn slot_load_succeeds_when_store_write_fails_and_persists_when_healthy() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let health = spawn_health_server_on(FIRST_SLOT_PORT).await;

    // Failure injection: a closed pool makes the best-effort
    // persistence sink fail on every write. The load itself must
    // still succeed (warning logged inside the worker).
    let broken = Store::connect_memory().await.expect("memory store");
    broken.pool().close().await;
    let dead_backend = fake_backend(Some(broken));
    let target = dead_backend
        .ensure_loaded("fake-model")
        .await
        .expect("load must succeed despite store-write failure");
    assert_eq!(
        target.base_url,
        format!("http://127.0.0.1:{FIRST_SLOT_PORT}")
    );
    assert_eq!(target.engine, Engine::LlamaCpp);
    drop(dead_backend);

    // Healthy store: the load persists a Running row, pin mirrors
    // into it, and unload deletes it.
    let store = Store::connect_memory().await.expect("memory store");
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
    health.abort();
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

    let engine = spawn_engine_server(FIRST_SLOT_PORT).await;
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
    engine.abort();
    store.pool().close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Eviction sweep (S-01 fix round): loading a second Slot under
/// a Memory Budget that fits only one evicts the first, and its
/// persisted `running` row is deleted.
#[tokio::test]
async fn evicted_slot_row_is_deleted_after_next_load() {
    let _port_guard = SLOT_PORT_LOCK.lock().await;
    let health_a = spawn_health_server_on(FIRST_SLOT_PORT).await;
    let health_b = spawn_health_server_on(FIRST_SLOT_PORT + 1).await;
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
    health_a.abort();
    health_b.abort();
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
    let health = spawn_health_server_on(FIRST_SLOT_PORT).await;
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
    health.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
