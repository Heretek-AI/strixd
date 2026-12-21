//! Management REST API under `/api/v1` plus the embedded-`WebUI`
//! SPA fallback (M9).
//!
//! Auth reuses the bind-aware middleware from the crate root:
//! loopback binds are open, non-loopback binds require a bearer
//! API key, a store-backed key, or the UI token presented as a
//! bearer credential (M9 simplification, see the crate docs).
//!
//! Store-backed endpoints answer `503` when no [`Store`] is
//! configured on the state. Runtime `Route`s created via
//! `POST /api/v1/routes` are in-memory only (the M2 schema has no
//! routes table) and reset on restart; the `Slot` pin/unload
//! endpoints act on the live scheduler directly.

use std::path::PathBuf;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde::Deserialize;
use serde::Serialize;
use serde_json::{Value, json};
use strixd_core::{ArtifactTier, Engine, RecipeArtifact, Route};
use strixd_runtime::{Downloader, RunnerRegistryClient, TierStoreManager, hf_resolve_url};
use strixd_store::{
    BenchmarkRecord, ChatMessageRecord, ChatRecord, DownloadRecord, PromptRecord, Store,
    StoreError, new_record_id,
};

use super::{GatewayError, GatewayState, WebAssets};

/// Default `SSE` telemetry tick interval (tests override to `50ms`).
pub const DEFAULT_TELEMETRY_INTERVAL: Duration = Duration::from_secs(2);

/// Injectable filesystem roots for `GET /api/v1/doctor` and the
/// telemetry stream. Defaults are the real host paths; tests
/// point every field at temp fixtures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysfsRoots {
    /// `sysfs` root (normally `/sys`).
    pub sys: PathBuf,
    /// `dev` root (normally `/dev`).
    pub dev: PathBuf,
    /// `opt` root (normally `/opt`).
    pub opt: PathBuf,
    /// `/proc/self/status` path used for group resolution.
    pub proc_status: PathBuf,
    /// `/etc/group` path used for group resolution.
    pub group: PathBuf,
}

impl Default for SysfsRoots {
    fn default() -> Self {
        Self {
            sys: PathBuf::from("/sys"),
            dev: PathBuf::from("/dev"),
            opt: PathBuf::from("/opt"),
            proc_status: PathBuf::from("/proc/self/status"),
            group: PathBuf::from("/etc/group"),
        }
    }
}

/// Builds the management router for `state`, with the same
/// bind-aware auth middleware and `2 MiB` body ceiling as `/v1/*`.
pub(crate) fn router(state: &GatewayState) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/doctor", get(doctor))
        .route("/api/v1/telemetry/stream", get(telemetry_stream))
        .route("/api/v1/slots", get(list_slots))
        .route("/api/v1/slots/{id}/pin", post(pin_slot))
        .route("/api/v1/slots/{id}", delete(unload_slot))
        .route("/api/v1/slots/{id}/logs", get(slot_logs))
        .route("/api/v1/recipes", get(list_recipes))
        .route("/api/v1/runners", get(list_runners))
        .route("/api/v1/routes", get(list_routes).post(create_route))
        .route("/api/v1/routes/{alias}", get(get_route))
        .route(
            "/api/v1/downloads",
            get(list_downloads).post(create_download),
        )
        .route("/api/v1/chats", get(list_chats).post(create_chat))
        .route("/api/v1/chats/{id}", get(get_chat).delete(delete_chat))
        .route(
            "/api/v1/chats/{id}/messages",
            get(list_messages).post(create_message),
        )
        .route("/api/v1/prompts", get(list_prompts).post(create_prompt))
        .route(
            "/api/v1/prompts/{id}",
            get(get_prompt).put(update_prompt).delete(delete_prompt),
        )
        .route(
            "/api/v1/benchmarks",
            get(list_benchmarks).post(create_benchmark),
        )
        .route(
            "/api/v1/benchmarks/{id}",
            get(get_benchmark).delete(delete_benchmark),
        )
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            super::require_auth,
        ))
        .with_state(state.clone())
}

/// JSON error envelope for the management API:
/// `{error:{message,type,code}}`.
pub(crate) fn api_error(status: StatusCode, message: &str, kind: &str, code: &str) -> Response {
    let body = json!({
        "error": {
            "message": message,
            "type": kind,
            "code": code,
        }
    });
    (status, Json(body)).into_response()
}

fn bad_request(message: &str) -> Response {
    api_error(
        StatusCode::BAD_REQUEST,
        message,
        "invalid_request_error",
        "invalid_request",
    )
}

fn not_found(message: &str) -> Response {
    api_error(
        StatusCode::NOT_FOUND,
        message,
        "not_found_error",
        "not_found",
    )
}

fn backend_error(error: &GatewayError) -> Response {
    match error {
        GatewayError::SlotNotFound(slot_id) => not_found(&format!("slot {slot_id} not found")),
        _ => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("backend unavailable: {error}"),
            "server_error",
            "backend_unavailable",
        ),
    }
}

fn require_store(state: &GatewayState) -> Result<Store, Response> {
    state.store.clone().ok_or_else(|| {
        api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "store not configured",
            "server_error",
            "store_not_configured",
        )
    })
}

fn store_failure(error: &StoreError) -> Response {
    match error {
        StoreError::InvalidBenchmarkMeasurement(field) => api_error(
            StatusCode::BAD_REQUEST,
            &format!("invalid benchmark measurement: {field} must not be NaN"),
            "invalid_request_error",
            "invalid_benchmark_measurement",
        ),
        StoreError::Sqlite(inner) if inner.to_string().contains("FOREIGN KEY") => api_error(
            StatusCode::BAD_REQUEST,
            &format!("foreign key violation: {error}"),
            "invalid_request_error",
            "foreign_key_violation",
        ),
        _ => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("store error: {error}"),
            "server_error",
            "store_error",
        ),
    }
}

fn json_array<T: Serialize>(values: Vec<T>) -> Response {
    let value = serde_json::to_value(values).unwrap_or(Value::Array(Vec::new()));
    Json(value).into_response()
}

fn created_json(value: Value) -> Response {
    (StatusCode::CREATED, Json(value)).into_response()
}

fn now_ms() -> i64 {
    super::now_unix_ms()
}

async fn health() -> Json<Value> {
    let has_ui = WebAssets::get("index.html").is_some();
    Json(json!({
        "status": "ok",
        "service": "strixd",
        "version": env!("CARGO_PKG_VERSION"),
        "embedded_ui": has_ui,
    }))
}

async fn doctor(State(state): State<GatewayState>) -> Response {
    // Short synchronous filesystem reads (the same reads the CLI
    // `doctor` command performs); acceptable on a management
    // endpoint and kept off `spawn_blocking` for M9 simplicity.
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default();
    let roots = &state.sysfs_roots;
    let report = strixd_sysfs::doctor(
        &roots.sys,
        &roots.dev,
        &roots.opt,
        &roots.proc_status,
        &roots.group,
        &path_dirs,
        state.config.tier_store.nvme_tier_dir.as_deref(),
    );
    Json(report).into_response()
}

async fn telemetry_stream(State(state): State<GatewayState>) -> Response {
    let interval = state.telemetry_interval;
    let sys_root = state.sysfs_roots.sys.clone();
    // `read_telemetry` is a short synchronous `sysfs` read per
    // tick; on a host without an AMD card it yields an all-`None`
    // snapshot, never a panic, so the stream simply ticks on.
    let stream = futures_util::stream::unfold((), move |()| {
        let sys_root = sys_root.clone();
        async move {
            tokio::time::sleep(interval).await;
            let snapshot = strixd_sysfs::read_telemetry(&sys_root);
            let payload = serde_json::to_string(&snapshot).unwrap_or_else(|_| "{}".to_string());
            let chunk = Bytes::from(format!("data: {payload}\n\n"));
            Some((
                Ok::<Bytes, Box<dyn std::error::Error + Send + Sync>>(chunk),
                (),
            ))
        }
    });
    let mut builder = Response::builder().status(StatusCode::OK);
    if let Some(headers) = builder.headers_mut() {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    builder.body(Body::from_stream(stream)).unwrap_or_else(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to build telemetry stream",
            "server_error",
            "stream_error",
        )
    })
}

async fn list_slots(State(state): State<GatewayState>) -> Response {
    json_array(state.backend.list_slots().await)
}

#[derive(Debug, Deserialize)]
struct PinRequest {
    pinned: bool,
}

async fn pin_slot(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    Json(request): Json<PinRequest>,
) -> Response {
    match state.backend.pin_slot(&id, request.pinned).await {
        Ok(true) => Json(json!({ "id": id, "pinned": request.pinned })).into_response(),
        Ok(false) => not_found(&format!("slot {id} not found")),
        Err(error) => backend_error(&error),
    }
}

async fn unload_slot(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    match state.backend.unload_slot(&id).await {
        Ok(true) => Json(json!({ "id": id, "unloaded": true })).into_response(),
        Ok(false) => not_found(&format!("slot {id} not found")),
        Err(error) => backend_error(&error),
    }
}

/// SSE stream of slot log lines: emits the current snapshot, then
/// polls the backend (adapter-funded interval) for new lines until
/// the client disconnects (stream drop cancels the unfold future).
/// Unknown slots 404 BEFORE the stream starts.
async fn slot_logs(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    let first = match state.backend.slot_logs(&id).await {
        Ok(lines) => lines,
        Err(error) => return backend_error(&error),
    };
    let initial = LogStreamState {
        backend: std::sync::Arc::clone(&state.backend),
        slot_id: id,
        seen: first.len(),
        pending: std::collections::VecDeque::from(first),
        poll_interval: state.telemetry_interval,
        done: false,
    };
    let stream =
        futures_util::stream::unfold(initial, |state| async move { pull_log_lines(state).await });
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        )
        .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    let _ = builder.headers_mut();
    builder.body(Body::from_stream(stream)).unwrap_or_else(|_| {
        backend_error(&GatewayError::InvalidConfig("invalid log stream".into()))
    })
}

struct LogStreamState {
    backend: std::sync::Arc<dyn crate::SlotBackend>,
    slot_id: String,
    seen: usize,
    pending: std::collections::VecDeque<String>,
    poll_interval: Duration,
    done: bool,
}

/// One SSE log frame: `data: {"slot_id":...,"line":...}`.
fn log_line_payload(slot_id: &str, line: &str) -> String {
    format!(
        "data: {}\n\n",
        serde_json::json!({"slot_id": slot_id, "line": line})
    )
}

async fn pull_log_lines(
    mut state: LogStreamState,
) -> Option<(
    Result<Bytes, Box<dyn std::error::Error + Send + Sync>>,
    LogStreamState,
)> {
    if state.done {
        return None;
    }
    if let Some(line) = state.pending.pop_front() {
        return Some((
            Ok(Bytes::from(log_line_payload(&state.slot_id, &line))),
            state,
        ));
    }
    if let Ok(lines) = state.backend.slot_logs(&state.slot_id).await {
        if lines.len() > state.seen {
            state.pending.extend(lines[state.seen..].iter().cloned());
            state.seen = lines.len();
            let line = state.pending.pop_front().expect("just extended");
            return Some((
                Ok(Bytes::from(log_line_payload(&state.slot_id, &line))),
                state,
            ));
        }
        // No new lines (or ring trimmed): emit heartbeat comment.
        tokio::time::sleep(state.poll_interval).await;
        return Some((Ok(Bytes::from(": keep-alive\n\n")), state));
    }
    state.done = true;
    None
}

async fn list_recipes(State(state): State<GatewayState>) -> Response {
    json_array(state.backend.recipes().await)
}

#[derive(Debug, Deserialize)]
struct RunnersQuery {
    channel: Option<String>,
    engine: Option<String>,
}

async fn list_runners(
    State(state): State<GatewayState>,
    Query(query): Query<RunnersQuery>,
) -> Response {
    if let Some(channel) = &query.channel
        && !matches!(channel.as_str(), "nightly" | "verified")
    {
        return bad_request("channel must be nightly or verified");
    }
    if let Some(engine) = &query.engine {
        let known = [
            Engine::Libosmos,
            Engine::ProjectMaya,
            Engine::Gufo,
            Engine::CrucibleStrixHalo,
            Engine::LlamaCpp,
        ];
        if !known.iter().any(|candidate| candidate.as_str() == engine) {
            return bad_request(&format!("unknown engine: {engine}"));
        }
    }
    let Some(url) = state.runners_url.clone() else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "runners registry not configured",
            "server_error",
            "runners_not_configured",
        );
    };
    let client = match RunnerRegistryClient::with_default_client() {
        Ok(client) => client,
        Err(error) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("runners client unavailable: {error}"),
                "server_error",
                "runners_unavailable",
            );
        }
    };
    let mut manifest = match client.fetch_manifest(&url).await {
        Ok(manifest) => manifest,
        Err(error) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                &format!("failed to fetch runners manifest: {error}"),
                "server_error",
                "runners_unavailable",
            );
        }
    };
    if let Some(engine) = &query.engine {
        manifest
            .runners
            .retain(|entry| entry.engine.as_str() == engine);
    }
    if let Some(channel) = &query.channel {
        manifest.runners.retain(|entry| match channel.as_str() {
            "verified" => entry.channels.verified.is_some(),
            _ => entry.channels.nightly.is_some(),
        });
    }
    let value = serde_json::to_value(&manifest).unwrap_or(Value::Null);
    Json(value).into_response()
}

async fn list_routes(State(state): State<GatewayState>) -> Response {
    json_array(state.routes_snapshot())
}

async fn get_route(State(state): State<GatewayState>, Path(alias): Path<String>) -> Response {
    match state.find_route(&alias) {
        Some(route) => {
            let value = serde_json::to_value(&route).unwrap_or(Value::Null);
            Json(value).into_response()
        }
        None => not_found(&format!("route {alias} not found")),
    }
}

#[derive(Debug, Deserialize)]
struct RouteRequest {
    alias: String,
    recipe_ids: Vec<String>,
}

async fn create_route(
    State(state): State<GatewayState>,
    Json(request): Json<RouteRequest>,
) -> Response {
    let route = Route {
        alias: request.alias,
        recipe_ids: request.recipe_ids,
    };
    if let Err(error) = route.validate() {
        return bad_request(&error.to_string());
    }
    if !state.insert_route(route.clone()) {
        return api_error(
            StatusCode::CONFLICT,
            &format!("route alias already exists: {}", route.alias),
            "invalid_request_error",
            "route_exists",
        );
    }
    // Keep the scheduler backend's registry in sync so the new
    // runtime route can actually proxy; state stays in-memory only.
    state.backend.add_route(route.clone()).await;
    let value = serde_json::to_value(&route).unwrap_or(Value::Null);
    created_json(value)
}

fn download_json(record: &DownloadRecord) -> Value {
    json!({
        "id": record.id,
        "recipe_id": record.recipe_id,
        "source": record.source,
        "dest_path": record.dest_path,
        "total_bytes": record.total_bytes,
        "downloaded_bytes": record.downloaded_bytes,
        "sha256": record.sha256,
        "state": record.state,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}

async fn list_downloads(State(state): State<GatewayState>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.list_downloads().await {
        Ok(records) => {
            let values: Vec<Value> = records.iter().map(download_json).collect();
            Json(Value::Array(values)).into_response()
        }
        Err(error) => store_failure(&error),
    }
}

#[derive(Debug, Deserialize)]
struct DownloadRequest {
    source: String,
    dest_path: Option<String>,
    sha256: Option<String>,
    tier: Option<String>,
    recipe_id: Option<String>,
}

async fn create_download(
    State(state): State<GatewayState>,
    Json(request): Json<DownloadRequest>,
) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    if request.source.trim().is_empty() {
        return bad_request("source must not be empty");
    }
    let tier = match request.tier.as_deref() {
        None | Some("model_dir") => ArtifactTier::ModelDir,
        Some("nvme_tier_dir") => ArtifactTier::NvmeTierDir,
        Some(other) => {
            return bad_request(&format!(
                "tier must be model_dir or nvme_tier_dir, got {other}"
            ));
        }
    };
    if let Some(dest_path) = &request.dest_path {
        let plain_name = !dest_path.trim().is_empty()
            && !dest_path.contains('/')
            && !dest_path.contains('\\')
            && dest_path != "."
            && dest_path != "..";
        if !plain_name {
            return bad_request("dest_path must be a plain file name inside the Tier Store root");
        }
    }
    let download_url = if request.source.starts_with("hf://") {
        match hf_resolve_url(&request.source) {
            Ok(url) => url,
            Err(error) => return bad_request(&format!("invalid hf source: {error}")),
        }
    } else {
        request.source.clone()
    };
    let manager = TierStoreManager::new(state.config.tier_store.clone());
    // Explicit dest_path resolves LITERALLY (`model.gguf@v2` stays
    // `model.gguf@v2`); source-name parsing (incl. `@revision`
    // stripping) applies only when dest_path is absent.
    let dest_result = if let Some(file_name) = &request.dest_path {
        manager.resolve_literal(tier, file_name)
    } else {
        let artifact = RecipeArtifact {
            kind: "weights".to_string(),
            tier,
            source: request.source.clone(),
            revision: None,
            sha256: request.sha256.clone(),
        };
        manager.resolve(&artifact)
    };
    let dest = match dest_result {
        Ok(dest) => dest,
        Err(strixd_runtime::RuntimeError::TierNotConfigured) => {
            return api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "nvme_tier_dir is not configured in the Tier Store",
                "server_error",
                "tier_not_configured",
            );
        }
        Err(error) => return bad_request(&format!("invalid download destination: {error}")),
    };
    let stamp = now_ms();
    let draft = DownloadRecord {
        id: new_record_id(),
        recipe_id: request.recipe_id.clone(),
        source: request.source.clone(),
        dest_path: dest.display().to_string(),
        total_bytes: None,
        downloaded_bytes: 0,
        sha256: request.sha256.clone(),
        state: "pending".to_string(),
        created_at: stamp,
        updated_at: stamp,
    };
    if let Err(error) = store.insert_download(&draft).await {
        return store_failure(&error);
    }
    // Fire-and-forget kick-off: the `downloads` row is the source
    // of truth (pending -> downloading -> complete/failed, written
    // by the downloader with the draft). The handler returns the
    // pending row immediately.
    let sha256 = request.sha256.clone();
    let response_record = draft.clone();
    tokio::spawn(async move {
        if let Err(message) =
            download_to_tier(&store, draft.clone(), download_url, dest, sha256).await
        {
            // Settle preflight failures (e.g. DestinationBusy) on the
            // draft row — EXCEPT PublishPersistFailed, where bytes
            // were already published and the row must not be failed.
            if !message.starts_with("published bytes but completion persistence failed")
                && let Ok(Some(mut record)) = store.get_download(&draft.id).await
                && record.state == "pending"
            {
                record.state = "failed".to_string();
                record.updated_at = now_ms();
                let _ = store.update_download(&record).await;
            }
        }
    });
    created_json(download_json(&response_record))
}

async fn download_to_tier(
    store: &Store,
    draft: DownloadRecord,
    url: String,
    dest: PathBuf,
    sha256: Option<String>,
) -> Result<(), String> {
    let downloader = match Downloader::with_default_client() {
        Ok(downloader) => downloader,
        Err(error) => {
            if let Ok(Some(mut record)) = store.get_download(&draft.id).await {
                record.state = "failed".to_string();
                record.updated_at = now_ms();
                let _ = store.update_download(&record).await;
            }
            return Err(error.to_string());
        }
    };
    let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
    downloader
        .download(&url, &dest, sha256, progress_tx, Some((store, draft)))
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn chat_json(record: &ChatRecord) -> Value {
    json!({
        "id": record.id,
        "title": record.title,
        "route_alias": record.route_alias,
        "recipe_id": record.recipe_id,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}

fn message_json(record: &ChatMessageRecord) -> Value {
    json!({
        "id": record.id,
        "chat_id": record.chat_id,
        "role": record.role,
        "content": record.content,
        "created_at": record.created_at,
    })
}

fn prompt_json(record: &PromptRecord) -> Value {
    json!({
        "id": record.id,
        "title": record.title,
        "body": record.body,
        "system_prompt": record.system_prompt,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}

fn benchmark_json(record: &BenchmarkRecord) -> Value {
    json!({
        "id": record.id,
        "recipe_id": record.recipe_id,
        "route": record.route,
        "engine": record.engine,
        "ttft_ms": record.ttft_ms,
        "prefill_tok_s": record.prefill_tok_s,
        "decode_tok_s": record.decode_tok_s,
        "peak_gtt_bytes": record.peak_gtt_bytes,
        "peak_vram_bytes": record.peak_vram_bytes,
        "created_at": record.created_at,
        "notes": record.notes,
        "report_json": record.report_json,
    })
}

#[derive(Debug, Deserialize)]
struct CreateChatRequest {
    title: Option<String>,
    route_alias: Option<String>,
    recipe_id: Option<String>,
}

async fn list_chats(State(state): State<GatewayState>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.list_chats().await {
        Ok(records) => {
            let values: Vec<Value> = records.iter().map(chat_json).collect();
            Json(Value::Array(values)).into_response()
        }
        Err(error) => store_failure(&error),
    }
}

async fn create_chat(
    State(state): State<GatewayState>,
    Json(request): Json<CreateChatRequest>,
) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    let stamp = now_ms();
    let title = request
        .title
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| "Untitled chat".to_string());
    let record = ChatRecord {
        id: new_record_id(),
        title,
        route_alias: request.route_alias,
        recipe_id: request.recipe_id,
        created_at: stamp,
        updated_at: stamp,
    };
    match store.insert_chat(&record).await {
        Ok(inserted) => created_json(chat_json(&inserted)),
        Err(error) => store_failure(&error),
    }
}

async fn get_chat(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.get_chat(&id).await {
        Ok(Some(record)) => Json(chat_json(&record)).into_response(),
        Ok(None) => not_found(&format!("chat {id} not found")),
        Err(error) => store_failure(&error),
    }
}

async fn delete_chat(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.delete_chat(&id).await {
        Ok(true) => Json(json!({ "id": id, "deleted": true })).into_response(),
        Ok(false) => not_found(&format!("chat {id} not found")),
        Err(error) => store_failure(&error),
    }
}

async fn list_messages(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.get_chat(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found(&format!("chat {id} not found")),
        Err(error) => return store_failure(&error),
    }
    match store.list_chat_messages(&id).await {
        Ok(records) => {
            let values: Vec<Value> = records.iter().map(message_json).collect();
            Json(Value::Array(values)).into_response()
        }
        Err(error) => store_failure(&error),
    }
}

#[derive(Debug, Deserialize)]
struct CreateMessageRequest {
    role: String,
    content: String,
}

async fn create_message(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    Json(request): Json<CreateMessageRequest>,
) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    if request.role.trim().is_empty() || request.content.trim().is_empty() {
        return bad_request("role and content must not be empty");
    }
    let record = ChatMessageRecord {
        id: new_record_id(),
        chat_id: id,
        role: request.role,
        content: request.content,
        created_at: now_ms(),
    };
    // No existence pre-check: the store foreign key rejects a
    // message for a missing chat, mapped to `400` by
    // `store_failure` (documented M9 behavior).
    match store.insert_chat_message(&record).await {
        Ok(inserted) => created_json(message_json(&inserted)),
        Err(error) => store_failure(&error),
    }
}

#[derive(Debug, Deserialize)]
struct CreatePromptRequest {
    title: String,
    body: String,
    system_prompt: Option<String>,
}

async fn list_prompts(State(state): State<GatewayState>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.list_prompts().await {
        Ok(records) => {
            let values: Vec<Value> = records.iter().map(prompt_json).collect();
            Json(Value::Array(values)).into_response()
        }
        Err(error) => store_failure(&error),
    }
}

async fn create_prompt(
    State(state): State<GatewayState>,
    Json(request): Json<CreatePromptRequest>,
) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    if request.title.trim().is_empty() || request.body.trim().is_empty() {
        return bad_request("title and body must not be empty");
    }
    let stamp = now_ms();
    let record = PromptRecord {
        id: new_record_id(),
        title: request.title,
        body: request.body,
        system_prompt: request.system_prompt,
        created_at: stamp,
        updated_at: stamp,
    };
    match store.insert_prompt(&record).await {
        Ok(inserted) => created_json(prompt_json(&inserted)),
        Err(error) => store_failure(&error),
    }
}

async fn get_prompt(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.get_prompt(&id).await {
        Ok(Some(record)) => Json(prompt_json(&record)).into_response(),
        Ok(None) => not_found(&format!("prompt {id} not found")),
        Err(error) => store_failure(&error),
    }
}

#[derive(Debug, Deserialize)]
struct UpdatePromptRequest {
    title: Option<String>,
    body: Option<String>,
    system_prompt: Option<String>,
}

async fn update_prompt(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    Json(request): Json<UpdatePromptRequest>,
) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    // Single atomic merge UPDATE: only present fields change, in
    // SQL — overlapping edits to different fields cannot revert
    // each other (no read-modify-write of the whole row).
    if let Some(title) = &request.title
        && title.trim().is_empty()
    {
        return bad_request("title must not be empty");
    }
    if let Some(body) = &request.body
        && body.trim().is_empty()
    {
        return bad_request("body must not be empty");
    }
    match store
        .merge_prompt_fields(
            &id,
            request.title.as_deref(),
            request.body.as_deref(),
            request.system_prompt.as_deref(),
            now_ms(),
        )
        .await
    {
        Ok(true) => match store.get_prompt(&id).await {
            Ok(Some(record)) => Json(prompt_json(&record)).into_response(),
            Ok(None) => not_found(&format!("prompt {id} not found")),
            Err(error) => store_failure(&error),
        },
        Ok(false) => not_found(&format!("prompt {id} not found")),
        Err(error) => store_failure(&error),
    }
}

async fn delete_prompt(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.delete_prompt(&id).await {
        Ok(true) => Json(json!({ "id": id, "deleted": true })).into_response(),
        Ok(false) => not_found(&format!("prompt {id} not found")),
        Err(error) => store_failure(&error),
    }
}

#[derive(Debug, Deserialize)]
struct CreateBenchmarkRequest {
    recipe_id: Option<String>,
    route: Option<String>,
    engine: String,
    ttft_ms: Option<f64>,
    prefill_tok_s: Option<f64>,
    decode_tok_s: Option<f64>,
    peak_gtt_bytes: Option<i64>,
    peak_vram_bytes: Option<i64>,
    notes: Option<String>,
    report_json: Option<Value>,
}

async fn list_benchmarks(State(state): State<GatewayState>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.list_benchmarks().await {
        Ok(records) => {
            let values: Vec<Value> = records.iter().map(benchmark_json).collect();
            Json(Value::Array(values)).into_response()
        }
        Err(error) => store_failure(&error),
    }
}

async fn create_benchmark(
    State(state): State<GatewayState>,
    Json(request): Json<CreateBenchmarkRequest>,
) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    if request.engine.trim().is_empty() {
        return bad_request("engine must not be empty");
    }
    // Non-finite measurements never reach the store (a raw `NaN`
    // literal is invalid JSON and fails body parsing with `400`
    // before this point); the store re-checks `NaN` as a backstop
    // and its error maps to `400` in `store_failure`.
    for (field, value) in [
        ("ttft_ms", request.ttft_ms),
        ("prefill_tok_s", request.prefill_tok_s),
        ("decode_tok_s", request.decode_tok_s),
    ] {
        if value.is_some_and(|measurement| !measurement.is_finite()) {
            return bad_request(&format!("{field} must be finite"));
        }
    }
    if request.peak_gtt_bytes.is_some_and(|bytes| bytes < 0)
        || request.peak_vram_bytes.is_some_and(|bytes| bytes < 0)
    {
        return bad_request("peak byte counts must not be negative");
    }
    let report_json = request.report_json.as_ref().map(|value| match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    });
    let report_json = report_json.filter(|text| !text.is_empty());
    let record = BenchmarkRecord {
        id: new_record_id(),
        recipe_id: request.recipe_id,
        route: request.route,
        engine: request.engine,
        ttft_ms: request.ttft_ms,
        prefill_tok_s: request.prefill_tok_s,
        decode_tok_s: request.decode_tok_s,
        peak_gtt_bytes: request.peak_gtt_bytes,
        peak_vram_bytes: request.peak_vram_bytes,
        created_at: now_ms(),
        notes: request.notes,
        report_json,
    };
    match store.insert_benchmark(&record).await {
        Ok(inserted) => created_json(benchmark_json(&inserted)),
        Err(error) => store_failure(&error),
    }
}

async fn get_benchmark(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.get_benchmark(&id).await {
        Ok(Some(record)) => Json(benchmark_json(&record)).into_response(),
        Ok(None) => not_found(&format!("benchmark {id} not found")),
        Err(error) => store_failure(&error),
    }
}

async fn delete_benchmark(State(state): State<GatewayState>, Path(id): Path<String>) -> Response {
    let store = match require_store(&state) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.delete_benchmark(&id).await {
        Ok(true) => Json(json!({ "id": id, "deleted": true })).into_response(),
        Ok(false) => not_found(&format!("benchmark {id} not found")),
        Err(error) => store_failure(&error),
    }
}

/// SPA fallback for unmatched routes: embedded assets under
/// `/assets/` serve their file (missing assets are a JSON `404`,
/// never the index), `/api/*` and `/v1/*` unknowns are a JSON
/// `404`, and every other `GET` serves `index.html`.
pub(crate) async fn spa_fallback(method: Method, uri: Uri) -> Response {
    let path = uri.path();
    if path == "/api" || path.starts_with("/api/") || path == "/v1" || path.starts_with("/v1/") {
        return not_found(&format!("no such route: {path}"));
    }
    if method != Method::GET {
        return not_found(&format!("no such route: {path}"));
    }
    if let Some(asset_path) = path.strip_prefix("/assets/") {
        return serve_asset(asset_path);
    }
    serve_index()
}

fn serve_index() -> Response {
    match WebAssets::get("index.html") {
        Some(file) => {
            let mut builder = Response::builder().status(StatusCode::OK);
            if let Some(headers) = builder.headers_mut() {
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/html; charset=utf-8"),
                );
            }
            builder
                .body(Body::from(file.data.into_owned()))
                .unwrap_or_else(|_| {
                    api_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "failed to build index response",
                        "server_error",
                        "spa_error",
                    )
                })
        }
        None => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "embedded WebUI assets are not available (web/dist was not built)",
            "server_error",
            "embedded_ui_missing",
        ),
    }
}

fn serve_asset(asset_path: &str) -> Response {
    let key = format!("assets/{asset_path}");
    match WebAssets::get(&key) {
        Some(file) => {
            let mut builder = Response::builder().status(StatusCode::OK);
            if let Some(headers) = builder.headers_mut() {
                headers.insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static(mime_type_for(asset_path)),
                );
            }
            builder
                .body(Body::from(file.data.into_owned()))
                .unwrap_or_else(|_| {
                    api_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "failed to build asset response",
                        "server_error",
                        "spa_error",
                    )
                })
        }
        None => not_found(&format!("asset not found: {key}")),
    }
}

fn mime_type_for(path: &str) -> &'static str {
    let extension = path
        .rsplit('.')
        .next()
        .filter(|extension| !extension.contains('/'));
    match extension {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("txt") => "text/plain; charset=utf-8",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}
