//! Shared integration-test harness for the gateway suites.
//!
//! Both `gateway.rs` (M7 `OpenAI` proxy/auth) and `anthropic.rs` (M8
//! `/v1/messages`) exercise the real gateway against a mock `TCP`
//! upstream. The server plumbing — accepting connections, parsing
//! requests, capturing them, and writing responses (including the
//! held-tail SSE release gate) — lives here exactly once. Each suite
//! keeps only its response-selection policy (`MockResponder`) and
//! its fixtures, so behavior under test is unchanged.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use strixd_core::{
    ApiKeyConfig, ArtifactTier, Assignment, EffectiveTune, Engine, FootprintSource, Recipe,
    RecipeArtifact, RecipeMemory, Route, Slot, SlotBreakerState,
};
use strixd_gateway::{GatewayState, SlotBackend, UpstreamTarget};
use strixd_runtime::{
    AdapterFactory, EngineAdapter, LaunchCommand, LaunchRequest, ReadinessProbeKind, RuntimeError,
    SlotLogSnapshot,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Captured {
    pub method: String,
    pub path: String,
    pub body: Vec<u8>,
    pub headers: std::collections::HashMap<String, String>,
}

#[allow(dead_code)]
pub struct MockUpstream {
    pub addr: SocketAddr,
    captured: Arc<Mutex<Vec<Captured>>>,
    release: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    handle: tokio::task::JoinHandle<()>,
}

/// Chooses the `(status, content_type, body)` an upstream request
/// receives. Implementations inspect the captured request (path and
/// decoded JSON body) — the shared server never decides responses.
#[allow(dead_code)]
pub trait MockResponder: Send + Sync + 'static {
    fn respond(&self, request: &Captured) -> (u16, &'static str, Vec<u8>);
}

/// A responder closure, for suites whose policy is a simple match.
#[allow(dead_code)]
pub struct FnResponder<F>
where
    F: Fn(&Captured, &Value) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
{
    inner: F,
}

impl<F> FnResponder<F>
where
    F: Fn(&Captured, &Value) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
{
    #[allow(dead_code)]
    pub fn new(inner: F) -> Self {
        Self { inner }
    }
}

impl<F> MockResponder for FnResponder<F>
where
    F: Fn(&Captured, &Value) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
{
    fn respond(&self, request: &Captured) -> (u16, &'static str, Vec<u8>) {
        let parsed: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        (self.inner)(request, &parsed)
    }
}

#[allow(dead_code)]
async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<Captured> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                if buf.len() > 64 * 1024 {
                    return None;
                }
            }
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = std::collections::HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    body.truncate(content_length);
    Some(Captured {
        method,
        path,
        body,
        headers,
    })
}

#[allow(dead_code)]
pub async fn spawn_mock<R>(responder: R) -> MockUpstream
where
    R: MockResponder,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock upstream");
    let addr = listener.local_addr().expect("mock addr");
    let captured: Arc<Mutex<Vec<Captured>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_loop = Arc::clone(&captured);
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let release: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>> =
        Arc::new(Mutex::new(Some(release_tx)));
    let release_rx = Arc::new(Mutex::new(Some(release_rx)));
    let responder = Arc::new(responder);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let captured_conn = Arc::clone(&captured_loop);
            let release_conn = Arc::clone(&release_rx);
            let responder_conn = Arc::clone(&responder);
            tokio::spawn(async move {
                let Some(request) = read_request(&mut socket).await else {
                    return;
                };
                let (status, content_type, body) = responder_conn.respond(&request);
                captured_conn.lock().expect("captured lock").push(request);
                let status_text = match status {
                    200 => "OK",
                    429 => "Too Many Requests",
                    _ => "Error",
                };
                let head = format!(
                    "HTTP/1.1 {status} {status_text}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                if content_type.contains("text/event-stream") && body.len() > 16 {
                    // Hold the tail behind an explicit release signal:
                    // the client must observe a complete first frame
                    // BEFORE the mock sends the rest (no timing races,
                    // no chunk-boundary assumptions).
                    let mid = body.len() / 2;
                    let _ = socket.write_all(&body[..mid]).await;
                    let _ = socket.flush().await;
                    let receiver = release_conn.lock().expect("release lock").take();
                    if let Some(receiver) = receiver {
                        let _ = receiver.await;
                    }
                    let _ = socket.write_all(&body[mid..]).await;
                } else {
                    let _ = socket.write_all(&body).await;
                }
                let _ = socket.flush().await;
            });
        }
    });
    MockUpstream {
        addr,
        captured,
        release,
        handle,
    }
}

#[allow(dead_code)]
impl MockUpstream {
    /// Releases a held SSE tail (one-shot; later calls are no-ops).
    pub fn release_stream(&self) {
        if let Some(sender) = self.release.lock().expect("release lock").take() {
            let _ = sender.send(());
        }
    }

    pub fn stop(self) {
        self.handle.abort();
    }

    pub fn captured(&self) -> Vec<Captured> {
        self.captured.lock().expect("captured lock").clone()
    }
}

#[allow(dead_code)]
pub struct MockBackend {
    target: Option<UpstreamTarget>,
    error: Option<String>,
    /// When set, `ensure_loaded` refuses with a typed crash-loop
    /// error (S-03) instead of a backend string.
    crash_looping: Option<(String, u64)>,
    /// When set, `ensure_loaded` refuses with the typed not-ready
    /// error for `slot_id` (S-04 Warming predicate seam).
    not_ready: Option<String>,
    /// Live-slot fixtures; interior mutex so pin/unload through
    /// the backend trait are visible to later list calls.
    slots: Arc<Mutex<Vec<Slot>>>,
    logs: Vec<String>,
    recipes: Vec<Recipe>,
    /// Optional effective-tune fixture returned by `effective_tune` (S-27).
    effective_tune: Option<EffectiveTune>,
    /// Assignments passed to `validate_assignment` (S-26 route
    /// creation binding seam).
    validated_assignments: Arc<Mutex<Vec<Assignment>>>,
    /// When set, `validate_assignment` refuses with this message.
    validate_error: Option<String>,
    /// Registered routes (`add_route`/`remove_route` seam,
    /// finding 20 regression): alias -> route, insertion order
    /// irrelevant (assertions read by alias).
    routes: Arc<Mutex<std::collections::HashMap<String, Route>>>,
    /// When set, `add_route` waits on this gate before
    /// registering (deterministic delayed-registration tests).
    add_gate: Arc<Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    /// Tombstone fixtures returned by `tombstones` (S-05).
    tombstones: Vec<strixd_core::SlotTombstone>,
    /// Breaker fixtures returned by `crash_loop_states` (S-77).
    crash_loop_states: Vec<SlotBreakerState>,
    /// Assignment fixtures returned by `list_assignments`.
    assignments: Vec<Assignment>,
    /// Fixed in-flight count fragment (MB-06 unload guard tests).
    in_use: Option<u32>,
    /// Aliases passed to `ensure_loaded` in call order (startup restore tests).
    ensure_calls: Arc<Mutex<Vec<String>>>,
    /// Per-alias `ensure_loaded` overrides for route failover tests.
    ensure_targets: Arc<Mutex<std::collections::HashMap<String, UpstreamTarget>>>,
    ensure_errors: Arc<Mutex<std::collections::HashMap<String, String>>>,
    ensure_crash_loops: Arc<Mutex<std::collections::HashMap<String, (String, u64)>>>,
}

#[allow(dead_code)]
impl MockBackend {
    /// Overrides the target's S-30 admission cap for handler tests.
    #[allow(dead_code)]
    pub fn with_max_inflight(mut self, max_inflight: Option<u32>) -> Self {
        if let Some(target) = &mut self.target {
            target.max_inflight = max_inflight;
        }
        self
    }

    pub fn new(mock: &MockUpstream, engine: Engine) -> Self {
        Self {
            target: Some(UpstreamTarget {
                base_url: format!("http://127.0.0.1:{}", mock.addr.port()),
                engine,
                slot_id: "mock-slot".to_string(),
                max_inflight: None,
            }),
            error: None,
            crash_looping: None,
            not_ready: None,
            slots: Arc::new(Mutex::new(Vec::new())),
            logs: Vec::new(),
            recipes: Vec::new(),
            effective_tune: None,
            validated_assignments: Arc::new(Mutex::new(Vec::new())),
            validate_error: None,
            routes: Arc::new(Mutex::new(std::collections::HashMap::new())),
            add_gate: Arc::new(Mutex::new(None)),
            tombstones: Vec::new(),
            crash_loop_states: Vec::new(),
            assignments: Vec::new(),
            in_use: None,
            ensure_calls: Arc::new(Mutex::new(Vec::new())),
            ensure_targets: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ensure_errors: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ensure_crash_loops: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Overrides `ensure_loaded(alias)` to return `target`.
    #[must_use]
    pub fn with_ensure_target(self, alias: &str, target: UpstreamTarget) -> Self {
        self.ensure_targets
            .lock()
            .expect("ensure targets lock")
            .insert(alias.to_string(), target);
        self
    }

    /// Overrides `ensure_loaded(alias)` to fail with a backend error.
    #[must_use]
    pub fn with_ensure_error(self, alias: &str, message: &str) -> Self {
        self.ensure_errors
            .lock()
            .expect("ensure errors lock")
            .insert(alias.to_string(), message.to_string());
        self
    }

    /// Overrides `ensure_loaded(alias)` to be refused by the crash-loop
    /// breaker.
    #[must_use]
    pub fn with_ensure_crash_looping(
        self,
        alias: &str,
        slot_id: &str,
        retry_after_secs: u64,
    ) -> Self {
        self.ensure_crash_loops
            .lock()
            .expect("ensure crash loops lock")
            .insert(alias.to_string(), (slot_id.to_string(), retry_after_secs));
        self
    }

    pub fn with_target(base_url: String, engine: Engine) -> Self {
        Self {
            target: Some(UpstreamTarget {
                base_url,
                engine,
                slot_id: "mock-slot".to_string(),
                max_inflight: None,
            }),
            error: None,
            crash_looping: None,
            not_ready: None,
            slots: Arc::new(Mutex::new(Vec::new())),
            logs: Vec::new(),
            recipes: Vec::new(),
            effective_tune: None,
            validated_assignments: Arc::new(Mutex::new(Vec::new())),
            validate_error: None,
            routes: Arc::new(Mutex::new(std::collections::HashMap::new())),
            add_gate: Arc::new(Mutex::new(None)),
            tombstones: Vec::new(),
            crash_loop_states: Vec::new(),
            assignments: Vec::new(),
            in_use: None,
            ensure_calls: Arc::new(Mutex::new(Vec::new())),
            ensure_targets: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ensure_errors: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ensure_crash_loops: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    pub fn failing(error: &str) -> Self {
        Self {
            target: None,
            error: Some(error.to_string()),
            crash_looping: None,
            not_ready: None,
            slots: Arc::new(Mutex::new(Vec::new())),
            logs: Vec::new(),
            recipes: Vec::new(),
            effective_tune: None,
            validated_assignments: Arc::new(Mutex::new(Vec::new())),
            validate_error: None,
            routes: Arc::new(Mutex::new(std::collections::HashMap::new())),
            add_gate: Arc::new(Mutex::new(None)),
            tombstones: Vec::new(),
            crash_loop_states: Vec::new(),
            assignments: Vec::new(),
            in_use: None,
            ensure_calls: Arc::new(Mutex::new(Vec::new())),
            ensure_targets: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ensure_errors: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ensure_crash_loops: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Backend whose loads are refused by the crash-loop breaker
    /// (S-03): `ensure_loaded` returns the typed `CrashLooping`
    /// error for `slot_id` with the given `retry_after_secs`.
    pub fn crash_looping(slot_id: &str, retry_after_secs: u64) -> Self {
        Self {
            target: None,
            error: None,
            crash_looping: Some((slot_id.to_string(), retry_after_secs)),
            not_ready: None,
            slots: Arc::new(Mutex::new(Vec::new())),
            logs: Vec::new(),
            recipes: Vec::new(),
            effective_tune: None,
            validated_assignments: Arc::new(Mutex::new(Vec::new())),
            validate_error: None,
            routes: Arc::new(Mutex::new(std::collections::HashMap::new())),
            add_gate: Arc::new(Mutex::new(None)),
            tombstones: Vec::new(),
            crash_loop_states: Vec::new(),
            assignments: Vec::new(),
            in_use: None,
            ensure_calls: Arc::new(Mutex::new(Vec::new())),
            ensure_targets: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ensure_errors: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ensure_crash_loops: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    pub fn empty() -> Self {
        Self {
            target: None,
            error: None,
            crash_looping: None,
            not_ready: None,
            slots: Arc::new(Mutex::new(Vec::new())),
            logs: Vec::new(),
            recipes: Vec::new(),
            effective_tune: None,
            validated_assignments: Arc::new(Mutex::new(Vec::new())),
            validate_error: None,
            routes: Arc::new(Mutex::new(std::collections::HashMap::new())),
            add_gate: Arc::new(Mutex::new(None)),
            tombstones: Vec::new(),
            crash_loop_states: Vec::new(),
            assignments: Vec::new(),
            in_use: None,
            ensure_calls: Arc::new(Mutex::new(Vec::new())),
            ensure_targets: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ensure_errors: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ensure_crash_loops: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Backend whose loads refuse with the typed not-ready error
    /// (S-04): the slot is still warming per the scheduler
    /// predicate, so dispatch is refused before any upstream call.
    pub fn not_ready(slot_id: &str) -> Self {
        Self {
            target: None,
            error: None,
            crash_looping: None,
            not_ready: Some(slot_id.to_string()),
            slots: Arc::new(Mutex::new(Vec::new())),
            logs: Vec::new(),
            recipes: Vec::new(),
            effective_tune: None,
            validated_assignments: Arc::new(Mutex::new(Vec::new())),
            validate_error: None,
            routes: Arc::new(Mutex::new(std::collections::HashMap::new())),
            add_gate: Arc::new(Mutex::new(None)),
            tombstones: Vec::new(),
            crash_loop_states: Vec::new(),
            assignments: Vec::new(),
            in_use: None,
            ensure_calls: Arc::new(Mutex::new(Vec::new())),
            ensure_targets: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ensure_errors: Arc::new(Mutex::new(std::collections::HashMap::new())),
            ensure_crash_loops: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Sets the live-slot fixtures returned by `list_slots`.
    #[must_use]
    pub fn with_slots(mut self, slots: Vec<Slot>) -> Self {
        self.slots = Arc::new(Mutex::new(slots));
        self
    }

    /// Sets the tombstone fixtures returned by `tombstones` (S-05).
    #[must_use]
    pub fn with_tombstones(mut self, tombstones: Vec<strixd_core::SlotTombstone>) -> Self {
        self.tombstones = tombstones;
        self
    }

    /// Sets the breaker fixtures returned by `crash_loop_states` (S-77).
    pub fn with_crash_loop_states(mut self, states: Vec<SlotBreakerState>) -> Self {
        self.crash_loop_states = states;
        self
    }

    /// Sets the log lines returned by `slot_logs`.
    #[must_use]
    pub fn with_logs(mut self, logs: Vec<String>) -> Self {
        self.logs = logs;
        self
    }

    /// Gates the NEXT `add_route` call: it awaits `rx` before
    /// registering (finding 20 delayed-registration test). The
    /// gate is consumed by that one call.
    #[must_use]
    pub fn with_add_gate(mut self, rx: tokio::sync::oneshot::Receiver<()>) -> Self {
        self.add_gate = Arc::new(Mutex::new(Some(rx)));
        self
    }

    /// Snapshot of registered routes by alias (assertions).
    pub fn registered_routes(&self) -> std::collections::HashMap<String, Route> {
        self.routes.lock().expect("routes lock").clone()
    }

    /// Sets the `Recipe`s returned by `recipes`.
    #[must_use]
    pub fn with_recipes(mut self, recipes: Vec<Recipe>) -> Self {
        self.recipes = recipes;
        self
    }

    /// Sets the effective tune returned by `effective_tune` (S-27).
    #[must_use]
    pub fn with_effective_tune(mut self, effective_tune: EffectiveTune) -> Self {
        self.effective_tune = Some(effective_tune);
        self
    }

    /// Refuses `validate_assignment` with this message (S-26).
    #[must_use]
    pub fn with_validate_error(mut self, error: &str) -> Self {
        self.validate_error = Some(error.to_string());
        self
    }

    /// Sets the assignment fixtures returned by `list_assignments`.
    #[must_use]
    pub fn with_assignments(mut self, assignments: Vec<Assignment>) -> Self {
        self.assignments = assignments;
        self
    }

    /// Sets a fixed in-flight count returned by `in_use_count`.
    #[must_use]
    pub fn with_in_use(mut self, count: u32) -> Self {
        self.in_use = Some(count);
        self
    }

    /// Aliases passed to `ensure_loaded` so far, in call order.
    pub fn ensure_calls(&self) -> Vec<String> {
        self.ensure_calls.lock().expect("ensure calls lock").clone()
    }

    /// Assignments recorded by `validate_assignment`.
    pub fn validated_assignments(&self) -> Vec<Assignment> {
        self.validated_assignments
            .lock()
            .expect("validated assignments lock")
            .clone()
    }
}

#[allow(dead_code)]
type BackendFuture<T> = Pin<Box<dyn std::future::Future<Output = T> + Send>>;

impl SlotBackend for MockBackend {
    fn ensure_loaded(
        &self,
        alias: &str,
    ) -> BackendFuture<Result<UpstreamTarget, strixd_gateway::GatewayError>> {
        let target = self.target.clone();
        let error = self.error.clone();
        let crash_looping = self.crash_looping.clone();
        let not_ready = self.not_ready.clone();
        let calls = Arc::clone(&self.ensure_calls);
        let ensure_targets = Arc::clone(&self.ensure_targets);
        let ensure_errors = Arc::clone(&self.ensure_errors);
        let ensure_crash_loops = Arc::clone(&self.ensure_crash_loops);
        let alias = alias.to_string();
        Box::pin(async move {
            calls.lock().expect("ensure calls lock").push(alias.clone());
            if let Some(target) = ensure_targets
                .lock()
                .expect("ensure targets lock")
                .get(&alias)
                .cloned()
            {
                return Ok(target);
            }
            if let Some(message) = ensure_errors
                .lock()
                .expect("ensure errors lock")
                .get(&alias)
                .cloned()
            {
                return Err(strixd_gateway::GatewayError::Backend(message));
            }
            if let Some((slot_id, retry_after_secs)) = ensure_crash_loops
                .lock()
                .expect("ensure crash loops lock")
                .get(&alias)
                .cloned()
            {
                return Err(strixd_gateway::GatewayError::CrashLooping {
                    slot_id,
                    retry_after_secs,
                });
            }
            if let Some((slot_id, retry_after_secs)) = crash_looping {
                return Err(strixd_gateway::GatewayError::CrashLooping {
                    slot_id,
                    retry_after_secs,
                });
            }
            if let Some(slot_id) = not_ready {
                return Err(strixd_gateway::GatewayError::SlotNotReady { slot_id });
            }
            if let Some(error) = error {
                return Err(strixd_gateway::GatewayError::Backend(error));
            }
            target.ok_or_else(|| strixd_gateway::GatewayError::Backend("no target".to_string()))
        })
    }

    fn touch(&self, _alias: &str) -> BackendFuture<()> {
        Box::pin(async {})
    }

    fn loaded_target(
        &self,
        _alias: &str,
    ) -> BackendFuture<Result<Option<UpstreamTarget>, strixd_gateway::GatewayError>> {
        let target = self.target.clone();
        Box::pin(async move { Ok(target) })
    }

    fn list_slots(&self) -> BackendFuture<Vec<Slot>> {
        let slots = Arc::clone(&self.slots);
        Box::pin(async move { slots.lock().expect("slots lock").clone() })
    }

    fn tombstones(&self) -> BackendFuture<Vec<strixd_core::SlotTombstone>> {
        let tombstones = self.tombstones.clone();
        Box::pin(async move { tombstones })
    }

    fn crash_loop_states(&self) -> BackendFuture<Vec<SlotBreakerState>> {
        let states = self.crash_loop_states.clone();
        Box::pin(async move { states })
    }

    fn pin_slot(
        &self,
        slot_id: &str,
        pinned: bool,
    ) -> BackendFuture<Result<bool, strixd_gateway::GatewayError>> {
        let slots = Arc::clone(&self.slots);
        let slot_id = slot_id.to_string();
        Box::pin(async move {
            let mut slots = slots.lock().expect("slots lock");
            match slots.iter_mut().find(|slot| slot.id == slot_id) {
                Some(slot) => {
                    slot.pinned = pinned;
                    Ok(true)
                }
                None => Ok(false),
            }
        })
    }

    fn unload_slot(
        &self,
        slot_id: &str,
    ) -> BackendFuture<Result<bool, strixd_gateway::GatewayError>> {
        let slots = Arc::clone(&self.slots);
        let slot_id = slot_id.to_string();
        Box::pin(async move {
            let mut slots = slots.lock().expect("slots lock");
            match slots.iter().position(|slot| slot.id == slot_id) {
                Some(index) => {
                    slots.remove(index);
                    Ok(true)
                }
                None => Ok(false),
            }
        })
    }

    fn slot_logs(
        &self,
        slot_id: &str,
    ) -> BackendFuture<Result<Vec<String>, strixd_gateway::GatewayError>> {
        let slots = Arc::clone(&self.slots);
        let logs = self.logs.clone();
        let slot_id = slot_id.to_string();
        Box::pin(async move {
            let slots = slots.lock().expect("slots lock");
            if !slots.iter().any(|slot| slot.id == slot_id) {
                return Err(strixd_gateway::GatewayError::SlotNotFound(slot_id));
            }
            Ok(logs)
        })
    }

    fn slot_log_snapshot(
        &self,
        slot_id: &str,
    ) -> BackendFuture<Result<SlotLogSnapshot, strixd_gateway::GatewayError>> {
        let slots = Arc::clone(&self.slots);
        let logs = self.logs.clone();
        let slot_id = slot_id.to_string();
        Box::pin(async move {
            let slots = slots.lock().expect("slots lock");
            if !slots.iter().any(|slot| slot.id == slot_id) {
                return Err(strixd_gateway::GatewayError::SlotNotFound(slot_id));
            }
            let next_seq = u64::try_from(logs.len()).unwrap_or(u64::MAX);
            Ok(SlotLogSnapshot {
                lines: logs,
                next_seq,
            })
        })
    }

    fn recipes(&self) -> BackendFuture<Vec<Recipe>> {
        let recipes = self.recipes.clone();
        Box::pin(async move { recipes })
    }

    fn list_assignments(
        &self,
    ) -> BackendFuture<Result<Vec<Assignment>, strixd_gateway::GatewayError>> {
        let assignments = self.assignments.clone();
        Box::pin(async move { Ok(assignments) })
    }

    fn in_use_count(&self, _slot_id: &str) -> BackendFuture<Option<u32>> {
        let count = self.in_use;
        Box::pin(async move { count })
    }

    fn effective_tune(
        &self,
        _assignment_name: &str,
    ) -> BackendFuture<Result<Option<EffectiveTune>, strixd_gateway::GatewayError>> {
        let effective = self.effective_tune.clone();
        Box::pin(async move { Ok(effective) })
    }

    fn validate_assignment(
        &self,
        assignment: Assignment,
    ) -> BackendFuture<Result<Assignment, strixd_gateway::GatewayError>> {
        let recorded = Arc::clone(&self.validated_assignments);
        let error = self.validate_error.clone();
        Box::pin(async move {
            recorded
                .lock()
                .expect("validated assignments lock")
                .push(assignment.clone());
            match error {
                Some(message) => Err(strixd_gateway::GatewayError::Backend(message)),
                None => Ok(assignment),
            }
        })
    }

    fn add_route(&self, route: Route) -> BackendFuture<Result<(), strixd_gateway::GatewayError>> {
        let routes = Arc::clone(&self.routes);
        let gate_slot = Arc::clone(&self.add_gate);
        Box::pin(async move {
            let gate = gate_slot.lock().expect("gate lock").take();
            if let Some(rx) = gate {
                let _ = rx.await;
            }
            routes
                .lock()
                .expect("routes lock")
                .insert(route.alias.clone(), route);
            Ok(())
        })
    }

    fn remove_route(
        &self,
        expected: Route,
    ) -> BackendFuture<Result<bool, strixd_gateway::GatewayError>> {
        let routes = Arc::clone(&self.routes);
        Box::pin(async move {
            let mut routes = routes.lock().expect("routes lock");
            let removed = match routes.get(&expected.alias) {
                Some(stored) if *stored == expected => {
                    routes.remove(&expected.alias);
                    true
                }
                _ => false,
            };
            Ok(removed)
        })
    }
}

#[allow(dead_code)]
pub fn test_route(alias: &str) -> Route {
    Route {
        alias: alias.to_string(),
        assignment_name: alias.to_string(),
        fallback_assignment_names: Vec::new(),
        owns_assignments: false,
        legacy_recipe_ids_json: None,
    }
}

#[allow(dead_code)]
pub fn backend_for(mock: &MockUpstream, engine: Engine) -> Arc<dyn SlotBackend> {
    Arc::new(MockBackend::new(mock, engine))
}

#[allow(dead_code)]
pub fn backend_with_max_inflight(
    mock: &MockUpstream,
    engine: Engine,
    max_inflight: Option<u32>,
) -> Arc<dyn SlotBackend> {
    Arc::new(MockBackend::new(mock, engine).with_max_inflight(max_inflight))
}

#[allow(dead_code)]
pub async fn spawn_gateway(state: GatewayState) -> (String, tokio::task::JoinHandle<()>) {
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

#[allow(dead_code)]
pub fn loopback_state(
    routes: Vec<Route>,
    backend: Arc<dyn SlotBackend>,
    keys: Vec<ApiKeyConfig>,
) -> GatewayState {
    GatewayState::new(
        routes,
        keys,
        None,
        "127.0.0.1:8080".parse().expect("bind"),
        backend,
    )
    .expect("valid state")
}

/// Canonical fake `Recipe` for scheduler-backed suites (shared
/// since the W2/S-77-series duplication cleanup): a `LlamaCpp`
/// recipe with one local weights artifact.
#[allow(dead_code)]
pub fn fake_recipe() -> Recipe {
    Recipe {
        schema: "strixd.recipe.v2".to_string(),
        id: "recipes/test".to_string(),
        name: "Test Recipe".to_string(),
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
            source: "local://model.gguf".to_string(),
            revision: None,
            sha256: None,
        }],
        overlays: Vec::new(),
        drafter: None,
        vision: None,
    }
}

/// Fake engine adapter that just `sleep`s (never exits during a
/// test; tunes-store style suites register a fake health URL and
/// drive loads that never complete a real serve).
#[allow(dead_code)]
pub struct SleepAdapter {
    pub engine: Engine,
}

#[allow(dead_code)]
impl EngineAdapter for SleepAdapter {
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
        ReadinessProbeKind::ModelsNonEmpty
    }

    fn build_command(&self, request: &LaunchRequest) -> Result<LaunchCommand, RuntimeError> {
        Ok(LaunchCommand {
            program: "sleep".to_string(),
            args: vec!["30".to_string()],
            env: Vec::new(),
            mode: request.mode,
            container_image: request.container_image.clone(),
            container_name: Some(request.slot_name.clone()),
        })
    }
}

/// Adapter factory returning a [`SleepAdapter`] for any Engine.
#[allow(dead_code)]
pub fn sleep_factory() -> AdapterFactory {
    Arc::new(|engine| Box::new(SleepAdapter { engine }) as Box<dyn EngineAdapter>)
}

/// Builds the `python3 -c <script> <port> [extra...]` launch
/// command shared by the script-backed fake adapters.
#[allow(dead_code)]
pub fn python_engine_command(
    script: &str,
    extra_args: &[String],
    req: &LaunchRequest,
) -> LaunchCommand {
    let mut args = vec!["-c".to_string(), script.to_string(), req.port.to_string()];
    args.extend(extra_args.iter().cloned());
    LaunchCommand {
        program: "python3".to_string(),
        args,
        env: Vec::new(),
        mode: req.mode,
        container_image: req.container_image.clone(),
        container_name: None,
    }
}

/// Child-process loopback engine for [`ScriptAdapter`]: serves
/// `/health` and one canned chat completion on the port given
/// as argv[1]. Optional gate mode (argv[2] = gate file path,
/// argv[3] = pid file path) answers 503 until the gate file
/// exists, for the gated-adapter suites. Test harness only.
#[allow(dead_code)]
pub const ENGINE_SCRIPT: &str = r#"
import os
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

gate = sys.argv[2] if len(sys.argv) > 2 else None
if len(sys.argv) > 3:
    with open(sys.argv[3], "w") as fh:
        fh.write(str(os.getpid()))

class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass
    def do_GET(self):
        if gate is not None and not os.path.exists(gate):
            body = b"gated"
            self.send_response(503)
        elif self.path.startswith("/v1/models"):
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

/// Fake engine adapter running the python loopback engine
/// ([`ENGINE_SCRIPT`]) bound to the scheduler-allocated port.
#[allow(dead_code)]
pub struct ScriptAdapter {
    pub engine: Engine,
}

#[allow(dead_code)]
impl EngineAdapter for ScriptAdapter {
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
        // The fake recipe engine is the verified LlamaCpp, so
        // the fake adapter declares the S-04 models probe and
        // the python engine below serves a nonempty `/v1/models`.
        ReadinessProbeKind::ModelsNonEmpty
    }

    fn build_command(&self, req: &LaunchRequest) -> Result<LaunchCommand, RuntimeError> {
        // The child binds the allocated port itself (python HTTP
        // server): pre-binding health servers would now be
        // skipped by the allocator occupancy probe.
        Ok(python_engine_command(ENGINE_SCRIPT, &[], req))
    }
}

/// Adapter factory returning a [`ScriptAdapter`] for any Engine.
#[allow(dead_code)]
pub fn script_factory() -> AdapterFactory {
    Arc::new(|engine| Box::new(ScriptAdapter { engine }) as Box<dyn EngineAdapter>)
}
