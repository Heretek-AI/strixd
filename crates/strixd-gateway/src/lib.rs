//! OpenAI-compatible `/v1/*` gateway: `Route` proxying to `Slot`s
//! plus bind-aware bearer auth.
//!
//! `/v1/messages` (`Anthropic`) is proxied natively to `Engine`s
//! with native `Anthropic` support and translated to/from
//! `/v1/chat/completions` for the rest (see [`anthropic`]).
//!
//! Requests to `/v1/chat/completions` are resolved through a
//! [`SlotBackend`]: a `Route` alias maps to its first `Recipe`, the
//! scheduler ensures that `Recipe` is loaded in a `Slot`, and the
//! request body is proxied unchanged to the `Engine` serving the
//! `Slot` on loopback. Streaming (`SSE`) responses pass through chunk
//! by chunk; non-streaming responses are buffered and returned as
//! JSON. `/v1/responses` passes through natively on engines with
//! native support (`gufo`) and is translated to/from
//! `/v1/chat/completions` (request, response, and SSE) for the rest
//! (see [`responses`], `#284`). Endpoint requests are additionally
//! checked against the resolved `RecipeTask` before any `Slot` load
//! (`#283`).
//!
//! Auth is bind-aware: loopback binds (`127.0.0.0/8`, `::1`) allow
//! unauthenticated local use, while non-loopback binds refuse to
//! start without at least one API key or UI token configured and
//! require `Authorization: Bearer <key>` on `/v1/*` and on the
//! M9 management API (`/api/v1/*`, see [`api`]). For M9 the UI
//! token is also accepted as a bearer credential on the API
//! (the same credential check); a dedicated UI-token
//! scheme is a possible M10 refinement. `/healthz` stays public
//! for liveness probes.
//!
//! Since S-08 the middleware consults the static route-class
//! table ([`authz::ROUTE_CLASSES`]) first: `Public` routes
//! (`/healthz`, the SPA fallback and `GET /api/v1/auth/status`)
//! never require a credential, every other class preserves the
//! historical one-bit behavior exactly (loopback pass;
//! non-loopback requires a valid bearer key or UI token). The
//! `Management`/`ManagementWrite` split is classification-only
//! groundwork for the S-40 tiers. Unclassified routes deny by
//! default as `ManagementWrite`; a CI ratchet in [`authz`] fails
//! when a registered route has no table row.
//!
//! Since S-09 the middleware also runs a pre-auth `Origin`
//! defence ([`origin`]): for state-changing methods and sensitive
//! management reads (`GET`/`HEAD` on `Management`/`ManagementWrite`
//! classes, `#268`) on non-`Public` classes a present `Origin` must
//! be allowlisted (`STRIXD_ALLOWED_ORIGINS`) or IP-literal
//! same-host, checked BEFORE the loopback bypass and the credential
//! check at every bind posture; rejection is `403` in the surface's
//! own error envelope and never echoes the raw `Origin` value. The
//! same boundary validates the `Host`/`:authority` header against
//! the bind posture and trusted hosts (`403 host_forbidden`), closing
//! DNS-rebinding read exposure on loopback and LAN binds (`#268`).
//!
//! Since S-10 every response carries `X-Request-Id` (echoed
//! when the client supplied a valid token, otherwise a minted
//! `UUIDv4`; see [`request_id`]), bound to the access-log
//! `tracing` span whose path field never carries the query
//! string. Management validation failures carry structured
//! `details.fields` without echoing submitted values (see
//! [`api`]); the `OpenAI`/`Anthropic` client envelopes are
//! unchanged.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Extension, State};
use axum::http::header;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use rust_embed::Embed;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use strixd_core::budget::{
    HEALTH_INTERVAL, HEALTH_TIMEOUT, REAP_WAIT, STOP_GRACE, UPSTREAM_CONNECT_TIMEOUT,
    UPSTREAM_READ_IDLE, lifecycle_timeout_s,
};
use strixd_core::host_guard::{HostGuardPolicy, HostGuardSnapshot, HostGuardStatus};
use strixd_core::redaction::redact_log_line;
use strixd_core::{
    ApiKeyConfig, Assignment, Channel, EffectiveTune, Engine, ExecutionMode, Recipe, RecipeTask,
    Route, Slot, SlotBreakerState, SlotTombstone, StrixdConfig, TierStore, Tune, TuneOverrides,
    TuneResolver,
};
use strixd_runtime::{
    BeginLoad, DEFAULT_SLOT_PRIORITY, Downloader, FitAssessment, LaunchComponents, LiveFootprint,
    PendingUnloadEvent, PendingUnloadSchedule, RunnerRegistryClient, RuntimeError, SlotLogSnapshot,
    SlotScheduler,
};
use strixd_store::{AssignmentRecord, SlotRecord, Store, TuneRecord};
use thiserror::Error;
use tokio::net::TcpListener;
use tracing::{info, warn};

mod admission;
pub mod anthropic;
pub mod api;
pub mod authz;
pub mod connect;
mod decision;
pub mod doctor;
mod liveness;
pub mod loop_guard;
pub mod mcp;
mod metrics;
mod multipart;
mod observability;
pub mod origin;
pub mod preflight;
pub mod request_id;
pub mod responses;
pub mod sse_bus;
pub mod startup;
pub(crate) mod stream;
mod usage;

use admission::{
    AdmissionOutcome, AdmissionPermit, AdmissionRejection, AdmissionRequest, SlotAdmission,
};
use liveness::{GatewayLiveness, ProgressGuard};
use metrics::GatewayMetrics;
use stream::{DeferredErrorStyle, output_budget_stream, sse_heartbeat_stream};

pub use admission::AdmissionPolicy;
pub use anthropic::{
    AnthropicStreamTranslator, anthropic_request_to_openai, openai_response_to_anthropic,
};
pub use api::SysfsRoots;
pub use authz::{ActorInfo, PresentedTier, RouteClass, classify_route};
pub use origin::{
    ALLOWED_ORIGINS_ENV, OriginPolicy, is_state_changing, origin_allowed, parse_allowed_origins,
};
pub use request_id::{
    MAX_REQUEST_ID_LEN, RequestId, is_valid_request_id, mint_request_id, resolve_request_id,
};
pub use startup::{StartupOutcome, StartupOutcomeStatus};

#[derive(Embed)]
#[folder = "../../web/dist"]
struct WebAssets;

/// Errors returned by gateway startup and request handling.
#[derive(Debug, Error)]
pub enum GatewayError {
    /// Non-loopback bind without any configured credential.
    #[error(
        "non-loopback bind {bind} requires at least one API key or a UI token; refusing to start without bearer auth"
    )]
    AuthNotConfigured {
        /// The bind address that requires auth.
        bind: SocketAddr,
    },
    /// Invalid gateway configuration (routes, keys, bind, backend).
    #[error("invalid gateway configuration: {0}")]
    InvalidConfig(String),
    /// The `Slot` backend failed (scheduler, budget, health, spawn).
    #[error("slot backend error: {0}")]
    Backend(String),
    /// Load refused by the crash-loop breaker (S-03): maps to `503`
    /// with a `Retry-After` header (seconds, always `> 0`).
    #[error(
        "slot {slot_id} is crash-looping after repeated load failures; \
         retry after {retry_after_secs}s"
    )]
    CrashLooping {
        /// Identifier of the throttled `Slot`.
        slot_id: String,
        /// Seconds until the next attempt may be made.
        retry_after_secs: u64,
    },
    /// The `Slot` exists but is not dispatch-ready (S-04: e.g.
    /// still `Warming` while layered readiness runs): maps to
    /// `503` with code `slot_not_ready` (`OpenAI` envelope).
    #[error("slot {slot_id} is not ready for dispatch")]
    SlotNotReady {
        /// Identifier of the not-ready `Slot`.
        slot_id: String,
    },
    /// No live `Slot` has the requested id (management-API `404`).
    #[error("slot not found: {0}")]
    SlotNotFound(String),
    /// Refused unload while requests are in flight (`409`,
    /// `slot_in_use`): the scheduler checks and unloads in one
    /// worker command so no request can mark the `Slot` in-use in
    /// between.
    #[error("slot {slot_id} has {in_use} in-flight request(s); drain before unloading")]
    SlotInUse {
        /// Identifier of the busy `Slot`.
        slot_id: String,
        /// Live in-flight request count at refusal time.
        in_use: u32,
    },
    /// A persisted `Assignment` entry was quarantined at load
    /// (S-63): naming it is a structured refusal (`409`,
    /// `assignment_quarantined`) carrying the quarantine reason
    /// instead of a generic backend failure.
    #[error("assignment {name} is quarantined: {reason}")]
    AssignmentQuarantined {
        /// Operator-chosen Assignment name.
        name: String,
        /// Why the entry was refused at load.
        reason: String,
    },
    /// The upstream `Engine` request failed at the transport layer.
    #[error(transparent)]
    Upstream(#[from] reqwest::Error),
    /// The upstream client could not be built.
    #[error("failed to build upstream HTTP client: {0}")]
    HttpClient(String),
    /// The gateway listener failed to bind or serve.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<RuntimeError> for GatewayError {
    fn from(error: RuntimeError) -> Self {
        // S-03: preserve the breaker refusal structurally so the
        // proxy can emit `503` + `Retry-After`; every other runtime
        // failure keeps the historical backend-string shape.
        match error {
            RuntimeError::CrashLooping {
                slot_id,
                retry_after_secs,
            } => Self::CrashLooping {
                slot_id,
                retry_after_secs,
            },
            other => Self::Backend(other.to_string()),
        }
    }
}

/// Environment switch enabling optional per-model sampling preset
/// injection on `/v1/chat/completions` (default off; pass-through
/// request bytes remain byte-exact).
pub const SAMPLING_PRESETS_ENV: &str = "STRIXD_SAMPLING_PRESETS";

fn sampling_presets_enabled_from_env() -> bool {
    std::env::var(SAMPLING_PRESETS_ENV).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        )
    })
}

/// Sanitized `Retry-After` seconds for a crash-loop refusal: the
/// scheduler always reports `> 0`, but the gateway never emits `0`
/// while a refusal is in force (S-03).
fn crash_loop_retry_after_header(retry_after_secs: u64) -> HeaderValue {
    let seconds = retry_after_secs.max(1);
    HeaderValue::from_str(&seconds.to_string()).unwrap_or_else(|_| HeaderValue::from_static("1"))
}

/// Where a loaded `Slot`'s `Engine` answers HTTP requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamTarget {
    /// Base URL (`http://127.0.0.1:<port>` for scheduler-backed slots).
    pub base_url: String,
    /// `Engine` serving the `Slot`.
    pub engine: Engine,
    /// Live `Slot` id this target dispatches to (S-30 admission
    /// key; empty for test doubles that do not model a Slot).
    pub slot_id: String,
    /// Per-Slot admission cap from the resolved `Assignment`
    /// (S-30); `None` = unlimited.
    pub max_inflight: Option<u32>,
}

/// One resolved dispatch target plus the concrete `Assignment`
/// selected from the Route's ordered chain (ADR-0006 amendment).
pub(crate) struct SelectedTarget {
    pub target: UpstreamTarget,
    pub assignment_name: String,
}

/// One ordered failover-chain attempt resolved from the gateway's
/// Route map (issue #281).
struct RouteAttempt {
    assignment_name: String,
    recipe_id: Option<String>,
    slot_id: String,
}

/// Backend resolution/load failures eligible for ordered Route
/// failover. Client/validation errors and quarantined configuration
/// refusals are never retried against another chain entry.
fn failover_eligible(error: &GatewayError) -> bool {
    matches!(
        error,
        GatewayError::Backend(_)
            | GatewayError::CrashLooping { .. }
            | GatewayError::SlotNotReady { .. }
    )
}

type BackendFuture<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

/// Testable seam between the gateway and `Slot` loading.
///
/// Production uses [`SchedulerBackend`]; tests inject a mock that
/// points at a fake upstream without spawning real `Engines`.
pub trait SlotBackend: Send + Sync {
    /// Ensures the `Route` alias is loaded and returns its target.
    fn ensure_loaded(&self, alias: &str) -> BackendFuture<Result<UpstreamTarget, GatewayError>>;

    /// Ensures one specific `Assignment` in a Route's ordered chain
    /// is loaded and returns its target. `route_alias` is the
    /// client-facing alias used for decision logging. Default
    /// delegates to [`Self::ensure_loaded`] with the Assignment
    /// name (mock backends resolve names directly).
    fn ensure_loaded_route(
        &self,
        _route_alias: &str,
        assignment_name: &str,
    ) -> BackendFuture<Result<UpstreamTarget, GatewayError>> {
        self.ensure_loaded(assignment_name)
    }

    /// Records use of the `Slot` behind `alias` (LRU touch).
    fn touch(&self, alias: &str) -> BackendFuture<()>;

    /// Returns the already-loaded, dispatch-ready `Slot` target for
    /// `alias` WITHOUT loading, LRU-touching, admitting, or recording
    /// usage (zero-side-effect read used by
    /// `/v1/messages/count_tokens`). Default `Ok(None)`.
    fn loaded_target(
        &self,
        _alias: &str,
    ) -> BackendFuture<Result<Option<UpstreamTarget>, GatewayError>> {
        Box::pin(async { Ok(None) })
    }

    /// Marks `alias`'s Slot in-use (eviction-protected) for one
    /// in-flight request. Default: no-op `true` (mock backends).
    fn mark_in_use(&self, _alias: &str) -> BackendFuture<bool> {
        Box::pin(async move { true })
    }

    /// Releases one in-flight mark from [`Self::mark_in_use`].
    fn unmark_in_use(&self, _alias: &str) -> BackendFuture<()> {
        Box::pin(async {})
    }

    /// Marks `alias`'s Slot in-use and returns the immutable Slot
    /// identity that [`Self::unmark_in_use_slot`] must release.
    /// Used by [`SlotGuard`] so alias rewrites during a request
    /// never redirect the release to another Slot. Default mirrors
    /// the no-op mock backend (alias itself is the identity).
    fn mark_in_use_slot(&self, alias: &str) -> BackendFuture<Option<String>> {
        let alias = alias.to_string();
        Box::pin(async move { Some(alias) })
    }

    /// Releases one in-flight mark by the immutable Slot identity
    /// returned from [`Self::mark_in_use_slot`].
    fn unmark_in_use_slot(&self, _slot_id: &str) -> BackendFuture<()> {
        Box::pin(async {})
    }

    /// Records one completed request's outcome on the live Slot
    /// (S-37 live counters). Default: no-op (mock backends).
    fn record_request_outcome(&self, _alias: &str, _success: bool, _ttft_ms: Option<f64>) {}

    /// Snapshots of live `Slot`s (LRU order). Default: empty
    /// (backends that cannot enumerate, e.g. [`UnavailableBackend`]).
    fn list_slots(&self) -> BackendFuture<Vec<Slot>> {
        Box::pin(async move { Vec::new() })
    }

    /// In-flight request count for one live Slot (S-37 DTO
    /// `users` field). Default: unknown (`None` renders a
    /// degraded `users: null`, never a fabricated zero).
    fn in_use_count(&self, _slot_id: &str) -> BackendFuture<Option<u32>> {
        Box::pin(async move { None })
    }

    /// Retained dead-`Slot` records (S-05 tombstones, oldest
    /// first). Default: empty (mock/unavailable backends retain
    /// no death history).
    fn tombstones(&self) -> BackendFuture<Vec<SlotTombstone>> {
        Box::pin(async move { Vec::new() })
    }

    /// Crash-loop breaker snapshot per slot id (S-77): only ids
    /// with recorded consecutive load failures appear. Default:
    /// empty (mock/unavailable backends retain no breaker state;
    /// the slots DTO then reports `breaker: null` per Slot).
    fn crash_loop_states(&self) -> BackendFuture<Vec<SlotBreakerState>> {
        Box::pin(async move { Vec::new() })
    }

    /// Shared SSE event bus (S-41). Default: a stable per-backend
    /// bus (mock/unavailable backends publish nowhere); the
    /// scheduler backend overrides with the worker's bus.
    fn event_bus(&self) -> Arc<sse_bus::EventBus> {
        static FALLBACK: std::sync::OnceLock<Arc<sse_bus::EventBus>> = std::sync::OnceLock::new();
        Arc::clone(FALLBACK.get_or_init(|| Arc::new(sse_bus::EventBus::new())))
    }

    /// Advisory fit assessment for one catalog `Recipe` (S-32).
    /// Default: unavailable (mock/unavailable backends).
    fn assess_fit(&self, _recipe_id: &str) -> BackendFuture<Result<FitAssessment, GatewayError>> {
        Box::pin(async move {
            Err(GatewayError::Backend(
                "fit assessment unavailable".to_string(),
            ))
        })
    }

    /// Memory budget snapshot (PB-02). Default: unavailable
    /// (mock/unavailable backends).
    fn memory_status(&self) -> BackendFuture<Result<MemoryStatus, GatewayError>> {
        Box::pin(async move {
            Err(GatewayError::Backend(
                "memory status unavailable".to_string(),
            ))
        })
    }

    /// Marks `slot_id` pinned or unpinned. Returns `Ok(false)`
    /// when no live `Slot` has that id. Default: `Ok(false)`.
    fn pin_slot(&self, _slot_id: &str, _pinned: bool) -> BackendFuture<Result<bool, GatewayError>> {
        Box::pin(async move { Ok(false) })
    }

    /// Stops and removes `slot_id` (unload). Returns `Ok(false)`
    /// when no live `Slot` has that id. Default: `Ok(false)`.
    fn unload_slot(&self, _slot_id: &str) -> BackendFuture<Result<bool, GatewayError>> {
        Box::pin(async move { Ok(false) })
    }

    /// Log lines retained for `slot_id`, oldest first. Returns
    /// [`GatewayError::SlotNotFound`] for unknown ids. Default:
    /// `SlotNotFound` (no slots known — consistent with pin/unload).
    fn slot_logs(&self, slot_id: &str) -> BackendFuture<Result<Vec<String>, GatewayError>> {
        let slot_id = slot_id.to_string();
        Box::pin(async move { Err(GatewayError::SlotNotFound(slot_id)) })
    }

    /// Log ring snapshot retained for `slot_id` with its monotonic
    /// sequence head (issue #238: SSE tailing must detect appends
    /// after the fixed-size ring wraps). Default: `SlotNotFound`
    /// (consistent with [`Self::slot_logs`]); backends that only
    /// model static logs may leave this unimplemented only when
    /// `slot_logs` is likewise unimplemented.
    fn slot_log_snapshot(
        &self,
        slot_id: &str,
    ) -> BackendFuture<Result<SlotLogSnapshot, GatewayError>> {
        let slot_id = slot_id.to_string();
        Box::pin(async move { Err(GatewayError::SlotNotFound(slot_id)) })
    }

    /// All `Recipe`s this backend can load, sorted by id.
    /// Default: empty.
    fn recipes(&self) -> BackendFuture<Vec<Recipe>> {
        Box::pin(async move { Vec::new() })
    }

    /// First-run kits from the catalog (S-60), tiers ascending.
    /// Default: empty (no catalog).
    fn kits(&self) -> BackendFuture<Vec<strixd_core::CatalogKit>> {
        Box::pin(async move { Vec::new() })
    }

    /// Registers a runtime-created `Route` so later proxy requests
    /// can resolve it. Resolves once the route is ENQUEUED to the
    /// backend worker (finding 15: callers confirming before
    /// answering success); `Err` when the worker is gone
    /// (finding 16: never report success for an unregistered
    /// route). Default: no-op `Ok` (mock backends resolve any
    /// alias; the gateway state list is the registry there).
    fn add_route(&self, _route: Route) -> BackendFuture<Result<(), GatewayError>> {
        Box::pin(async move { Ok(()) })
    }

    /// Removes a backend-registered `Route` ONLY when the stored
    /// entry still equals `expected` exactly (alias + recipe
    /// ids) — the conditional-removal seam for cancelled-create
    /// rollback (finding 20): a successor's entry never matches
    /// the cancelled operation's expected route. Returns whether
    /// an entry was removed. Default: no-op `Ok(false)` (mock
    /// backends keep no registry; gateway state is authoritative).
    fn remove_route(&self, _expected: Route) -> BackendFuture<Result<bool, GatewayError>> {
        Box::pin(async move { Ok(false) })
    }

    /// Registers (or replaces) one persistent `Assignment` in the
    /// backend's resolution map (S-25): the refresh path for
    /// runtime-created implicit assignments and recipe swaps
    /// behind a stable name. Resolves once ENQUEUED to the worker,
    /// like [`Self::add_route`]. Default: no-op `Ok` (mock
    /// backends resolve any name).
    fn add_assignment(&self, _assignment: Assignment) -> BackendFuture<Result<(), GatewayError>> {
        Box::pin(async move { Ok(()) })
    }

    /// Removes one `Assignment` from the backend's resolution map
    /// (Route update/delete owned-assignment cleanup, issue #281)
    /// and unloads its Slot best-effort. Returns whether an entry
    /// existed. Default: no-op `Ok(false)`.
    fn remove_assignment(&self, _name: &str) -> BackendFuture<Result<bool, GatewayError>> {
        Box::pin(async move { Ok(false) })
    }

    /// Atomically replaces the backend's active `Assignment` and
    /// `Route` maps with a converged lineup target (S-59): Slots
    /// for removed assignments or changed bindings are unloaded
    /// best-effort so the next request loads the new binding.
    /// Default: no-op `Ok` (mock backends keep no maps).
    fn replace_lineup(
        &self,
        _assignments: Vec<Assignment>,
        _routes: Vec<Route>,
    ) -> BackendFuture<Result<(), GatewayError>> {
        Box::pin(async move { Ok(()) })
    }

    /// Resolved effective tune for `assignment_name` (S-27 read
    /// contract): `Ok(None)` when no such `Assignment` is known.
    /// Default: `Ok(None)` (mock backends resolve no assignments).
    fn effective_tune(
        &self,
        _assignment_name: &str,
    ) -> BackendFuture<Result<Option<EffectiveTune>, GatewayError>> {
        Box::pin(async move { Ok(None) })
    }

    /// Active `Assignment`s loaded into the backend, sorted by
    /// name (S-63 read surface). Default: empty (mock/unavailable
    /// backends hold no assignments).
    fn list_assignments(&self) -> BackendFuture<Result<Vec<Assignment>, GatewayError>> {
        Box::pin(async move { Ok(Vec::new()) })
    }

    /// Persisted `Assignment` entries quarantined at load, sorted
    /// by name, each with its reason (S-63). Default: empty.
    fn quarantined_assignments(
        &self,
    ) -> BackendFuture<Result<Vec<QuarantinedAssignment>, GatewayError>> {
        Box::pin(async move { Ok(Vec::new()) })
    }

    /// Validates an `Assignment`'s tune binding against the backend's
    /// catalog (S-26/S-27), returning it with a defaulted
    /// `tune_ref` (derived recipe slug) when the recipe is slim and
    /// that derived tune exists. Default: `Ok(assignment)` (mock
    /// backends accept any binding).
    fn validate_assignment(
        &self,
        assignment: Assignment,
    ) -> BackendFuture<Result<Assignment, GatewayError>> {
        Box::pin(async move { Ok(assignment) })
    }

    /// Catalog `Tune` snapshots with edit state (W2-08/ADR-0007),
    /// sorted by id. Default: empty. A snapshot whose `default`
    /// is `None` exists only as a persisted orphan row; a
    /// quarantined row reports `quarantined = Some(reason)` and
    /// its `active` falls back to the shipped default.
    fn tunes(&self) -> BackendFuture<Vec<TuneSnapshot>> {
        Box::pin(async move { Vec::new() })
    }

    /// Applies one operator edit in memory (W2-08): the edited
    /// values replace the resolver's values for `tune.id` and the
    /// id is marked `seeded-edit`. Returns the post-edit snapshot.
    /// Default: backend error (mock backends hold no catalog).
    fn apply_tune_edit(&self, _tune: Tune) -> BackendFuture<Result<TuneSnapshot, GatewayError>> {
        Box::pin(async move {
            Err(GatewayError::Backend(
                "tune edits unavailable on this backend".to_string(),
            ))
        })
    }

    /// Restores one `Tune` to its shipped values in memory
    /// (W2-08) and returns the post-restore snapshot.
    /// Default: backend error.
    fn restore_tune(&self, _id: &str) -> BackendFuture<Result<TuneSnapshot, GatewayError>> {
        Box::pin(async move {
            Err(GatewayError::Backend(
                "tune restore unavailable on this backend".to_string(),
            ))
        })
    }
}

/// Backend that always fails: the default for a bare local gateway
/// with no `Recipe`s loaded (completions answer `503`).
pub struct UnavailableBackend;

impl SlotBackend for UnavailableBackend {
    fn ensure_loaded(&self, alias: &str) -> BackendFuture<Result<UpstreamTarget, GatewayError>> {
        let alias = alias.to_string();
        Box::pin(async move {
            Err(GatewayError::Backend(format!(
                "no slot backend configured for route {alias}"
            )))
        })
    }

    fn touch(&self, _alias: &str) -> BackendFuture<()> {
        Box::pin(async {})
    }
}

/// [`SlotBackend`] backed by the multi-`Slot` LRU scheduler.
///
/// A `Route` alias (or an `Assignment` name used directly as the
/// model) resolves through its persistent `Assignment` to that
/// assignment's `Recipe`; the backend keeps the `Route`s,
/// `Assignment`s, `Recipe`s, and their model paths, ensures the
/// `Recipe` is loaded via [`SlotScheduler::ensure_loaded`], and
/// proxies to `http://127.0.0.1:<port>` where the port is
/// allocated per alias from a sequential counter starting at
/// 19000.
///
/// The scheduler owns `Box<dyn EngineAdapter>` values without
/// `Send` bounds, so its futures are not `Send` and cannot run on
/// axum worker tasks. The backend therefore owns the scheduler on
/// a dedicated thread with its own current-thread runtime and
/// processes load/touch commands over a channel; gateway handler
/// futures only send commands and await replies. Since S-29 an
/// `Ensure` command runs only the synchronous preflight/
/// registration portion on the worker (`SlotScheduler::begin_load`:
/// gates, launch build, eviction stops, pending registration);
/// the spawn/health wait runs on the scheduler's detached starter
/// thread, and the caller waits on a per-Ensure oneshot held in
/// the worker's waiter map. Starter completion wakes the worker
/// (plus tick/entry-point reconcile), so `List`/`Pin`/`Touch`/
/// `Unload` for other `Slot`s never queue behind a long load.
/// The same worker runtime drives the S-05 watchdog tick
/// (`select!` against the command + wake channels, default 3s),
/// which now fires during loads as well.
/// Memory budget snapshot for the gateway API (PB-02/#199): configured
/// ceiling/reserve, effective live-capped allocatable ceiling, estimated
/// and live-used bytes, and host pool metadata.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct MemoryStatus {
    pub configured_max_bytes: u64,
    pub configured_reserve_bytes: u64,
    pub configured_allocatable_bytes: u64,
    pub live_pool_bytes: Option<u64>,
    pub effective_allocatable_bytes: u64,
    pub estimated_used_bytes: u64,
    pub live_used_bytes: Option<u64>,
    pub live_total_bytes: Option<u64>,
    pub host_ram_gib: Option<u64>,
    pub headroom_bytes: u64,
    /// Promised-but-unwritten slot bytes (estimated slot promise minus live
    /// used footprint) when live counters are available (MB-08).
    pub outstanding_promised_bytes: Option<u64>,
    /// Host memory guard counters/thresholds (MB-08); `None` when no host
    /// memory snapshot was injected.
    pub host_guard: Option<HostGuardStatus>,
}

pub struct SchedulerBackend {
    sender: Option<tokio::sync::mpsc::Sender<BackendCommand>>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// Recipe snapshot (id-sorted) for the management API; the
    /// worker owns the lookup map used for loading.
    recipes_snapshot: Vec<Recipe>,
    /// First-run kits from the catalog (S-60); empty for
    /// backends constructed without a catalog.
    kits_snapshot: Vec<strixd_core::CatalogKit>,
    /// Configured execution mode every worker launch uses.
    mode: ExecutionMode,
    /// Configured default `Channel` for `Runner` selection,
    /// carried alongside the mode (the gateway's
    /// `GET /api/v1/runners` consumes the same configured default
    /// from `GatewayState` config when `?channel` is absent).
    default_channel: Channel,
    /// Configured global fallback `OCI` image for container-mode
    /// launches (`config.container_image`; boot-loud when missing).
    container_image: Option<String>,
    /// Per-engine/per-configuration `OCI` image map
    /// (`config.container_images`, #240), shared with the worker.
    container_images: Arc<std::sync::RwLock<BTreeMap<String, String>>>,
    /// Shared SSE event bus (S-41): the worker publishes
    /// telemetry/tombstones; `GatewayState` adopts this Arc via
    /// `SlotBackend::event_bus` so subscribers and producers
    /// share one bus.
    event_bus: Arc<sse_bus::EventBus>,
}

enum BackendCommand {
    /// Carries the client `model` name (alias or assignment
    /// name, S-25): the worker resolves it to the assignment's
    /// slot id, so touch/mark follow the same two-map resolution
    /// as `Ensure`.
    MarkInUse {
        model: String,
        reply: tokio::sync::oneshot::Sender<Option<String>>,
    },
    UnmarkInUse {
        model: String,
    },
    UnmarkInUseSlot {
        slot_id: String,
    },
    /// Record one completed request outcome (S-37 counters).
    RecordOutcome {
        model: String,
        success: bool,
        ttft_ms: Option<f64>,
    },
    Shutdown {
        ack: tokio::sync::oneshot::Sender<()>,
    },
    Ensure {
        alias: String,
        /// Explicit Assignment target (Route failover chain attempt);
        /// `None` keeps the historical alias/assignment resolution.
        target: Option<String>,
        /// Whether the worker emits its own route decision line
        /// (legacy direct `ensure_loaded`); failover calls let the
        /// gateway log each attempt with the route alias.
        log_decision: bool,
        reply: tokio::sync::oneshot::Sender<Result<UpstreamTarget, GatewayError>>,
    },
    RemoveAssignment {
        name: String,
        reply: tokio::sync::oneshot::Sender<Result<bool, GatewayError>>,
    },
    LoadedTarget {
        alias: String,
        reply: tokio::sync::oneshot::Sender<Result<Option<UpstreamTarget>, GatewayError>>,
    },
    Touch {
        model: String,
    },
    AddAssignment {
        assignment: Assignment,
    },
    /// Replaces the quarantined-assignment snapshot (S-63 boot
    /// wiring) and confirms once applied.
    SetQuarantinedAssignments {
        entries: Vec<QuarantinedAssignment>,
        reply: tokio::sync::oneshot::Sender<()>,
    },
    ListAssignments {
        reply: tokio::sync::oneshot::Sender<Result<Vec<Assignment>, GatewayError>>,
    },
    ListQuarantinedAssignments {
        reply: tokio::sync::oneshot::Sender<Result<Vec<QuarantinedAssignment>, GatewayError>>,
    },
    ResolveTune {
        assignment_name: String,
        reply: tokio::sync::oneshot::Sender<Result<Option<EffectiveTune>, GatewayError>>,
    },
    /// Tune snapshots for the management API (W2-08).
    ListTunes {
        reply: tokio::sync::oneshot::Sender<Vec<TuneSnapshot>>,
    },
    /// Apply one operator edit in memory (W2-08).
    ApplyTuneEdit {
        tune: Tune,
        reply: tokio::sync::oneshot::Sender<Result<TuneSnapshot, GatewayError>>,
    },
    /// Restore one tune to its shipped values (W2-08).
    RestoreTune {
        id: String,
        reply: tokio::sync::oneshot::Sender<Result<TuneSnapshot, GatewayError>>,
    },
    /// Installs the shipped catalog tunes + load outcome at boot
    /// (W2-08): immutable defaults for snapshots/restores, the
    /// drifted stamps, quarantined edits, and orphan rows.
    /// Confirms once applied. Mirrors
    /// [`BackendCommand::SetQuarantinedAssignments`].
    SetTuneState {
        shipped: Vec<Tune>,
        outcome: TuneLoadOutcome,
        reply: tokio::sync::oneshot::Sender<()>,
    },
    ValidateAssignment {
        assignment: Assignment,
        reply: tokio::sync::oneshot::Sender<Result<Assignment, GatewayError>>,
    },
    /// Read-only fit assessment for one catalog `Recipe` (S-32).
    AssessFit {
        recipe_id: String,
        reply: tokio::sync::oneshot::Sender<Result<FitAssessment, GatewayError>>,
    },
    MemoryStatus {
        reply: tokio::sync::oneshot::Sender<MemoryStatus>,
    },
    ListSlots {
        reply: tokio::sync::oneshot::Sender<Vec<Slot>>,
    },
    InUseCount {
        slot_id: String,
        reply: tokio::sync::oneshot::Sender<Option<u32>>,
    },
    Tombstones {
        reply: tokio::sync::oneshot::Sender<Vec<SlotTombstone>>,
    },
    CrashLoopStates {
        reply: tokio::sync::oneshot::Sender<Vec<SlotBreakerState>>,
    },
    PinSlot {
        slot_id: String,
        pinned: bool,
        reply: tokio::sync::oneshot::Sender<Result<bool, GatewayError>>,
    },
    UnloadSlot {
        slot_id: String,
        reply: tokio::sync::oneshot::Sender<Result<bool, GatewayError>>,
    },
    SlotLogs {
        slot_id: String,
        reply: tokio::sync::oneshot::Sender<Result<SlotLogSnapshot, GatewayError>>,
    },
    AddRoute {
        route: Route,
    },
    /// Replaces the active assignments + routes maps with the
    /// converged lineup target (S-59), unloading Slots for removed
    /// or changed bindings best-effort.
    ReplaceLineup {
        assignments: Vec<Assignment>,
        routes: Vec<Route>,
        reply: tokio::sync::oneshot::Sender<Result<(), GatewayError>>,
    },
    /// Conditional removal (finding 20): remove the entry for
    /// `expected.alias` only when it still equals `expected`
    /// exactly; reply with whether anything was removed.
    RemoveRoute {
        expected: Route,
        reply: tokio::sync::oneshot::Sender<bool>,
    },
    /// Installs resolved recipe component paths (boot catalog
    /// wiring) and confirms once applied.
    SetComponentPaths {
        paths: HashMap<String, LaunchComponents>,
        reply: tokio::sync::oneshot::Sender<()>,
    },
}

impl SchedulerBackend {
    /// Builds a scheduler backend, spawning its dedicated worker
    /// thread. The scheduler is constructed inside the worker
    /// thread from `budget` and `factory` (both `Send`); the
    /// scheduler itself is `!Send` and never crosses threads.
    ///
    /// # Panics
    ///
    /// Panics when the worker thread cannot be spawned.
    #[must_use]
    pub fn new(
        budget: strixd_core::MemoryBudget,
        factory: strixd_runtime::AdapterFactory,
        routes: Vec<Route>,
        recipes: HashMap<String, Recipe>,
        model_paths: HashMap<String, PathBuf>,
    ) -> Self {
        Self::with_mode_and_store(
            budget,
            factory,
            routes,
            recipes,
            model_paths,
            ExecutionMode::Native,
            None,
            Channel::Nightly,
            None,
        )
    }

    /// Builds a scheduler backend with an explicit execution mode.
    ///
    /// # Panics
    ///
    /// Panics when the worker thread cannot be spawned.
    #[must_use]
    pub fn with_mode(
        budget: strixd_core::MemoryBudget,
        factory: strixd_runtime::AdapterFactory,
        routes: Vec<Route>,
        recipes: HashMap<String, Recipe>,
        model_paths: HashMap<String, PathBuf>,
        mode: ExecutionMode,
        image: Option<String>,
    ) -> Self {
        Self::with_mode_and_store(
            budget,
            factory,
            routes,
            recipes,
            model_paths,
            mode,
            image,
            Channel::Nightly,
            None,
        )
    }

    /// Builds a scheduler backend with an explicit execution mode,
    /// default `Channel`, and an optional `Store`.
    ///
    /// The store is the best-effort persistence sink for `Slot`
    /// lifecycle: successful loads, pins, and unloads are mirrored
    /// into `slots` rows, but a store-write failure only logs a
    /// warning — it never fails the load that triggered it (S-01).
    ///
    /// No host-memory snapshot is injected: the configured
    /// `Memory Budget` ceiling stands unchanged and
    /// `min_host_ram_gib` is not enforced (S-02 unknown-host
    /// semantics). Prefer
    /// [`SchedulerBackend::with_mode_and_store_and_host_memory`]
    /// when the caller can read the live host counters.
    ///
    /// # Panics
    ///
    /// Panics when the worker thread cannot be spawned.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // Backend construction is already flat; see `with_mode`.
    pub fn with_mode_and_store(
        budget: strixd_core::MemoryBudget,
        factory: strixd_runtime::AdapterFactory,
        routes: Vec<Route>,
        recipes: HashMap<String, Recipe>,
        model_paths: HashMap<String, PathBuf>,
        mode: ExecutionMode,
        image: Option<String>,
        default_channel: Channel,
        store: Option<Store>,
    ) -> Self {
        Self::with_mode_and_store_and_host_memory(
            budget,
            factory,
            routes,
            recipes,
            model_paths,
            mode,
            image,
            default_channel,
            store,
            None,
        )
    }

    /// Builds a scheduler backend like
    /// [`SchedulerBackend::with_mode_and_store`], additionally
    /// injecting a host-memory snapshot (S-02) into the worker's
    /// scheduler: the effective ceiling becomes
    /// `min(configured Memory Budget, host live pool)` and loads
    /// whose `Recipe.memory.min_host_ram_gib` exceeds the host
    /// RAM are refused before any adapter build. `None` (or a
    /// snapshot with unknown counters) keeps the S-02
    /// unknown-host semantics of `with_mode_and_store`.
    ///
    /// # Panics
    ///
    /// Panics when the worker thread cannot be spawned.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // Backend construction is already flat; see `with_mode`.
    pub fn with_mode_and_store_and_host_memory(
        budget: strixd_core::MemoryBudget,
        factory: strixd_runtime::AdapterFactory,
        routes: Vec<Route>,
        recipes: HashMap<String, Recipe>,
        model_paths: HashMap<String, PathBuf>,
        mode: ExecutionMode,
        image: Option<String>,
        default_channel: Channel,
        store: Option<Store>,
        host_memory: Option<strixd_sysfs::HostMemory>,
    ) -> Self {
        Self::with_mode_and_store_and_host_memory_and_watchdog_interval(
            budget,
            factory,
            routes,
            recipes,
            model_paths,
            mode,
            image,
            default_channel,
            store,
            host_memory,
            DEFAULT_WATCHDOG_INTERVAL,
        )
    }

    /// Builds a scheduler backend like
    /// [`SchedulerBackend::with_mode_and_store_and_host_memory`],
    /// additionally configuring the S-05 watchdog tick interval
    /// (production default [`DEFAULT_WATCHDOG_INTERVAL`]; tests
    /// pass short intervals to drive the worker loop). A zero
    /// interval is sanitized to the default — a zero-period tick
    /// would spin the worker.
    ///
    /// # Panics
    ///
    /// Panics when the worker thread cannot be spawned.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // Backend construction is already flat; see `with_mode`.
    pub fn with_mode_and_store_and_host_memory_and_watchdog_interval(
        budget: strixd_core::MemoryBudget,
        factory: strixd_runtime::AdapterFactory,
        routes: Vec<Route>,
        recipes: HashMap<String, Recipe>,
        model_paths: HashMap<String, PathBuf>,
        mode: ExecutionMode,
        image: Option<String>,
        default_channel: Channel,
        store: Option<Store>,
        host_memory: Option<strixd_sysfs::HostMemory>,
        watchdog_interval: Duration,
    ) -> Self {
        Self::with_mode_and_store_and_host_memory_and_watchdog_interval_and_health_timeout(
            budget,
            factory,
            routes,
            recipes,
            model_paths,
            mode,
            image,
            default_channel,
            store,
            host_memory,
            watchdog_interval,
            HEALTH_TIMEOUT,
            HEALTH_INTERVAL,
            HashMap::new(),
        )
    }

    /// Builds a scheduler backend like
    /// [`SchedulerBackend::with_mode_and_store_and_host_memory`],
    /// additionally carrying the boot-loaded persistent
    /// `Assignment`s (S-25) the worker resolves `Route`s through.
    /// Runtime-created/swapped assignments refresh the worker map
    /// via [`SlotBackend::add_assignment`].
    ///
    /// # Panics
    ///
    /// Panics when the worker thread cannot be spawned.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // Backend construction is already flat; see `with_mode`.
    pub fn with_mode_and_store_and_host_memory_and_assignments(
        budget: strixd_core::MemoryBudget,
        factory: strixd_runtime::AdapterFactory,
        routes: Vec<Route>,
        recipes: HashMap<String, Recipe>,
        model_paths: HashMap<String, PathBuf>,
        mode: ExecutionMode,
        image: Option<String>,
        default_channel: Channel,
        store: Option<Store>,
        host_memory: Option<strixd_sysfs::HostMemory>,
        assignments: HashMap<String, Assignment>,
    ) -> Self {
        Self::with_mode_and_store_and_host_memory_and_watchdog_interval_and_health_timeout(
            budget,
            factory,
            routes,
            recipes,
            model_paths,
            mode,
            image,
            default_channel,
            store,
            host_memory,
            DEFAULT_WATCHDOG_INTERVAL,
            HEALTH_TIMEOUT,
            HEALTH_INTERVAL,
            assignments,
        )
    }

    /// Builds a scheduler backend like
    /// [`SchedulerBackend::with_mode_and_store_and_host_memory_and_watchdog_interval`],
    /// additionally configuring the per-load health wait the
    /// worker hands the scheduler (production defaults
    /// [`HEALTH_TIMEOUT`] / [`HEALTH_INTERVAL`]; tests pass short
    /// windows to drive failure/shutdown paths without waiting
    /// out a production health budget). Zero values are sanitized
    /// to the production defaults.
    ///
    /// # Panics
    ///
    /// Panics when the worker thread cannot be spawned.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // Backend construction is already flat; see `with_mode`.
    pub fn with_mode_and_store_and_host_memory_and_watchdog_interval_and_health_timeout(
        budget: strixd_core::MemoryBudget,
        factory: strixd_runtime::AdapterFactory,
        routes: Vec<Route>,
        recipes: HashMap<String, Recipe>,
        model_paths: HashMap<String, PathBuf>,
        mode: ExecutionMode,
        image: Option<String>,
        default_channel: Channel,
        store: Option<Store>,
        host_memory: Option<strixd_sysfs::HostMemory>,
        watchdog_interval: Duration,
        health_timeout: Duration,
        health_interval: Duration,
        assignments: HashMap<String, Assignment>,
    ) -> Self {
        Self::with_tune_resolver(
            budget,
            factory,
            routes,
            recipes,
            model_paths,
            mode,
            image,
            default_channel,
            store,
            host_memory,
            watchdog_interval,
            health_timeout,
            health_interval,
            assignments,
            TuneResolver::default(),
            Duration::ZERO,
            PathBuf::from("/sys"),
            Vec::new(),
            Vec::new(),
            HostGuardPolicy::default(),
            None,
        )
    }

    /// Like [`Self::with_mode_and_store_and_host_memory_and_assignments`],
    /// additionally carrying the catalog's [`TuneResolver`]
    /// (S-26/S-27): the worker resolves each `Assignment` to its
    /// effective `Tune` (bound tune + sparse overrides) before every
    /// load.
    ///
    /// # Panics
    ///
    /// Panics when the worker thread cannot be spawned.
    #[must_use]
    #[allow(clippy::too_many_arguments)] // Backend construction is already flat; see `with_mode`.
    pub fn with_mode_and_store_and_host_memory_and_assignments_and_resolver(
        budget: strixd_core::MemoryBudget,
        factory: strixd_runtime::AdapterFactory,
        routes: Vec<Route>,
        recipes: HashMap<String, Recipe>,
        model_paths: HashMap<String, PathBuf>,
        mode: ExecutionMode,
        image: Option<String>,
        default_channel: Channel,
        store: Option<Store>,
        host_memory: Option<strixd_sysfs::HostMemory>,
        assignments: HashMap<String, Assignment>,
        resolver: TuneResolver,
        idle_ttl: Duration,
        sysfs_root: PathBuf,
    ) -> Self {
        Self::with_tune_resolver(
            budget,
            factory,
            routes,
            recipes,
            model_paths,
            mode,
            image,
            default_channel,
            store,
            host_memory,
            DEFAULT_WATCHDOG_INTERVAL,
            HEALTH_TIMEOUT,
            HEALTH_INTERVAL,
            assignments,
            resolver,
            idle_ttl,
            sysfs_root,
            Vec::new(),
            Vec::new(),
            HostGuardPolicy::default(),
            None,
        )
    }

    /// Longest constructor: every tunable plus the S-27 tune
    /// resolver the worker uses to resolve effective tunes and
    /// the catalog's first-run kits (S-60, surfaced by
    /// `GET /api/v1/recipes`).
    ///
    /// # Panics
    ///
    /// Panics when the worker thread cannot be spawned.
    #[allow(clippy::too_many_arguments)] // Backend construction is already flat; see `with_mode`.
    pub fn with_tune_resolver(
        budget: strixd_core::MemoryBudget,
        factory: strixd_runtime::AdapterFactory,
        routes: Vec<Route>,
        recipes: HashMap<String, Recipe>,
        model_paths: HashMap<String, PathBuf>,
        mode: ExecutionMode,
        image: Option<String>,
        default_channel: Channel,
        store: Option<Store>,
        host_memory: Option<strixd_sysfs::HostMemory>,
        watchdog_interval: Duration,
        health_timeout: Duration,
        health_interval: Duration,
        assignments: HashMap<String, Assignment>,
        resolver: TuneResolver,
        idle_ttl: Duration,
        sysfs_root: PathBuf,
        kits: Vec<strixd_core::CatalogKit>,
        shipped_tunes: Vec<Tune>,
        host_guard_policy: HostGuardPolicy,
        host_guard_probe: Option<strixd_runtime::HostGuardProbe>,
    ) -> Self {
        let watchdog_interval = if watchdog_interval.is_zero() {
            DEFAULT_WATCHDOG_INTERVAL
        } else {
            watchdog_interval
        };
        let health_timeout = if health_timeout.is_zero() {
            HEALTH_TIMEOUT
        } else {
            health_timeout
        };
        let health_interval = if health_interval.is_zero() {
            HEALTH_INTERVAL
        } else {
            health_interval
        };
        let event_bus = Arc::new(sse_bus::EventBus::new());
        let worker_event_bus = Arc::clone(&event_bus);
        let worker_sysfs_root = sysfs_root.clone();
        let (live_pool_bytes, host_ram_gib) = match &host_memory {
            Some(host) => (host.live_pool_bytes(), host.host_ram_gib()),
            None => (None, None),
        };
        let host_guard_snapshot = host_guard_snapshot_for(host_memory.as_ref());
        warn_if_host_guard_below_floor(host_guard_snapshot, host_guard_policy);
        let (sender, receiver) = tokio::sync::mpsc::channel::<BackendCommand>(64);
        let mut recipes_snapshot: Vec<Recipe> = recipes.values().cloned().collect();
        recipes_snapshot.sort_by(|left, right| left.id.cmp(&right.id));
        let container_image = image.clone();
        let container_images = Arc::new(std::sync::RwLock::new(BTreeMap::new()));
        let worker_container_images = Arc::clone(&container_images);
        let handle = std::thread::Builder::new()
            .name("strixd-scheduler".to_string())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("scheduler worker runtime");
                runtime.block_on(async move {
                    let mut scheduler = SlotScheduler::with_host_memory(
                        budget,
                        factory,
                        live_pool_bytes,
                        host_ram_gib,
                    )
                    .with_host_guard(host_guard_snapshot)
                    .with_host_guard_probe(host_guard_probe)
                    .with_host_guard_policy(host_guard_policy)
                    .with_idle_ttl(idle_ttl)
                    .with_live_probe(live_probe_for(sysfs_root));
                    // S-29 starter-completion wake: detached starter
                    // threads `try_send` here when an outcome parks;
                    // the loop below reconciles + replies waiters
                    // promptly instead of at the next tick.
                    let (wake_tx, wake_rx) = tokio::sync::mpsc::channel::<()>(64);
                    scheduler.set_completion_wake(wake_tx);
                    let mut worker = SchedulerWorker {
                        scheduler,
                        routes: routes
                            .into_iter()
                            .map(|route| (route.alias.clone(), route))
                            .collect(),
                        assignments,
                        quarantined: HashMap::new(),
                        recipes,
                        model_paths,
                        resolver,
                        shipped_tunes: shipped_tunes
                            .into_iter()
                            .map(|tune| (tune.id.clone(), tune))
                            .collect(),
                        quarantined_tunes: HashMap::new(),
                        tune_stamps: HashMap::new(),
                        orphan_tunes: HashMap::new(),
                        ports: HashMap::new(),
                        next_port: FIRST_SLOT_PORT,
                        mode,
                        image,
                        container_images: worker_container_images,
                        store,
                        waiters: HashMap::new(),
                        health_timeout,
                        health_interval,
                        event_bus: worker_event_bus,
                        sysfs_root: worker_sysfs_root,
                    };
                    worker.run(receiver, wake_rx, watchdog_interval).await;
                });
            })
            .expect("spawn scheduler worker thread");
        Self {
            sender: Some(sender),
            handle: Some(handle),
            recipes_snapshot,
            kits_snapshot: kits,
            mode,
            default_channel,
            container_image,
            container_images,
            event_bus,
        }
    }

    /// Execution mode every `Slot` launch through this backend uses.
    #[must_use]
    pub const fn execution_mode(&self) -> ExecutionMode {
        self.mode
    }

    /// Default `Channel` configured for this backend (`Runner`
    /// selection tier).
    #[must_use]
    pub const fn default_channel(&self) -> Channel {
        self.default_channel
    }

    /// Configured global fallback container image for container-mode
    /// launches.
    #[must_use]
    pub fn container_image(&self) -> Option<&str> {
        self.container_image.as_deref()
    }

    /// Per-engine/per-configuration container image map (#240).
    #[must_use]
    pub fn container_images(&self) -> BTreeMap<String, String> {
        self.container_images
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Installs the per-engine/per-configuration container image map
    /// (#240); takes effect for subsequent loads.
    pub fn set_container_images(&self, images: BTreeMap<String, String>) {
        *self
            .container_images
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = images;
    }

    /// Installs the shipped catalog tunes + load outcome at boot
    /// (W2-08/ADR-0007) and resolves once the worker applied it.
    /// Mirrors [`Self::set_quarantined_assignments`].
    pub async fn set_tune_state(
        &self,
        shipped: Vec<Tune>,
        outcome: TuneLoadOutcome,
    ) -> Result<(), GatewayError> {
        let Some(sender) = self.sender.clone() else {
            return Err(GatewayError::Backend(
                "scheduler backend is shut down".to_string(),
            ));
        };
        let (reply, response) = tokio::sync::oneshot::channel();
        sender
            .send(BackendCommand::SetTuneState {
                shipped,
                outcome,
                reply,
            })
            .await
            .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
        response
            .await
            .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))
    }

    /// Installs resolved `Recipe` component paths keyed by recipe id
    /// (boot catalog wiring) and confirms once the worker applied it.
    pub async fn set_component_paths(
        &self,
        paths: HashMap<String, LaunchComponents>,
    ) -> Result<(), GatewayError> {
        let Some(sender) = self.sender.clone() else {
            return Err(GatewayError::Backend(
                "scheduler backend is shut down".to_string(),
            ));
        };
        let (reply, response) = tokio::sync::oneshot::channel();
        sender
            .send(BackendCommand::SetComponentPaths { paths, reply })
            .await
            .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
        response
            .await
            .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))
    }

    /// Installs the boot-time quarantined-assignment snapshot
    /// (S-63) and resolves once the worker applied it.
    pub async fn set_quarantined_assignments(
        &self,
        entries: Vec<QuarantinedAssignment>,
    ) -> Result<(), GatewayError> {
        let Some(sender) = self.sender.clone() else {
            return Err(GatewayError::Backend(
                "scheduler backend is shut down".to_string(),
            ));
        };
        let (reply, response) = tokio::sync::oneshot::channel();
        sender
            .send(BackendCommand::SetQuarantinedAssignments { entries, reply })
            .await
            .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
        response
            .await
            .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))
    }
}

impl Drop for SchedulerBackend {
    fn drop(&mut self) {
        // Bounded graceful drain, timeout enforced on the DROP side:
        // a helper thread blocking-sends Shutdown{ack} and reports
        // the drain outcome over an std channel; Drop waits with
        // recv_timeout covering BOTH the send (a full 64-deep queue
        // waits for worker receives) and the ack. On timeout Drop
        // detaches both handles (helper + worker leak until process
        // exit, Engines keep running) instead of joining forever.
        // All failure paths converge here: helper panic/spawn
        // refusal (done channel closes -> recv errs), full channel,
        // retained per-call sender clones (harmless: exit is
        // ack-gated, not channel-close-gated), wedged worker.
        let sender = self.sender.take();
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
        // Derived shutdown budgets (S-06), numerically identical
        // to the historical bounds: the ack wait covers one
        // worst-case unload plus a stop-grace margin for the
        // blocking send/queue ahead of it; the done wait adds one
        // reap bound for the helper's report hop.
        let ack_budget_s = lifecycle_timeout_s(0, 1) + STOP_GRACE.as_secs();
        let done_budget_s = ack_budget_s + REAP_WAIT.as_secs();
        let helper = sender.as_ref().map(|sender| {
            let sender = sender.clone();
            std::thread::Builder::new()
                .name("strixd-scheduler-shutdown".to_string())
                .spawn(move || {
                    let _ = sender.blocking_send(BackendCommand::Shutdown { ack: ack_tx });
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_time()
                        .build();
                    let drained = runtime.is_ok_and(|runtime| {
                        runtime.block_on(async {
                            tokio::time::timeout(
                                std::time::Duration::from_secs(ack_budget_s),
                                ack_rx,
                            )
                            .await
                            .is_ok_and(|result| result.is_ok())
                        })
                    });
                    let _ = done_tx.send(drained);
                })
        });
        // No helper ran (spawn refused): report accurately, detach.
        let drained = if let Some(Ok(_helper)) = helper {
            done_rx
                .recv_timeout(std::time::Duration::from_secs(done_budget_s))
                .unwrap_or(false)
        } else {
            warn!("scheduler shutdown helper unavailable; detaching worker");
            false
        };
        if !drained {
            warn!("scheduler worker did not ack shutdown in time; detaching");
        }
        if let Some(handle) = self.handle.take()
            && drained
        {
            let _ = handle.join();
        }
        // Non-drained path: both handles dropped = threads detached.
        // `sender` (taken) lives until here; worker exit is
        // ack-gated, so live clones cannot block the happy path.
    }
}

/// One in-flight gateway `Ensure` awaiting its detached starter
/// (S-29): the worker registered the pending load and returned to
/// the command loop; completion (wake / tick / entry reconcile)
/// resolves every reply with the same result — joiners that
/// arrive while pending push their oneshot onto `replies` instead
/// of starting a second load. A reply whose receiver was dropped
/// (caller timeout/disconnect) simply fails to send; the entry
/// and the starter are unaffected.
struct PendingEnsure {
    /// Allocated slot port for the eventual `UpstreamTarget`.
    port: u16,
    /// Effective tune this pending load was started with: a joiner
    /// requesting a restart-class different tune is refused rather
    /// than handed the wrong process.
    tune: Tune,
    /// The resolved `Assignment` this load was started for:
    /// pin intent (S-25 mirror at finish) and the S-30 admission
    /// cap travel to the eventual `UpstreamTarget`.
    assignment: Assignment,
    /// Pre-load live-slot pid snapshot as
    /// `(snapshot existed, snapshot pid)` — the NEW-vs-REUSED
    /// identity for stored-pin restoration.
    snapshot_pid: (bool, Option<u32>),
    /// Originating call's clock, stamped into the settled slot.
    now_ms: i64,
    /// Original caller + joiners, in arrival order.
    replies: Vec<tokio::sync::oneshot::Sender<Result<UpstreamTarget, GatewayError>>>,
}

/// Clones a gateway error for fan-out to joiner replies (the
/// `Upstream`/`Io` transport variants stringify into `Backend` —
/// resolution errors are never built from those variants).
fn clone_gateway_error(error: &GatewayError) -> GatewayError {
    match error {
        GatewayError::AuthNotConfigured { bind } => GatewayError::AuthNotConfigured { bind: *bind },
        GatewayError::InvalidConfig(message) => GatewayError::InvalidConfig(message.clone()),
        GatewayError::Backend(message) => GatewayError::Backend(message.clone()),
        GatewayError::CrashLooping {
            slot_id,
            retry_after_secs,
        } => GatewayError::CrashLooping {
            slot_id: slot_id.clone(),
            retry_after_secs: *retry_after_secs,
        },
        GatewayError::SlotNotReady { slot_id } => GatewayError::SlotNotReady {
            slot_id: slot_id.clone(),
        },
        GatewayError::SlotNotFound(slot_id) => GatewayError::SlotNotFound(slot_id.clone()),
        GatewayError::SlotInUse { slot_id, in_use } => GatewayError::SlotInUse {
            slot_id: slot_id.clone(),
            in_use: *in_use,
        },
        GatewayError::AssignmentQuarantined { name, reason } => {
            GatewayError::AssignmentQuarantined {
                name: name.clone(),
                reason: reason.clone(),
            }
        }
        GatewayError::Upstream(error) => GatewayError::Backend(error.to_string()),
        GatewayError::HttpClient(message) => GatewayError::HttpClient(message.clone()),
        GatewayError::Io(error) => GatewayError::Backend(error.to_string()),
    }
}

/// Sends one shared load result to every waiter reply (original
/// caller + joiners). Send failures (dropped receivers) are
/// ignored by construction.
fn reply_to_all(
    replies: Vec<tokio::sync::oneshot::Sender<Result<UpstreamTarget, GatewayError>>>,
    result: &Result<UpstreamTarget, GatewayError>,
) {
    for reply in replies {
        let item = match result {
            Ok(target) => Ok(target.clone()),
            Err(error) => Err(clone_gateway_error(error)),
        };
        let _ = reply.send(item);
    }
}

struct SchedulerWorker {
    scheduler: SlotScheduler,
    routes: HashMap<String, Route>,
    /// Persistent `Assignment`s by name (S-25): `Route`s (and
    /// assignment-named models) resolve through this map.
    assignments: HashMap<String, Assignment>,
    /// Invalid persisted `Assignment` entries quarantined at load
    /// (S-63) by name: excluded from resolution, refused with a
    /// structured error when named.
    quarantined: HashMap<String, QuarantinedAssignment>,
    recipes: HashMap<String, Recipe>,
    model_paths: HashMap<String, PathBuf>,
    /// S-26/S-27 tune resolver (catalog tunes + legacy v1 fields).
    resolver: TuneResolver,
    /// Immutable shipped catalog tunes by id (W2-08/ADR-0007):
    /// the `default` every snapshot and restore compares
    /// against. The resolver's copy may carry an applied edit;
    /// this map never changes after construction.
    shipped_tunes: HashMap<String, Tune>,
    /// Quarantined tune edits by id (W2-08): rows refused at
    /// load or apply; their snapshots report the reason.
    quarantined_tunes: HashMap<String, String>,
    /// Stored stamps for ids whose edit-time stamp drifted from
    /// the current shipped stamp (W2-08): drives
    /// `default_updated` without re-reading the store.
    tune_stamps: HashMap<String, String>,
    /// Dormant edited rows (id absent from the catalog) by id:
    /// `(values, stamp)` as loaded at boot (W2-08).
    orphan_tunes: HashMap<String, (Tune, String)>,
    ports: HashMap<String, u16>,
    next_port: u16,
    mode: ExecutionMode,
    image: Option<String>,
    /// Per-engine/per-configuration container image map (#240),
    /// shared with the backend handle.
    container_images: Arc<std::sync::RwLock<BTreeMap<String, String>>>,
    /// Best-effort `Slot` persistence sink (`None` = memory only).
    store: Option<Store>,
    /// In-flight `Ensure` waiters keyed by slot id (S-29).
    waiters: HashMap<String, PendingEnsure>,
    /// Per-load health wait handed to the scheduler at begin.
    health_timeout: Duration,
    /// Per-load health poll cadence handed to the scheduler.
    health_interval: Duration,
    /// Shared SSE event bus (S-41): the tick publishes telemetry
    /// snapshots and slot tombstones onto it.
    event_bus: Arc<sse_bus::EventBus>,
    /// sysfs root for tick telemetry reads (S-41).
    sysfs_root: PathBuf,
}

/// Converts a live `Slot` into its persisted shape. `created_at`
/// and `last_used_at` share the supplied `now_ms`; upserts preserve
/// the stored row's original `created_at`.
fn slot_record(slot: &Slot, now_ms: i64) -> SlotRecord {
    SlotRecord {
        id: slot.id.clone(),
        recipe_id: slot.recipe_id.clone(),
        engine: slot.engine.as_str().to_string(),
        state: slot.state.as_str().to_string(),
        pinned: slot.pinned,
        estimated_ram_bytes: i64::try_from(slot.estimated_ram_bytes).unwrap_or(i64::MAX),
        pid: slot.pid,
        last_used_at_unix_ms: slot.last_used_at_unix_ms,
        created_at: now_ms,
        failure_reason: None,
    }
}

/// Converts a core `Assignment` to its persisted record at
/// `now_ms` (fresh-write shape; upserts preserve `created_at`).
#[must_use]
pub fn assignment_record_from_core(assignment: &Assignment, now_ms: i64) -> AssignmentRecord {
    let overrides_json = if assignment.overrides.is_empty() {
        None
    } else {
        serde_json::to_value(&assignment.overrides)
            .ok()
            .map(|mut value| {
                redact_persisted_secrets(&mut value);
                serde_json::to_string(&value).unwrap_or_default()
            })
    };
    AssignmentRecord {
        name: assignment.name.clone(),
        recipe_id: assignment.recipe_id.clone(),
        tune_ref: assignment.tune_ref.clone(),
        execution_mode: assignment.execution_mode.map(|mode| match mode {
            ExecutionMode::Native => "native".to_string(),
            ExecutionMode::Container => "container".to_string(),
        }),
        pinned: assignment.pinned,
        priority: assignment.priority,
        max_inflight: assignment.max_inflight.map(i64::from),
        overrides_json,
        created_at: now_ms,
        updated_at: now_ms,
    }
}

/// Applies every write-edge redaction layer to a value that is
/// about to be persisted verbatim (SQLite/WAL): key-name projection,
/// free-text secret scan, and argv flag/value masking (`#262`).
pub(crate) fn redact_persisted_secrets(value: &mut Value) {
    strixd_core::redaction::redact_text_tree(value);
    strixd_core::redaction::redact_config(value);
    api::redact_secret_argv(value);
}

/// Serializes one `Tune` for persistence (store `tune_json`) with
/// secret-bearing extra-args redacted at the write edge (`#262`).
pub(crate) fn tune_record_json(tune: &Tune) -> String {
    let mut value = serde_json::to_value(tune).unwrap_or(Value::Null);
    redact_persisted_secrets(&mut value);
    serde_json::to_string(&value).unwrap_or_default()
}

/// Operator-facing view of one catalog `Tune` (W2-08/ADR-0007):
/// the shipped `default`, the currently `active` values (the
/// edit when one applies, else the default), and the edit
/// stamps. `default` is `None` only for a persisted orphan row
/// whose id left the catalog. `seed_stamp` is the stamp of the
/// active row (the shipped stamp while unedited).
#[derive(Debug, Clone, PartialEq)]
pub struct TuneSnapshot {
    pub id: String,
    pub active: Tune,
    pub default: Option<Tune>,
    pub edited: bool,
    pub default_updated: bool,
    pub seed_stamp: String,
    /// Quarantine reason when the persisted edit was refused at
    /// load (the active values then fall back to `default`).
    pub quarantined: Option<String>,
}

/// One persisted `Tune` row quarantined at load (W2-07/ADR-0007,
/// S-63 discipline): excluded from resolution while the rest of
/// the store keeps serving; naming it surfaces `reason`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct QuarantinedTune {
    pub id: String,
    /// Why the entry was refused at load.
    pub reason: String,
}

/// Outcome of reconciling persisted `Tune` rows against the
/// shipped catalog (W2-07/ADR-0007).
#[derive(Debug, Default)]
pub struct TuneLoadOutcome {
    /// Operator edits applied to the resolver (marked
    /// `seeded-edit` provenance).
    pub edited: Vec<String>,
    /// Shipped Tunes whose stored stamp no longer matches the
    /// current shipped values while an edit is active.
    pub default_updated: Vec<String>,
    /// Rows refused for active resolution (corrupt or contradicting
    /// their stamp); persisted rows are never deleted.
    pub quarantined: Vec<QuarantinedTune>,
    /// Edited-row ids absent from the shipped catalog (kept
    /// dormant, never resolved).
    pub orphaned: Vec<String>,
    /// Stored stamps keyed by tune id for rows whose stamp
    /// differs from the current shipped stamp (empty while
    /// nothing drifted). Carried so the backend worker can
    /// report `default_updated` without re-reading the store.
    pub stamps: HashMap<String, String>,
    /// Dormant edited rows (id absent from the catalog) keyed by
    /// id, values + stamp, so snapshots can report them without
    /// re-reading the store (W2-08).
    pub orphan_rows: HashMap<String, (Tune, String)>,
}

/// Reconciles persisted `Tune` rows against the shipped catalog
/// tunes (ADR-0007 edited-in-place load):
///
/// - unedited rows refresh to the current shipped values/stamp
///   (upserted best-effort when a store is supplied);
/// - edited rows apply only when stamped and different from the
///   current shipped values; `seed_stamp` mismatch with the
///   current shipped stamp lands the id in `default_updated`
///   (the edit still wins);
/// - edits equal to the shipped tuple drop to unedited;
/// - stamp-less/contradicting or corrupt rows quarantine with a
///   reason (row preserved; shipped values stay active);
/// - rows for ids absent from the catalog stay dormant
///   (`orphaned`) and never resolve;
/// - catalog tunes absent from the store seed as unedited rows.
///
/// The shipped map is never mutated by a bad row.
pub async fn load_tunes_from_store(
    records: impl IntoIterator<Item = TuneRecord>,
    catalog: &[(String, Tune)],
    resolver: &mut TuneResolver,
    store: Option<&Store>,
) -> TuneLoadOutcome {
    let shipped: std::collections::HashMap<&str, &Tune> = catalog
        .iter()
        .map(|(id, tune)| (id.as_str(), tune))
        .collect();
    let mut outcome = TuneLoadOutcome::default();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for record in records {
        seen.insert(record.id.clone());
        let Some(shipped_tune) = shipped.get(record.id.as_str()) else {
            if record.edited {
                outcome.orphaned.push(record.id.clone());
                // Carry the dormant values for snapshots (W2-08):
                // parse best-effort — a corrupt orphan stays
                // unparseable and simply never surfaces a row.
                if let Ok(tune) = Tune::from_json(&record.tune_json)
                    && tune.id == record.id
                {
                    outcome
                        .orphan_rows
                        .insert(record.id.clone(), (tune, record.seed_stamp.clone()));
                }
            }
            continue;
        };
        let shipped_stamp = shipped_tune.seed_stamp();
        reconcile_tune_record(
            record,
            shipped_tune,
            &shipped_stamp,
            resolver,
            store,
            &mut outcome,
        )
        .await;
    }
    seed_absent_tunes(catalog, &seen, store).await;
    outcome.edited.sort();
    outcome.default_updated.sort();
    outcome.orphaned.sort();
    outcome
        .quarantined
        .sort_by(|left, right| left.id.cmp(&right.id));
    outcome
}

/// Reconciles one persisted row whose id exists in the catalog
/// (see [`load_tunes_from_store`]).
async fn reconcile_tune_record(
    record: TuneRecord,
    shipped_tune: &Tune,
    shipped_stamp: &str,
    resolver: &mut TuneResolver,
    store: Option<&Store>,
    outcome: &mut TuneLoadOutcome,
) {
    if !record.edited {
        // Refresh unedited rows to the current shipped values.
        let fresh = TuneRecord {
            id: record.id.clone(),
            tune_json: tune_record_json(shipped_tune),
            seed_stamp: shipped_stamp.to_string(),
            edited: false,
            created_at: record.created_at,
            updated_at: now_unix_ms(),
        };
        if (fresh.tune_json != record.tune_json || fresh.seed_stamp != record.seed_stamp)
            && let Some(store) = store
            && let Err(error) = store.upsert_tune(&fresh).await
        {
            warn!(
                error = %error,
                tune = %record.id,
                "failed to persist refreshed tune seed (continuing)"
            );
        }
        return;
    }
    // Edited rows require a stamp (ADR-0007): a stamp-less
    // frozen copy never wins over shipped values.
    if record.seed_stamp.trim().is_empty() {
        outcome.quarantined.push(QuarantinedTune {
            id: record.id.clone(),
            reason: "edited tune row has no seed stamp; shipped values win".to_string(),
        });
        return;
    }
    let stored = match Tune::from_json(&record.tune_json) {
        Ok(tune) => tune,
        Err(error) => {
            outcome.quarantined.push(QuarantinedTune {
                id: record.id.clone(),
                reason: format!("invalid edited tune_json: {error}"),
            });
            return;
        }
    };
    if stored.id != record.id {
        outcome.quarantined.push(QuarantinedTune {
            id: record.id.clone(),
            reason: format!(
                "edited tune_json id {:?} does not match row id {:?}",
                stored.id, record.id
            ),
        });
        return;
    }
    if stored == *shipped_tune {
        // Edit-back to the shipped tuple drops the edit.
        let fresh = TuneRecord {
            id: record.id.clone(),
            tune_json: tune_record_json(&stored),
            seed_stamp: shipped_stamp.to_string(),
            edited: false,
            created_at: record.created_at,
            updated_at: now_unix_ms(),
        };
        if let Some(store) = store
            && let Err(error) = store.upsert_tune(&fresh).await
        {
            warn!(
                error = %error,
                tune = %record.id,
                "failed to persist tune edit drop (continuing)"
            );
        }
        return;
    }
    if record.seed_stamp != shipped_stamp {
        outcome.default_updated.push(record.id.clone());
        outcome
            .stamps
            .insert(record.id.clone(), record.seed_stamp.clone());
    }
    // #262: scrub legacy rows that still hold raw argv secrets; the
    // live in-memory resolver keeps the parsed values for this boot.
    let persisted_json = tune_record_json(&stored);
    if persisted_json != record.tune_json
        && let Some(store) = store
        && let Err(error) = store
            .upsert_tune(&TuneRecord {
                id: record.id.clone(),
                tune_json: persisted_json,
                seed_stamp: record.seed_stamp.clone(),
                edited: record.edited,
                created_at: record.created_at,
                updated_at: now_unix_ms(),
            })
            .await
    {
        warn!(
            error = %error,
            tune = %record.id,
            "failed to persist redacted tune row (continuing)"
        );
    }
    resolver.set_tune_override(stored);
    resolver.mark_edited(&record.id);
    outcome.edited.push(record.id.clone());
}

/// Seeds catalog tunes absent from the store (fresh DB / new
/// catalog entries) as unedited rows mirroring shipped values.
async fn seed_absent_tunes(
    catalog: &[(String, Tune)],
    seen: &std::collections::HashSet<String>,
    store: Option<&Store>,
) {
    let Some(store) = store else {
        return;
    };
    let now_ms = now_unix_ms();
    for (id, tune) in catalog {
        if seen.contains(id) {
            continue;
        }
        let fresh = TuneRecord {
            id: id.clone(),
            tune_json: tune_record_json(tune),
            seed_stamp: tune.seed_stamp(),
            edited: false,
            created_at: now_ms,
            updated_at: now_ms,
        };
        if let Err(error) = store.upsert_tune(&fresh).await {
            warn!(
                error = %error,
                tune = %id,
                "failed to seed tune row (continuing)"
            );
        }
    }
}

/// One invalid persisted `Assignment` entry quarantined at load
/// (S-63): excluded from active resolution while the rest of the
/// store keeps serving. Naming it returns a structured error
/// carrying `reason`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct QuarantinedAssignment {
    pub name: String,
    /// Why the entry was refused at load.
    pub reason: String,
}

/// Outcome of loading persisted `Assignment`s (S-63): the valid
/// active map, quarantined entries with reasons, and the count of
/// unbound assignments migrated to derived tunes.
#[derive(Debug, Default)]
pub struct AssignmentLoadOutcome {
    pub assignments: HashMap<String, Assignment>,
    pub quarantined: Vec<QuarantinedAssignment>,
    pub bound: usize,
}

/// Strictly converts a persisted `Assignment` record back to the
/// core type (S-63). Unlike the old lossy conversion, no invalid
/// operator-edited column is silently coerced to a default: a bad
/// `execution_mode`, unparseable/unknown-key `overrides_json`,
/// out-of-range `max_inflight`/`priority`, malformed name or
/// `tune_ref` is an `Err(reason)` the loader quarantines.
pub fn assignment_from_record(record: &AssignmentRecord) -> Result<Assignment, String> {
    let execution_mode = match record.execution_mode.as_deref() {
        None => None,
        Some("native") => Some(ExecutionMode::Native),
        Some("container") => Some(ExecutionMode::Container),
        Some(other) => {
            return Err(format!(
                "invalid execution_mode {other:?}: expected `native` or `container`"
            ));
        }
    };
    let overrides = match record.overrides_json.as_deref() {
        None => TuneOverrides::default(),
        Some(raw) => TuneOverrides::from_json(raw)
            .map_err(|error| format!("invalid overrides_json: {error}"))?,
    };
    let max_inflight = match record.max_inflight {
        None => None,
        Some(value) => match u32::try_from(value) {
            Ok(0) | Err(_) => {
                return Err(format!(
                    "invalid max_inflight {value}: must be within 1..={}",
                    u32::MAX
                ));
            }
            Ok(value) => Some(value),
        },
    };
    let assignment = Assignment {
        name: record.name.clone(),
        recipe_id: record.recipe_id.clone(),
        tune_ref: record.tune_ref.clone(),
        execution_mode,
        pinned: record.pinned,
        priority: record.priority,
        overrides,
        max_inflight,
    };
    assignment.validate().map_err(|error| error.to_string())?;
    Ok(assignment)
}

/// Validates an `Assignment` binding against the catalog and tune
/// resolver (S-26/S-27/S-63): the recipe must exist and the
/// effective tune must resolve. An unbound slim recipe defaults to
/// the derived tune id (`recipe.id` with `/` -> `-`) when that tune
/// exists. Shared by API route-creation validation and load-time
/// quarantine so both apply identical rules.
fn resolve_assignment_binding<S: std::hash::BuildHasher>(
    mut assignment: Assignment,
    recipes: &HashMap<String, Recipe, S>,
    resolver: &TuneResolver,
) -> Result<Assignment, String> {
    let recipe = recipes
        .get(&assignment.recipe_id)
        .ok_or_else(|| format!("recipe {} not found", assignment.recipe_id))?;
    // Try the binding as-is first: a normalized legacy v1
    // recipe resolves through its own legacy tune selection
    // even with no Assignment.tune_ref. Only when that fails
    // and the caller supplied no tune_ref does the slim-recipe
    // derived-tune default apply.
    if resolver.effective_tune(recipe, &assignment).is_err() && assignment.tune_ref.is_none() {
        let derived = strixd_core::derived_tune_id(&recipe.id);
        if resolver.has_tune(&derived) {
            assignment.tune_ref = Some(derived);
        }
    }
    resolver
        .effective_tune(recipe, &assignment)
        .map_err(|error| error.to_string())?;
    Ok(assignment)
}

/// Loads persisted `Assignment` records into active and
/// quarantined sets (S-63): shape-invalid records are quarantined
/// with their decode/validation reason before any migration runs;
/// shape-valid unbound records are bound to derived tunes
/// (persisting best-effort, S-26); remaining records whose binding
/// still fails (missing recipe, dangling `tune_ref`, engine
/// mismatch, unresolvable overrides) are quarantined with the
/// resolver's reason. Active assignments keep serving; the caller
/// installs the returned quarantine snapshot on the backend.
pub async fn load_assignments_from_store<S: std::hash::BuildHasher + Default>(
    records: impl IntoIterator<Item = AssignmentRecord>,
    recipes: &HashMap<String, Recipe, S>,
    resolver: &TuneResolver,
    store: Option<&Store>,
) -> AssignmentLoadOutcome {
    let mut active: HashMap<String, Assignment, S> = HashMap::with_hasher(S::default());
    let mut quarantined: Vec<QuarantinedAssignment> = Vec::new();
    for record in records {
        match assignment_from_record(&record) {
            Ok(assignment) => {
                active.insert(assignment.name.clone(), assignment);
            }
            Err(reason) => {
                quarantined.push(QuarantinedAssignment {
                    name: record.name.clone(),
                    reason,
                });
            }
        }
    }
    let bound = bind_unbound_assignments(&mut active, recipes, resolver, store).await;
    let names: Vec<String> = active.keys().cloned().collect();
    for name in names {
        let Some(assignment) = active.get(&name).cloned() else {
            continue;
        };
        match resolve_assignment_binding(assignment, recipes, resolver) {
            Ok(validated) => {
                active.insert(name, validated);
            }
            Err(reason) => {
                active.remove(&name);
                quarantined.push(QuarantinedAssignment { name, reason });
            }
        }
    }
    quarantined.sort_by(|left, right| left.name.cmp(&right.name));
    AssignmentLoadOutcome {
        assignments: active.into_iter().collect(),
        quarantined,
        bound,
    }
}

/// Binds persisted `Assignment`s with no `tune_ref` to the derived
/// tune id (`recipe.id` with `/` -> `-`) when the loaded catalog has
/// that tune (S-26 slim-break migration). Returns the number bound;
/// each binding is persisted best-effort (a store failure warns and
/// leaves the in-memory assignment bound).
pub async fn bind_unbound_assignments<S: std::hash::BuildHasher>(
    assignments: &mut HashMap<String, Assignment, S>,
    recipes: &HashMap<String, Recipe, S>,
    resolver: &TuneResolver,
    store: Option<&Store>,
) -> usize {
    let now_ms = now_unix_ms();
    let mut bound = 0;
    for assignment in assignments.values_mut() {
        if assignment.tune_ref.is_some() {
            continue;
        }
        let Some(recipe) = recipes.get(&assignment.recipe_id) else {
            continue;
        };
        // Preserve a normalized legacy v1 recipe's own tune
        // selection (its legacy `tune_ref` or synthesized fields)
        // when the unbound assignment already resolves; only a
        // genuinely unbound slim recipe gets the derived default.
        if resolver.effective_tune(recipe, assignment).is_ok() {
            continue;
        }
        let derived = strixd_core::derived_tune_id(&recipe.id);
        if !resolver.has_tune(&derived) {
            continue;
        }
        let mut candidate = assignment.clone();
        candidate.tune_ref = Some(derived.clone());
        if resolver.effective_tune(recipe, &candidate).is_err() {
            continue;
        }
        assignment.tune_ref = Some(derived.clone());
        let name = assignment.name.clone();
        bound += 1;
        if let Some(store) = store {
            match store
                .update_assignment_tune_ref(&name, &derived, now_ms)
                .await
            {
                Ok(true) => {}
                Ok(false) => warn!(
                    assignment = %name,
                    "unbound assignment row not found; keeping derived tune binding in memory only"
                ),
                Err(error) => warn!(
                    assignment = %name,
                    error = %error,
                    "failed to persist derived tune binding for unbound assignment (continuing in memory)"
                ),
            }
        }
    }
    bound
}

/// Counts from one [`backfill_assignments`] pass (S-25).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BackfillOutcome {
    /// Assignments upserted from legacy route rows.
    pub assignments_upserted: usize,
    /// Route rows rewired with `assignment_name`.
    pub routes_updated: usize,
    /// Legacy rows skipped (empty/unparseable `recipe_ids_json`):
    /// they stay unresolvable (NULL `assignment_name`).
    pub skipped: usize,
}

/// Boot backfill (S-25, ADR-0005 Q3): rewires every persisted
/// `Route` row still carrying NULL `assignment_name`:
///
/// - an `Assignment` named `alias` with `recipe_id :=
///   recipe_ids[0]` and `pinned` seeded from the persisted `Slot`
///   row for `slot_id_for_assignment(alias)` (else false) is
///   upserted;
/// - the route row gains `assignment_name := alias` and
///   `legacy_recipe_ids_json := json(recipe_ids[1..])` (or NULL).
///
/// Idempotent: rewired rows are skipped on later passes. Rows
/// with an empty (or unparseable) legacy list are skipped with a
/// warning and counted — their route stays unresolvable. Any
/// store failure propagates; `serve` refuses to start on it
/// (a half-migrated route set must not serve silently).
///
/// # Errors
///
/// Bubbles up the underlying [`strixd_store::StoreError`].
pub async fn backfill_assignments(
    store: &Store,
) -> Result<BackfillOutcome, strixd_store::StoreError> {
    let mut outcome = BackfillOutcome::default();
    let now_ms = now_unix_ms();
    for mut row in store.list_routes().await? {
        if row.assignment_name.is_some() {
            continue;
        }
        let recipe_ids: Vec<String> = match serde_json::from_str::<Vec<String>>(
            &row.recipe_ids_json,
        ) {
            Ok(ids) => ids,
            Err(error) => {
                warn!(
                    alias = %row.alias,
                    error = %error,
                    "skipping legacy route row with unparseable recipe_ids_json in assignment backfill"
                );
                outcome.skipped += 1;
                continue;
            }
        };
        let Some(recipe_id) = recipe_ids.first().cloned() else {
            warn!(
                alias = %row.alias,
                "skipping broken legacy route row with empty recipe_ids in assignment backfill (route stays unresolvable)"
            );
            outcome.skipped += 1;
            continue;
        };
        let pinned = match store.get_slot(&slot_id_for_assignment(&row.alias)).await {
            Ok(Some(stored)) => stored.pinned,
            Ok(None) => false,
            Err(error) => {
                // S-25 fix: a read ERROR (not an absent row) must
                // not seed pinned=false permanently — skip this
                // route (counted) and retry on the next boot.
                warn!(
                    alias = %row.alias,
                    error = %error,
                    "failed to read persisted slot pin for assignment backfill; skipping route (retried next boot)"
                );
                outcome.skipped += 1;
                continue;
            }
        };
        let assignment = Assignment {
            name: row.alias.clone(),
            recipe_id,
            tune_ref: None,
            execution_mode: None,
            pinned,
            priority: None,
            overrides: TuneOverrides::default(),
            max_inflight: None,
        };
        store
            .upsert_assignment(&assignment_record_from_core(&assignment, now_ms))
            .await?;
        outcome.assignments_upserted += 1;
        row.assignment_name = Some(row.alias.clone());
        row.legacy_recipe_ids_json = if recipe_ids.len() > 1 {
            serde_json::to_string(&recipe_ids[1..]).ok()
        } else {
            None
        };
        row.updated_at = now_ms;
        store.update_route(&row).await?;
        outcome.routes_updated += 1;
    }
    info!(
        assignments_upserted = outcome.assignments_upserted,
        routes_updated = outcome.routes_updated,
        skipped = outcome.skipped,
        "assignment backfill complete (S-25)"
    );
    Ok(outcome)
}

/// Counts from one [`backfill_route_chains`] pass (issue #281).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BackfillChainOutcome {
    /// Route rows upgraded with an ordered failover chain.
    pub routes_updated: usize,
    /// Implicit fallback Assignments created for those chains.
    pub assignments_created: usize,
    /// Rows skipped (broken/legacy tail or chain-limit violation).
    pub skipped: usize,
}

/// Extracts the legacy recipe tail for a Route row awaiting chain
/// backfill: `legacy_recipe_ids_json` wins when present, otherwise
/// `recipe_ids_json[1..]` is used.
fn legacy_route_tail(row: &strixd_store::RouteRecord) -> Result<Vec<String>, String> {
    match row.legacy_recipe_ids_json.as_deref() {
        Some(raw) => serde_json::from_str::<Vec<String>>(raw).map_err(|error| error.to_string()),
        None => match serde_json::from_str::<Vec<String>>(&row.recipe_ids_json) {
            Ok(ids) if ids.len() > 1 => Ok(ids[1..].to_vec()),
            Ok(_) => Ok(Vec::new()),
            Err(error) => Err(error.to_string()),
        },
    }
}

enum FallbackChainOutcome {
    Ready { names: Vec<String>, created: usize },
    Conflict,
}

/// Creates the implicit fallback Assignment rows for one legacy tail
/// (or notes an existing derived name bound to a different Recipe as
/// a conflict, rolling back rows created in this pass).
async fn ensure_fallback_assignments(
    store: &Store,
    alias: &str,
    tail: &[String],
    now_ms: i64,
) -> Result<FallbackChainOutcome, strixd_store::StoreError> {
    let mut names = Vec::with_capacity(tail.len());
    let mut created_here: Vec<String> = Vec::new();
    for (index, recipe_id) in tail.iter().enumerate() {
        let name = strixd_core::fallback_assignment_name(alias, index + 2);
        match store.get_assignment(&name).await {
            Ok(Some(existing)) => {
                if existing.recipe_id != *recipe_id {
                    warn!(
                        alias = %alias,
                        assignment = %name,
                        "skipping chain backfill: derived fallback name already bound to a different recipe"
                    );
                    for created in created_here {
                        let _ = store.delete_assignment(&created).await;
                    }
                    return Ok(FallbackChainOutcome::Conflict);
                }
            }
            Ok(None) => {
                let assignment = Assignment {
                    name: name.clone(),
                    recipe_id: recipe_id.clone(),
                    tune_ref: None,
                    execution_mode: None,
                    pinned: false,
                    priority: None,
                    overrides: TuneOverrides::default(),
                    max_inflight: None,
                };
                let record = assignment_record_from_core(&assignment, now_ms);
                store.upsert_assignment(&record).await?;
                created_here.push(name.clone());
            }
            Err(error) => return Err(error),
        }
        names.push(name);
    }
    Ok(FallbackChainOutcome::Ready {
        names,
        created: created_here.len(),
    })
}

/// Boot migration (issue #281): converts persisted legacy
/// `recipe_ids[1..]` / `legacy_recipe_ids_json` tails into real
/// ordered fallback `Assignment` rows and records them on the Route
/// (`fallback_assignment_names_json`, `owns_assignments = 1`).
/// Idempotent: Routes that already carry a chain (or have no tail)
/// are left untouched. The legacy mirror column is preserved for
/// one-release compatibility.
///
/// # Errors
///
/// Bubbles up the underlying [`strixd_store::StoreError`].
pub async fn backfill_route_chains(
    store: &Store,
) -> Result<BackfillChainOutcome, strixd_store::StoreError> {
    let mut outcome = BackfillChainOutcome::default();
    let now_ms = now_unix_ms();
    for mut row in store.list_routes().await? {
        if row.fallback_assignment_names_json.is_some() {
            continue;
        }
        let Some(assignment_name) = row.assignment_name.clone() else {
            continue;
        };
        let tail = match legacy_route_tail(&row) {
            Ok(tail) => tail,
            Err(error) => {
                warn!(
                    alias = %row.alias,
                    error = %error,
                    "skipping legacy route with unparseable tail during chain backfill"
                );
                outcome.skipped += 1;
                continue;
            }
        };
        if tail.is_empty() {
            continue;
        }
        if 1 + tail.len() > strixd_core::MAX_ROUTE_CHAIN_LEN {
            warn!(
                alias = %row.alias,
                entries = 1 + tail.len(),
                "skipping legacy route chain exceeding MAX_ROUTE_CHAIN_LEN during backfill"
            );
            outcome.skipped += 1;
            continue;
        }
        let (fallback_names, created) =
            match ensure_fallback_assignments(store, &row.alias, &tail, now_ms).await? {
                FallbackChainOutcome::Ready { names, created } => (names, created),
                FallbackChainOutcome::Conflict => {
                    outcome.skipped += 1;
                    continue;
                }
            };
        let Some(fallback_json) = serde_json::to_string(&fallback_names).ok() else {
            warn!(
                alias = %row.alias,
                "skipping chain backfill: could not encode fallback assignment names"
            );
            outcome.skipped += 1;
            continue;
        };
        row.fallback_assignment_names_json = Some(fallback_json);
        row.owns_assignments = assignment_name == row.alias;
        row.updated_at = now_ms;
        store.update_route(&row).await?;
        outcome.routes_updated += 1;
        outcome.assignments_created += created;
    }
    info!(
        routes_updated = outcome.routes_updated,
        assignments_created = outcome.assignments_created,
        skipped = outcome.skipped,
        "route failover chain backfill complete"
    );
    Ok(outcome)
}

/// Mirrors one `Slot` lifecycle event into the store, best-effort:
/// a store-write failure logs a warning and is otherwise ignored,
/// so persistence can never fail the load/pin/unload that
/// triggered it (S-01 acceptance). Infallible by construction.
async fn persist_slot_best_effort(store: Option<&Store>, record: &SlotRecord) {
    let Some(store) = store else {
        return;
    };
    if let Err(error) = store.upsert_slot(record).await {
        warn!(
            slot_id = %record.id,
            recipe_id = %record.recipe_id,
            error = %error,
            "failed to persist slot record (continuing without persistence)"
        );
    }
}

/// Deletes one persisted `Slot` row, best-effort (warn on failure).
async fn delete_slot_best_effort(store: Option<&Store>, slot_id: &str) {
    let Some(store) = store else {
        return;
    };
    if let Err(error) = store.delete_slot(slot_id).await {
        warn!(
            slot_id,
            error = %error,
            "failed to delete persisted slot record (continuing)"
        );
    }
}

impl SchedulerWorker {
    /// Allocates a free port for `alias`, scanning sequentially
    /// from the cursor and SKIPPING ports already assigned to other
    /// aliases or currently occupied on the host. Returns `None`
    /// on exhaustion (never wraps onto a live engine's port).
    ///
    /// Occupancy is probed at allocation time (`CodeRabbit` #93
    /// finding 2): after a daemon exit, a surviving `Engine`
    /// listener can still hold 19000; a fresh worker must not
    /// reuse it — the new spawn would fail to bind, or health
    /// polls would hit the stale engine. The probe is a
    /// try-bind that is immediately released; the port is only
    /// morally reserved afterwards (a narrow race remains).
    fn port_for(&mut self, alias: &str) -> Option<u16> {
        if let Some(port) = self.ports.get(alias) {
            return Some(*port);
        }
        let span = LAST_SLOT_PORT - FIRST_SLOT_PORT + 1;
        for offset in 0..span {
            let candidate = FIRST_SLOT_PORT + ((self.next_port - FIRST_SLOT_PORT + offset) % span);
            if self.ports.values().any(|assigned| *assigned == candidate) {
                continue;
            }
            if !slot_port_available(candidate) {
                warn!(
                    port = candidate,
                    "slot port occupied on host; skipping in allocator"
                );
                continue;
            }
            self.ports.insert(alias.to_string(), candidate);
            self.next_port = if candidate >= LAST_SLOT_PORT {
                FIRST_SLOT_PORT
            } else {
                candidate + 1
            };
            return Some(candidate);
        }
        None
    }

    /// Mirrors a pin change into the persisted `Slot` row,
    /// best-effort (warn on failure, never fail the pin). When the
    /// row is missing (the load-time write failed), the record is
    /// built from the live scheduler snapshot instead of being
    /// skipped (`CodeRabbit` #93 finding 4).
    async fn persist_pin_best_effort(&mut self, slot_id: &str, pinned: bool) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let existing = match store.get_slot(slot_id).await {
            Ok(row) => row,
            Err(error) => {
                warn!(
                    slot_id,
                    error = %error,
                    "failed to load persisted slot for pin update (continuing)"
                );
                None
            }
        };
        let mut record;
        if let Some(stored) = existing {
            record = stored;
        } else {
            let Some(live) = self
                .scheduler
                .list_slots()
                .into_iter()
                .find(|slot| slot.id == slot_id)
            else {
                return;
            };
            record = slot_record(&live, now_unix_ms());
        }
        record.pinned = pinned;
        if let Err(error) = store.upsert_slot(&record).await {
            warn!(
                slot_id,
                error = %error,
                "failed to persist slot pin (continuing without persistence)"
            );
        }
    }

    /// Resolves a slot id back to its `Assignment` name by the
    /// injective `slot_id_for_assignment` encoding (S-25 fix).
    fn assignment_name_for_slot(&self, slot_id: &str) -> Option<String> {
        self.assignments
            .keys()
            .find(|name| slot_id_for_assignment(name) == slot_id)
            .cloned()
    }

    /// Writes an operator pin change back to the owning
    /// `Assignment`'s persistent intent (S-25 fix round): the
    /// in-memory worker map updates first (so subsequent loads
    /// this process mirror the new intent immediately), then the
    /// store row best-effort (warn on failure, never fail the
    /// pin — the slots-sink pattern). No matching assignment
    /// (slot loaded by another path) = no-op. Flap semantics are
    /// untouched: the operator `pin()` already reset the flap in
    /// the scheduler; this only mirrors the resulting intent.
    async fn persist_assignment_pin_best_effort(&mut self, slot_id: &str, pinned: bool) {
        let Some(name) = self.assignment_name_for_slot(slot_id) else {
            return;
        };
        if let Some(assignment) = self.assignments.get_mut(&name) {
            assignment.pinned = pinned;
        }
        let Some(store) = self.store.clone() else {
            return;
        };
        if let Err(error) = store
            .update_assignment_pinned(&name, pinned, now_unix_ms())
            .await
        {
            warn!(
                assignment = %name,
                slot_id,
                error = %error,
                "failed to persist assignment pin intent (continuing without persistence)"
            );
        }
    }

    /// Persists fresh Slot rows for restored/rollback starts that had
    /// no gateway waiter (MB-06 review): refreshes the PID or recreates
    /// a swept row once the replacement reaches Running.
    async fn persist_restored_slot_completions(&mut self) {
        let completions = self.scheduler.take_restored_completions();
        for slot in completions {
            let record = slot_record(&slot, now_unix_ms());
            persist_slot_best_effort(self.store.as_ref(), &record).await;
        }
    }

    async fn shutdown_all(&mut self) {
        let ids: Vec<String> = self
            .scheduler
            .list_slots()
            .iter()
            .map(|slot| slot.id.clone())
            .collect();
        for id in &ids {
            // #239: pending starters are cancelled (their start()
            // kills/reaps the child) and drained before this sweep;
            // if one is somehow still pending after the drain
            // deadline, request cancellation again and report it,
            // never silently detach its child.
            if self.scheduler.load_pending(id) {
                self.scheduler.cancel_pending_load(id);
                warn!(
                    slot_id = %id,
                    "slot load still pending at shutdown after cancellation; child kill requested"
                );
                continue;
            }
            // Delete the persisted row best-effort once the Slot
            // is gone (unloaded, or already pruned as dead). A
            // retained child (unconfirmed termination, `Err`)
            // keeps its `running` row for boot reconciliation.
            if matches!(self.scheduler.unload(id).await, Ok(true | false)) {
                delete_slot_best_effort(self.store.as_ref(), id).await;
            }
        }
        // `list_slots()` above prunes dead Slots before we see
        // them, so their rows never enter `ids` (finding 5):
        // sweep any remaining `running` rows the scheduler does
        // not hold. Historical `failed` rows are kept.
        self.delete_evicted_slot_rows().await;
    }

    /// Deletes persisted `running` rows for `Slot`s no longer live
    /// in the scheduler (evicted by the load that just succeeded,
    /// or pruned as dead), best-effort. Restricted to `running`
    /// rows: historical `failed` rows (e.g. boot-reconciled) are
    /// records, not live-state claims, and are kept.
    async fn delete_evicted_slot_rows(&mut self) {
        let Some(store) = self.store.as_ref() else {
            return;
        };
        let live_ids: Vec<String> = self
            .scheduler
            .list_slots()
            .iter()
            .map(|slot| slot.id.clone())
            .collect();
        let rows = match store.list_slots().await {
            Ok(rows) => rows,
            Err(error) => {
                warn!(
                    error = %error,
                    "failed to list persisted slots for eviction sweep (continuing)"
                );
                return;
            }
        };
        for row in rows {
            if row.state == "running" && !live_ids.contains(&row.id) {
                delete_slot_best_effort(Some(store), &row.id).await;
            }
        }
    }

    /// One S-05 watchdog tick on the worker runtime: scheduler
    /// reconcile/prune/probe, then the best-effort sweep of
    /// persisted `running` rows whenever tombstones are unacked
    /// (review M-3: deaths discovered by ANY entry-point prune
    /// since the last ack — not just deaths this tick recorded —
    /// leave unacked count > 0, so the first tick after any
    /// discovery sweeps; the sweep itself also runs after loads
    /// and at shutdown, unchanged. Tombstones themselves stay
    /// in-memory only, the S-01 persistence seam noted in
    /// `docs/NOTES.md` S-05.)
    /// Worker run loop (extracted from the backend constructor):
    /// S-05 watchdog tick + S-29 lanes — `select!` between
    /// commands, starter-completion wakes, and the interval, so
    /// deaths are discovered in the background AND ticks fire
    /// during long loads. Settled waiter outcomes are also
    /// resolved at every command entry, so a lost wake only
    /// costs latency, never correctness.
    async fn run(
        &mut self,
        mut receiver: tokio::sync::mpsc::Receiver<BackendCommand>,
        mut wake_rx: tokio::sync::mpsc::Receiver<()>,
        watchdog_interval: Duration,
    ) {
        let mut tick = tokio::time::interval(watchdog_interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut ack = None;
        loop {
            tokio::select! {
                command = receiver.recv() => {
                    let Some(command) = command else { break };
                    if let BackendCommand::Shutdown { ack: reply } = command {
                        ack = Some(reply);
                        break;
                    }
                    self.resolve_settled_ensures().await;
                    self.poll_deferred_unloads().await;
                    self.handle(command).await;
                    self.persist_restored_slot_completions().await;
                }
                _ = wake_rx.recv() => {
                    self.resolve_settled_ensures().await;
                    self.poll_deferred_unloads().await;
                    self.persist_restored_slot_completions().await;
                }
                _ = tick.tick() => {
                    self.watchdog_tick().await;
                }
            }
        }
        // Shutdown drain (#239, supersedes S-29 detach): cancel
        // in-flight starters so their `start()` kills/reaps any
        // child, settle them within the lifecycle budget, then stop
        // every loaded Slot so no Engine child outlives the backend.
        self.scheduler.begin_shutdown();
        self.scheduler.cancel_pending_loads();
        self.drain_pending_for_shutdown().await;
        self.shutdown_all().await;
        if let Some(ack) = ack {
            let _ = ack.send(());
        }
    }

    async fn watchdog_tick(&mut self) {
        // S-29: settled loads resolve (and persist) before the
        // scheduler tick's own reconcile/prune runs, so a starter
        // outcome parked since the last wake is applied through
        // the waiter path (preserving its starter error).
        self.resolve_settled_ensures().await;
        self.poll_deferred_unloads().await;
        self.persist_restored_slot_completions().await;
        let _recorded_this_tick = self.scheduler.watchdog_tick(now_unix_ms()).await;
        let unacked = self.scheduler.unacked_tombstone_count();
        if unacked > 0 {
            self.delete_evicted_slot_rows().await;
            self.scheduler.ack_tombstones(unacked);
        }
        // S-31 review: TTL evictions are not tombstones, so the
        // persistence sweep also keys off the eviction counter.
        let unacked_evictions = self.scheduler.unacked_eviction_count();
        if unacked_evictions > 0 {
            self.delete_evicted_slot_rows().await;
            self.scheduler.ack_evictions(unacked_evictions);
        }
        // S-41 bus: drain every death recorded since the last
        // tick (including deaths discovered by entry-point
        // prunes outside the tick) as slot lifecycle events.
        for tombstone in &self.scheduler.drain_pending_tombstones() {
            let mut payload = serde_json::to_value(tombstone).unwrap_or(serde_json::Value::Null);
            if let Some(object) = payload.as_object_mut() {
                let _ = object.remove("last_error");
                object.insert(
                    "error".to_string(),
                    serde_json::Value::String(strixd_core::redaction::redact_log_line(
                        &tombstone.last_error,
                    )),
                );
            }
            self.event_bus.publish("slot", "error", payload);
        }
        // S-41 bus: one telemetry snapshot per tick.
        let snapshot = strixd_sysfs::read_telemetry(&self.sysfs_root);
        self.event_bus.publish(
            "telemetry",
            "info",
            serde_json::to_value(&snapshot).unwrap_or(serde_json::Value::Null),
        );
    }

    async fn handle_pin_slot(
        &mut self,
        slot_id: &str,
        pinned: bool,
        reply: tokio::sync::oneshot::Sender<Result<bool, GatewayError>>,
    ) {
        let result = match self.scheduler.pin(slot_id, pinned) {
            Ok(()) => Ok(true),
            Err(RuntimeError::SlotNotFound { .. }) => Ok(false),
            Err(error) => Err(GatewayError::from(error)),
        };
        if result.as_ref().is_ok_and(|found| *found) {
            self.persist_pin_best_effort(slot_id, pinned).await;
            // S-25 fix: write the operator's pin intent back to
            // the Assignment (store row + worker map) so the next
            // load mirrors the NEW intent instead of silently
            // re-pinning from stale assignment intent. Covers the
            // breaker-only path too: `scheduler.pin` returns `Ok`
            // there (breaker reset, no live Slot), and that `Ok`
            // is exactly the `found` case above — pinning sets
            // next-load intent true, unpinning false, symmetric
            // with the live-slot path. A pure `SlotNotFound`
            // (404) writes nothing.
            self.persist_assignment_pin_best_effort(slot_id, pinned)
                .await;
        }
        let _ = reply.send(result);
    }

    fn record_outcome_for_model(&mut self, model: &str, success: bool, ttft_ms: Option<f64>) {
        if let Some(name) = self.resolve_assignment_name(model) {
            self.scheduler
                .record_request_outcome(&slot_id_for_assignment(&name), success, ttft_ms);
        }
    }

    fn mark_for_model(&mut self, model: &str) -> Option<String> {
        let name = self.resolve_assignment_name(model)?;
        let slot_id = slot_id_for_assignment(&name);
        self.scheduler.mark_in_use(&slot_id).then_some(slot_id)
    }

    fn unmark_for_model(&mut self, model: &str) {
        if let Some(name) = self.resolve_assignment_name(model) {
            self.scheduler.unmark_in_use(&slot_id_for_assignment(&name));
        }
    }

    fn assess_fit_recipe(&self, recipe_id: &str) -> Result<FitAssessment, GatewayError> {
        match self.recipes.get(recipe_id) {
            Some(recipe) => Ok(self.scheduler.assess_recipe(recipe)),
            None => Err(GatewayError::Backend(format!(
                "recipe {recipe_id} not found"
            ))),
        }
    }

    fn memory_status_snapshot(&mut self) -> MemoryStatus {
        let budget = self.scheduler.budget();
        let estimated_used_bytes = self.scheduler.used_bytes();
        let live = self.scheduler.current_footprint();
        let outstanding_promised_bytes = live.map(|footprint| {
            strixd_core::accounting::StateLedger::new(estimated_used_bytes, footprint.used_bytes, 0)
                .outstanding_bytes()
        });
        let host_guard = self.scheduler.host_guard_status();
        MemoryStatus {
            configured_max_bytes: budget.max_bytes,
            configured_reserve_bytes: budget.reserve_bytes,
            configured_allocatable_bytes: budget.allocatable_bytes(),
            live_pool_bytes: self.scheduler.live_pool_bytes(),
            effective_allocatable_bytes: self.scheduler.allocatable(),
            estimated_used_bytes,
            live_used_bytes: live.map(|footprint| footprint.used_bytes),
            live_total_bytes: live.map(|footprint| footprint.total_bytes),
            host_ram_gib: self.scheduler.host_ram_gib(),
            headroom_bytes: self.scheduler.headroom_bytes(),
            outstanding_promised_bytes,
            host_guard,
        }
    }

    /// Replaces the quarantine snapshot and confirms (S-63 boot
    /// wiring).
    fn replace_quarantine(
        &mut self,
        entries: Vec<QuarantinedAssignment>,
        reply: tokio::sync::oneshot::Sender<()>,
    ) {
        self.quarantined = entries
            .into_iter()
            .map(|entry| (entry.name.clone(), entry))
            .collect();
        let _ = reply.send(());
    }

    /// Registers a fresh valid assignment; replaces any quarantined
    /// entry under the same name (operator repair path, S-63).
    fn apply_assignment(&mut self, assignment: Assignment) {
        self.quarantined.remove(&assignment.name);
        self.assignments.insert(assignment.name.clone(), assignment);
    }

    /// Removes one Assignment from the worker map and unloads its
    /// Slot best-effort (Route update/delete owned-assignment
    /// cleanup, issue #281). Mirrors the lineup converge cleanup
    /// lanes so a pending starter is stopped without blocking the
    /// worker thread.
    async fn remove_assignment_by_name(&mut self, name: &str) -> Result<bool, GatewayError> {
        let existed = self.assignments.remove(name).is_some();
        let slot_id = slot_id_for_assignment(name);
        match self.scheduler.schedule_pending_unload(&slot_id) {
            PendingUnloadSchedule::Scheduled | PendingUnloadSchedule::AlreadyScheduled => {
                if let Some(entry) = self.waiters.remove(&slot_id) {
                    let result = Err(GatewayError::Backend(format!(
                        "slot {slot_id} removed by route update while starting; retry"
                    )));
                    reply_to_all(entry.replies, &result);
                }
            }
            PendingUnloadSchedule::NotLoaded => {}
            PendingUnloadSchedule::NotPending => match self.scheduler.unload(&slot_id).await {
                Ok(true) => delete_slot_best_effort(self.store.as_ref(), &slot_id).await,
                Ok(false) => {}
                Err(error) => warn!(
                    slot_id = %slot_id,
                    error = %error,
                    "route update could not unload Slot for removed assignment; keeping it live"
                ),
            },
        }
        Ok(existed)
    }

    /// Active assignments sorted by name (S-63 read surface).
    fn active_assignments_sorted(&self) -> Vec<Assignment> {
        let mut assignments: Vec<Assignment> = self.assignments.values().cloned().collect();
        assignments.sort_by(|left, right| left.name.cmp(&right.name));
        assignments
    }

    /// Quarantined entries sorted by name (S-63 read surface).
    fn quarantined_assignments_sorted(&self) -> Vec<QuarantinedAssignment> {
        let mut entries: Vec<QuarantinedAssignment> = self.quarantined.values().cloned().collect();
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        entries
    }

    fn reply_assignments(
        &self,
        reply: tokio::sync::oneshot::Sender<Result<Vec<Assignment>, GatewayError>>,
    ) {
        let _ = reply.send(Ok(self.active_assignments_sorted()));
    }

    fn reply_quarantined(
        &self,
        reply: tokio::sync::oneshot::Sender<Result<Vec<QuarantinedAssignment>, GatewayError>>,
    ) {
        let _ = reply.send(Ok(self.quarantined_assignments_sorted()));
    }

    /// Installs the shipped catalog tunes + load outcome at boot
    /// (W2-08, mirrors [`Self::replace_quarantine`]): the
    /// immutable defaults, drifted stamps, quarantined edits,
    /// and orphan rows snapshots/restores read from.
    fn install_tune_state(&mut self, shipped: Vec<Tune>, outcome: TuneLoadOutcome) {
        self.shipped_tunes = shipped
            .into_iter()
            .map(|tune| (tune.id.clone(), tune))
            .collect();
        self.quarantined_tunes = outcome
            .quarantined
            .into_iter()
            .map(|entry| (entry.id, entry.reason))
            .collect();
        self.tune_stamps = outcome.stamps;
        self.orphan_tunes = outcome.orphan_rows;
    }

    /// One tune snapshot against current worker state (W2-08).
    fn tune_snapshot(&self, id: &str) -> Option<TuneSnapshot> {
        let default = self.shipped_tunes.get(id).cloned();
        let quarantined = self.quarantined_tunes.get(id).cloned();
        if let Some((orphan, stamp)) = self.orphan_tunes.get(id) {
            return Some(TuneSnapshot {
                id: id.to_string(),
                active: orphan.clone(),
                default: None,
                edited: true,
                default_updated: false,
                seed_stamp: stamp.clone(),
                quarantined,
            });
        }
        let active = self
            .resolver
            .tune_by_id(id)
            .cloned()
            .or_else(|| default.clone())?;
        let edited = self.resolver.is_edited(id);
        let shipped_stamp = default.as_ref().map(Tune::seed_stamp);
        let default_updated = edited
            && shipped_stamp.is_some()
            && self
                .tune_stamps
                .get(id)
                .is_some_and(|stamp| Some(stamp.as_str()) != shipped_stamp.as_deref());
        Some(TuneSnapshot {
            id: id.to_string(),
            seed_stamp: self
                .tune_stamps
                .get(id)
                .cloned()
                .or_else(|| shipped_stamp.clone())
                .unwrap_or_default(),
            active,
            default,
            edited,
            default_updated,
            quarantined,
        })
    }

    /// All tune snapshots sorted by id (W2-08): shipped tunes,
    /// quarantined edits, and orphan rows.
    fn tune_snapshots(&self) -> Vec<TuneSnapshot> {
        let mut ids: Vec<String> = self.shipped_tunes.keys().cloned().collect();
        for id in self.quarantined_tunes.keys() {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        for id in self.orphan_tunes.keys() {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids.sort();
        ids.iter().filter_map(|id| self.tune_snapshot(id)).collect()
    }

    /// Applies one operator edit (W2-08): refuses unknown ids and
    /// edits that change identity; everything else replaces the
    /// resolver values and marks `seeded-edit`. The API layer
    /// owns screening/persistence; this is the in-memory seam.
    fn apply_tune_edit(&mut self, tune: &Tune) -> Result<TuneSnapshot, GatewayError> {
        if !self.shipped_tunes.contains_key(&tune.id) {
            return Err(GatewayError::Backend(format!(
                "tune {} not found in catalog",
                tune.id
            )));
        }
        self.resolver.set_tune_override(tune.clone());
        self.resolver.mark_edited(&tune.id);
        self.quarantined_tunes.remove(&tune.id);
        self.tune_snapshot(&tune.id)
            .ok_or_else(|| GatewayError::Backend(format!("tune {} snapshot unavailable", tune.id)))
    }

    /// Restores one tune to its shipped values (W2-08): reinstalls
    /// the default, clears the edit mark/stamp, and drops any
    /// quarantine entry for the id.
    fn restore_tune(&mut self, id: &str) -> Result<TuneSnapshot, GatewayError> {
        let Some(default) = self.shipped_tunes.get(id).cloned() else {
            return Err(GatewayError::Backend(format!(
                "tune {id} not found in catalog"
            )));
        };
        self.resolver.set_tune_override(default);
        self.resolver.clear_edited(id);
        self.tune_stamps.remove(id);
        self.quarantined_tunes.remove(id);
        self.tune_snapshot(id)
            .ok_or_else(|| GatewayError::Backend(format!("tune {id} snapshot unavailable")))
    }

    /// S-59 lineup converge: replaces the active assignment and route
    /// maps, unloading Slots whose assignment was removed or whose
    /// binding changed (best-effort; a retained child is logged and
    /// the maps still converge). Pin-only changes are applied to live
    /// Slots without a restart. Pending starters are stopped through
    /// the non-blocking deferred-cleanup path so the worker thread is
    /// never held behind a long startup. Repaired names leave
    /// quarantine.
    async fn apply_lineup(
        &mut self,
        assignments: Vec<Assignment>,
        routes: Vec<Route>,
    ) -> Result<(), GatewayError> {
        let new_assignments: HashMap<String, Assignment> = assignments
            .into_iter()
            .map(|assignment| (assignment.name.clone(), assignment))
            .collect();
        let mut unload_slots: Vec<String> = Vec::new();
        let mut pin_updates: Vec<(String, bool)> = Vec::new();
        for (name, old) in &self.assignments {
            match new_assignments.get(name) {
                Some(new) if same_assignment_binding(old, new) => {
                    if old.pinned != new.pinned {
                        pin_updates.push((slot_id_for_assignment(name), new.pinned));
                    }
                }
                _ => unload_slots.push(slot_id_for_assignment(name)),
            }
        }
        for (slot_id, pinned) in pin_updates {
            match self.scheduler.pin_for_state_restore(&slot_id, pinned) {
                Ok(()) => {
                    self.persist_pin_best_effort(&slot_id, pinned).await;
                }
                Err(RuntimeError::SlotNotFound { .. }) => {
                    // No live Slot: the Assignment intent is already
                    // persisted; sync an existing slot row if any.
                    self.persist_pin_best_effort(&slot_id, pinned).await;
                }
                Err(error) => warn!(
                    slot_id = %slot_id,
                    error = %error,
                    "lineup converge could not apply pin-only change to Slot"
                ),
            }
        }
        for slot_id in unload_slots {
            match self.scheduler.schedule_pending_unload(&slot_id) {
                PendingUnloadSchedule::Scheduled | PendingUnloadSchedule::AlreadyScheduled => {
                    // A pending starter cannot process Stop until its
                    // startup settles; the reservation stays owned
                    // and poll_deferred_unloads reaps it. Fail any
                    // request waiting on the old lineup immediately.
                    if let Some(entry) = self.waiters.remove(&slot_id) {
                        let result = Err(GatewayError::Backend(format!(
                            "slot {slot_id} changed by lineup converge while starting; retry"
                        )));
                        reply_to_all(entry.replies, &result);
                    }
                    continue;
                }
                PendingUnloadSchedule::NotLoaded => continue,
                PendingUnloadSchedule::NotPending => {}
            }
            match self.scheduler.unload(&slot_id).await {
                Ok(true) => delete_slot_best_effort(self.store.as_ref(), &slot_id).await,
                Ok(false) => {}
                Err(error) => warn!(
                    slot_id = %slot_id,
                    error = %error,
                    "lineup converge could not unload Slot with a changed/removed assignment; keeping it live"
                ),
            }
        }
        for name in new_assignments.keys() {
            self.quarantined.remove(name);
        }
        self.assignments = new_assignments;
        self.routes = routes
            .into_iter()
            .map(|route| (route.alias.clone(), route))
            .collect();
        Ok(())
    }

    /// Reaps confirmed deferred pending-starter cleanups without
    /// blocking the worker thread (S-59): confirmed slots have their
    /// persisted row removed; failed stops retain the reservation and
    /// log loudly for a later retry.
    async fn poll_deferred_unloads(&mut self) {
        for event in self.scheduler.poll_pending_unloads() {
            match event {
                PendingUnloadEvent::Confirmed { slot_id } => {
                    delete_slot_best_effort(self.store.as_ref(), &slot_id).await;
                }
                PendingUnloadEvent::Failed { slot_id, detail } => {
                    warn!(
                        slot_id = %slot_id,
                        detail = %detail,
                        "lineup converge pending-start cleanup did not confirm termination; reservation retained"
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)] // command dispatch table (S-29 lanes)
    async fn handle(&mut self, command: BackendCommand) {
        match command {
            BackendCommand::MarkInUse { model, reply } => {
                let _ = reply.send(self.mark_for_model(&model));
            }
            BackendCommand::UnmarkInUse { model } => self.unmark_for_model(&model),
            BackendCommand::UnmarkInUseSlot { slot_id } => {
                self.scheduler.unmark_in_use(&slot_id);
            }
            BackendCommand::RecordOutcome {
                model,
                success,
                ttft_ms,
            } => self.record_outcome_for_model(&model, success, ttft_ms),
            BackendCommand::Shutdown { ack } => {
                let _ = ack.send(());
            }
            BackendCommand::Ensure {
                alias,
                target,
                log_decision,
                reply,
            } => {
                self.begin_ensure(&alias, target.as_deref(), log_decision, reply)
                    .await;
            }
            BackendCommand::RemoveAssignment { name, reply } => {
                let result = self.remove_assignment_by_name(&name).await;
                let _ = reply.send(result);
            }
            BackendCommand::LoadedTarget { alias, reply } => {
                let _ = reply.send(self.loaded_target_for(&alias));
            }
            BackendCommand::Touch { model } => self.touch_model(&model),
            BackendCommand::AddAssignment { assignment } => self.apply_assignment(assignment),
            BackendCommand::SetQuarantinedAssignments { entries, reply } => {
                self.replace_quarantine(entries, reply);
            }
            BackendCommand::ListAssignments { reply } => self.reply_assignments(reply),
            BackendCommand::ListQuarantinedAssignments { reply } => self.reply_quarantined(reply),
            BackendCommand::ResolveTune {
                assignment_name,
                reply,
            } => {
                let _ = reply.send(self.resolve_effective_tune(&assignment_name));
            }
            BackendCommand::ListTunes { reply } => {
                let _ = reply.send(self.tune_snapshots());
            }
            BackendCommand::ApplyTuneEdit { tune, reply } => {
                let _ = reply.send(self.apply_tune_edit(&tune));
            }
            BackendCommand::RestoreTune { id, reply } => {
                let _ = reply.send(self.restore_tune(&id));
            }
            BackendCommand::SetTuneState {
                shipped,
                outcome,
                reply,
            } => {
                self.install_tune_state(shipped, outcome);
                let _ = reply.send(());
            }
            BackendCommand::ValidateAssignment { assignment, reply } => {
                let _ = reply.send(self.validate_assignment_binding(assignment));
            }
            BackendCommand::AssessFit { recipe_id, reply } => {
                let _ = reply.send(self.assess_fit_recipe(&recipe_id));
            }
            BackendCommand::MemoryStatus { reply } => {
                let _ = reply.send(self.memory_status_snapshot());
            }
            BackendCommand::ListSlots { reply } => {
                let _ = reply.send(self.scheduler.list_slots());
            }
            BackendCommand::InUseCount { slot_id, reply } => {
                let _ = reply.send(Some(self.scheduler.in_use_count(&slot_id)));
            }
            BackendCommand::Tombstones { reply } => {
                let _ = reply.send(self.scheduler.tombstones());
            }
            BackendCommand::CrashLoopStates { reply } => {
                let _ = reply.send(self.scheduler.crash_loop_states(now_unix_ms()));
            }
            BackendCommand::PinSlot {
                slot_id,
                pinned,
                reply,
            } => {
                self.handle_pin_slot(&slot_id, pinned, reply).await;
            }
            BackendCommand::UnloadSlot { slot_id, reply } => {
                self.handle_unload_slot(slot_id, reply).await;
            }
            BackendCommand::SlotLogs { slot_id, reply } => {
                let _ = reply.send(self.slot_log_snapshot_result(&slot_id));
            }
            BackendCommand::AddRoute { route } => {
                self.routes.insert(route.alias.clone(), route);
            }
            BackendCommand::ReplaceLineup {
                assignments,
                routes,
                reply,
            } => {
                let result = self.apply_lineup(assignments, routes).await;
                let _ = reply.send(result);
            }
            BackendCommand::RemoveRoute { expected, reply } => {
                // Conditional on exact equality (finding 20): a
                // successor's entry (different recipe_ids) never
                // matches the cancelled operation's expected
                // route and is left untouched.
                let removed = match self.routes.get(&expected.alias) {
                    Some(stored) if *stored == expected => {
                        self.routes.remove(&expected.alias);
                        true
                    }
                    _ => false,
                };
                let _ = reply.send(removed);
            }
            BackendCommand::SetComponentPaths { paths, reply } => {
                self.scheduler.set_component_paths(paths);
                let _ = reply.send(());
            }
        }
    }

    /// Handles one `UnloadSlot` command: stops the Slot, then deletes
    /// its persisted row per the finding-10 retention rule (a removed
    /// Slot or a still-`running` row; historical `failed` rows keep
    /// the operator's saved pin).
    async fn handle_unload_slot(
        &mut self,
        slot_id: String,
        reply: tokio::sync::oneshot::Sender<Result<bool, GatewayError>>,
    ) {
        // Atomic in-use guard: this worker command is serialized
        // with `MarkInUse` commands, so checking here (not only in
        // the HTTP handler before the command round-trip) closes
        // the race where a request starts between check and unload.
        let in_use = self.scheduler.in_use_count(&slot_id);
        if in_use > 0 {
            let _ = reply.send(Err(GatewayError::SlotInUse { slot_id, in_use }));
            return;
        }
        let result = self
            .scheduler
            .unload(&slot_id)
            .await
            .map_err(GatewayError::from);
        match &result {
            Ok(true) => {
                delete_slot_best_effort(self.store.as_ref(), &slot_id).await;
            }
            Ok(false) => {
                let stored_state = match self.store.as_ref() {
                    Some(store) => match store.get_slot(&slot_id).await {
                        Ok(Some(stored)) => Some(stored.state),
                        Ok(None) | Err(_) => None,
                    },
                    None => None,
                };
                if stored_state.as_deref() == Some("running") {
                    delete_slot_best_effort(self.store.as_ref(), &slot_id).await;
                }
            }
            Err(_) => {}
        }
        let _ = reply.send(result);
    }

    /// Handles one `Ensure` command without blocking the worker
    /// on the load (S-29): route/recipe/port resolution and the
    /// dispatch pre-checks run inline, `begin_load` registers the
    /// pending reservation and spawns the detached starter, and
    /// the reply is parked in the waiter map — the worker loop
    /// continues with the next command immediately. Preflight
    /// refusals (unknown alias/recipe, port exhaustion, budget,
    /// crash-loop gate, launch build) reply synchronously. A
    /// second `Ensure` for a slot with a registered waiter JOINS
    /// that completion (all joiners share one starter, one
    /// breaker feeding, one spawn) instead of loading again; a
    /// pending slot with no waiter (starter left by a settled
    /// entry) keeps the S-04 prompt `SlotNotReady` refusal.
    /// Two-map model resolution (S-25): an `Assignment` name
    /// resolves directly; otherwise the name is a `Route` alias
    /// whose `assignment_name` is used (one-release alias shim —
    /// `/v1/models` advertises assignment names, but aliases keep
    /// working). `None` when neither map knows the name.
    fn resolve_assignment_name(&self, model: &str) -> Option<String> {
        if self.assignments.contains_key(model) {
            return Some(model.to_string());
        }
        self.routes
            .get(model)
            .map(|route| route.assignment_name.clone())
    }

    /// Zero-side-effect read for `/v1/messages/count_tokens`:
    /// resolves an already-loaded dispatch-ready Slot without
    /// loading, touching LRU, admitting, or allocating a port.
    fn loaded_target_for(&mut self, model: &str) -> Result<Option<UpstreamTarget>, GatewayError> {
        if let Some(error) = self.quarantined_error(model) {
            return Err(error);
        }
        let Some(assignment_name) = self.resolve_assignment_name(model) else {
            return Ok(None);
        };
        if let Some(error) = self.quarantined_error(&assignment_name) {
            return Err(error);
        }
        let Some(assignment) = self.assignments.get(&assignment_name).cloned() else {
            return Ok(None);
        };
        let slot_id = slot_id_for_assignment(&assignment_name);
        let Some(port) = self.ports.get(&slot_id).copied() else {
            return Ok(None);
        };
        let Some(slot) = self
            .scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == slot_id)
        else {
            return Ok(None);
        };
        if !SlotScheduler::is_ready_for_dispatch(&slot) {
            return Ok(None);
        }
        Ok(Some(UpstreamTarget {
            base_url: format!("http://127.0.0.1:{port}"),
            engine: slot.engine,
            slot_id,
            max_inflight: assignment.max_inflight,
        }))
    }

    /// `log_snapshot_for` blocks briefly on the starter-thread control
    /// channel (bounded `recv_timeout` inside the scheduler); the
    /// worker is the dedicated scheduler thread, so this never stalls
    /// gateway workers.
    fn slot_log_snapshot_result(&self, slot_id: &str) -> Result<SlotLogSnapshot, GatewayError> {
        match self.scheduler.log_snapshot_for(slot_id) {
            Some(snapshot) => Ok(snapshot),
            None => Err(GatewayError::SlotNotFound(slot_id.to_string())),
        }
    }

    /// LRU touch for a model name (alias or assignment name).
    fn touch_model(&mut self, model: &str) {
        if let Some(name) = self.resolve_assignment_name(model) {
            self.scheduler
                .touch(&slot_id_for_assignment(&name), now_unix_ms());
        }
    }

    /// Validates an `Assignment`'s tune binding against the worker's
    /// catalog (S-26/S-27). An unbound slim recipe defaults to the
    /// derived tune id (`recipe.id` with `/` -> `-`) when that tune
    /// exists; otherwise the resolver's error (missing/dangling
    /// `tune_ref`, engine mismatch, bad override) is returned.
    fn validate_assignment_binding(
        &self,
        assignment: Assignment,
    ) -> Result<Assignment, GatewayError> {
        resolve_assignment_binding(assignment, &self.recipes, &self.resolver)
            .map_err(GatewayError::Backend)
    }

    /// Structured refusal when `name` is quarantined (S-63).
    fn quarantined_error(&self, name: &str) -> Option<GatewayError> {
        self.quarantined
            .get(name)
            .map(|entry| GatewayError::AssignmentQuarantined {
                name: entry.name.clone(),
                reason: entry.reason.clone(),
            })
    }

    /// Resolves an `Assignment` name to its effective tune (S-27
    /// read contract). `Ok(None)` for an unknown assignment; a
    /// quarantined assignment is a structured error carrying its
    /// reason; a missing recipe or unresolved `tune_ref`/override
    /// error is a backend error naming the cause.
    fn resolve_effective_tune(
        &self,
        assignment_name: &str,
    ) -> Result<Option<EffectiveTune>, GatewayError> {
        let Some(assignment) = self.assignments.get(assignment_name) else {
            if let Some(error) = self.quarantined_error(assignment_name) {
                return Err(error);
            }
            return Ok(None);
        };
        let recipe = self.recipes.get(&assignment.recipe_id).ok_or_else(|| {
            GatewayError::Backend(format!(
                "recipe {} not found for assignment {assignment_name}",
                assignment.recipe_id
            ))
        })?;
        self.resolver
            .effective_tune(recipe, assignment)
            .map(Some)
            .map_err(|error| GatewayError::Backend(error.to_string()))
    }

    /// Resolves a model name to its `(Assignment, Recipe, effective
    /// Tune, model path, allocated port, execution mode)` launch
    /// inputs (S-29 synchronous Ensure inputs; errors are the
    /// historical backend-string refusals). The port is keyed by
    /// the assignment-derived slot id, so two aliases naming one
    /// `Assignment` share one `Slot`. The assignment's
    /// `execution_mode` overrides the backend default per load, and
    /// its effective tune (S-26/S-27: bound `tune_ref` + sparse
    /// overrides) supplies `context_length` and launch flags.
    /// Resolves one chain attempt: when `target` is supplied (Route
    /// failover attempt) the worker dispatches exactly that
    /// `Assignment` while logging under `model` (the client alias);
    /// otherwise the historical two-map resolution applies.
    fn ensure_inputs_for(
        &mut self,
        model: &str,
        target: Option<&str>,
    ) -> Result<
        (
            Assignment,
            Recipe,
            EffectiveTune,
            PathBuf,
            u16,
            ExecutionMode,
        ),
        GatewayError,
    > {
        // S-63: naming a quarantined assignment directly (model
        // identity = Assignment name) or through a Route pointing
        // at it is a structured refusal carrying the reason.
        if let Some(error) = self.quarantined_error(model) {
            return Err(error);
        }
        let assignment_name = match target {
            Some(name) => name.to_string(),
            None => self
                .resolve_assignment_name(model)
                .ok_or_else(|| GatewayError::Backend(format!("unknown route alias: {model}")))?,
        };
        if let Some(error) = self.quarantined_error(&assignment_name) {
            return Err(error);
        }
        let assignment = self
            .assignments
            .get(&assignment_name)
            .cloned()
            .ok_or_else(|| {
                GatewayError::Backend(format!(
                    "unknown assignment {assignment_name} for route {model}"
                ))
            })?;
        let recipe_id = assignment.recipe_id.clone();
        let recipe = self.recipes.get(&recipe_id).cloned().ok_or_else(|| {
            GatewayError::Backend(format!(
                "recipe {recipe_id} not found for assignment {assignment_name}"
            ))
        })?;
        let model_path = self.model_paths.get(&recipe_id).cloned().ok_or_else(|| {
            GatewayError::Backend(format!("no model path for recipe {recipe_id}"))
        })?;
        let slot_id = slot_id_for_assignment(&assignment_name);
        let port = self.port_for(&slot_id).ok_or_else(|| {
            GatewayError::Backend("slot port range exhausted (19000-19999)".to_string())
        })?;
        let effective_tune = self
            .resolver
            .effective_tune(&recipe, &assignment)
            .map_err(|error| GatewayError::Backend(error.to_string()))?;
        let effective_mode = assignment.execution_mode.unwrap_or(self.mode);
        Ok((
            assignment,
            recipe,
            effective_tune,
            model_path,
            port,
            effective_mode,
        ))
    }

    /// S-29 waiter join, extracted from `begin_ensure`: when a
    /// load for this slot is already in flight, park this reply
    /// alongside the original caller's so both share the one
    /// starter outcome — or refuse a restart-class different-tune
    /// joiner (never handed a process launched under the wrong
    /// tune). Returns `None` when dispatch was handled (decision
    /// logged exactly once, S-34) and `begin_ensure` must return;
    /// `Some(reply)` hands the reply channel back untouched when
    /// no load is in flight.
    /// Pre-load Slot snapshot identity `(existed, pid)`; refuses an
    /// existing non-`Running` Slot with [`GatewayError::SlotNotReady`]
    /// under the single S-04 dispatch predicate.
    fn preload_dispatch_snapshot(
        &mut self,
        slot_id: &str,
    ) -> Result<(bool, Option<u32>), GatewayError> {
        let snapshot_slot = self
            .scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == slot_id);
        if let Some(existing) = &snapshot_slot
            && !SlotScheduler::is_ready_for_dispatch(existing)
        {
            return Err(GatewayError::SlotNotReady {
                slot_id: slot_id.to_string(),
            });
        }
        Ok(snapshot_slot
            .as_ref()
            .map_or((false, None), |slot| (true, slot.pid)))
    }

    fn join_inflight_load(
        &mut self,
        alias: &str,
        assignment: &Assignment,
        slot_id: &str,
        tune: &strixd_core::Tune,
        log_decision: bool,
        reply: tokio::sync::oneshot::Sender<Result<UpstreamTarget, GatewayError>>,
    ) -> Option<tokio::sync::oneshot::Sender<Result<UpstreamTarget, GatewayError>>> {
        let Some(entry) = self.waiters.get_mut(slot_id) else {
            return Some(reply);
        };
        if tune.requires_restart_from(&entry.tune) {
            if log_decision {
                log_route_decision(
                    alias,
                    Some(&assignment.recipe_id),
                    Some(slot_id),
                    "join-refused-different-tune",
                );
            }
            let _ = reply.send(Err(GatewayError::Backend(format!(
                "slot {slot_id} is starting under a different tune; retry after startup completes"
            ))));
        } else {
            if log_decision {
                log_route_decision(
                    alias,
                    Some(&assignment.recipe_id),
                    Some(slot_id),
                    "joined-inflight-load",
                );
            }
            entry.replies.push(reply);
        }
        None
    }

    /// Resolves the OCI image for one launch (#240): per-engine/
    /// runner-configuration map, then per-engine, then global fallback.
    fn container_image_for(&self, recipe: &Recipe, tune: &Tune) -> Option<String> {
        let images = self
            .container_images
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        strixd_core::resolve_container_image_from(
            self.image.as_deref(),
            &images,
            recipe.engine,
            tune.launch.runner_configuration.as_deref(),
        )
        .map(str::to_string)
    }

    async fn begin_ensure(
        &mut self,
        alias: &str,
        target: Option<&str>,
        log_decision: bool,
        reply: tokio::sync::oneshot::Sender<Result<UpstreamTarget, GatewayError>>,
    ) {
        let (assignment, recipe, effective_tune, model_path, port, effective_mode) =
            match self.ensure_inputs_for(alias, target) {
                Ok(inputs) => inputs,
                Err(error) => {
                    if log_decision {
                        log_route_decision(alias, None, None, &format!("unresolved: {error}"));
                    }
                    let _ = reply.send(Err(error));
                    return;
                }
            };
        // Slot identity derives from the Assignment name (S-25),
        // so aliases naming one Assignment share one Slot.
        let slot_id = slot_id_for_assignment(&assignment.name);
        // S-34 decision line (ADR-0006 amendment): per attempt.
        let decision = |recipe: &str, slot: &str, reason: &str| {
            if log_decision {
                log_route_decision(alias, Some(recipe), Some(slot), reason);
            }
        };
        let now_ms = now_unix_ms();
        // S-29 join: a load for this slot is already in flight —
        // park this reply alongside the original caller's so both
        // share the one starter outcome. A joiner asking for a
        // restart-class different tune is refused (never handed a
        // process launched under the wrong tune); a thinking-only
        // difference may share the in-flight load.
        let Some(reply) = self.join_inflight_load(
            alias,
            &assignment,
            &slot_id,
            &effective_tune.tune,
            log_decision,
            reply,
        ) else {
            return;
        };
        // Pre-load snapshot identity for the returned Slot (finding
        // 12+17) and the single dispatch predicate (S-04): an
        // existing non-Running slot refuses promptly instead of
        // proxying to a not-ready upstream. Loads begun through
        // this worker carry a waiter (joined above), so this
        // refusal covers waiter-less leftovers only.
        let snapshot_pid = match self.preload_dispatch_snapshot(&slot_id) {
            Ok(snapshot_pid) => snapshot_pid,
            Err(error) => {
                decision(&assignment.recipe_id, &slot_id, "slot-not-ready");
                let _ = reply.send(Err(error));
                return;
            }
        };
        // Synchronous portion only (S-29): gates, launch build,
        // eviction stops, pending registration + starter spawn.
        let image = self.container_image_for(&recipe, &effective_tune.tune);
        let begin_result = self
            .scheduler
            .begin_load(
                &slot_id,
                &recipe,
                &effective_tune.tune,
                model_path,
                "127.0.0.1".to_string(),
                port,
                effective_mode,
                image,
                now_ms,
                self.health_timeout,
                self.health_interval,
                assignment
                    .priority
                    .unwrap_or(DEFAULT_SLOT_PRIORITY)
                    .clamp(0, 255),
            )
            .await;
        match begin_result {
            Err(error) => {
                decision(
                    &assignment.recipe_id,
                    &slot_id,
                    &format!("load-refused: {error}"),
                );
                // The scheduler evicts LRU Slots BEFORE spawning,
                // so a failed replacement still evicted others
                // (finding 6): sweep, then propagate unchanged.
                self.delete_evicted_slot_rows().await;
                let _ = reply.send(Err(GatewayError::from(error)));
            }
            Ok(outcome) => {
                decision(&assignment.recipe_id, &slot_id, "resolved");
                match outcome {
                    BeginLoad::Ready(slot) => {
                        let result = self
                            .finish_load(&slot, port, snapshot_pid, now_ms, &assignment)
                            .await;
                        let _ = reply.send(result);
                    }
                    BeginLoad::Pending | BeginLoad::JoinPending => {
                        self.waiters.insert(
                            slot_id,
                            PendingEnsure {
                                port,
                                tune: effective_tune.tune,
                                assignment: assignment.clone(),
                                snapshot_pid,
                                now_ms,
                                replies: vec![reply],
                            },
                        );
                        // A fast starter (instant spawn failure) may
                        // already have parked its outcome.
                        self.resolve_settled_ensures().await;
                    }
                }
            }
        }
    }

    /// Post-load completion shared by the ready path and waiter
    /// resolution (S-01 sink): evicted-row sweep, dispatch
    /// predicate, stored-pin restoration for genuinely new slots,
    /// best-effort persistence, and a second sweep. The load has
    /// already succeeded when this runs for a fresh slot, so a
    /// store-write failure only warns.
    async fn finish_load(
        &mut self,
        slot: &Slot,
        port: u16,
        snapshot_pid: (bool, Option<u32>),
        now_ms: i64,
        assignment: &Assignment,
    ) -> Result<UpstreamTarget, GatewayError> {
        // The scheduler evicts LRU Slots BEFORE spawning, so a
        // load still evicted others (finding 6): sweep first.
        self.delete_evicted_slot_rows().await;
        // Belt-and-braces post-load predicate check (S-04): never
        // hand dispatch a not-ready slot (e.g. the legacy
        // retained-`Failed` reuse path under an expired breaker).
        if !SlotScheduler::is_ready_for_dispatch(slot) {
            return Err(GatewayError::SlotNotReady {
                slot_id: slot.id.clone(),
            });
        }
        // Preserve a stored pin (finding 7) ONLY for a newly
        // loaded Slot (finding 12): a fresh Slot starts unpinned,
        // so a pin reconciled/kept in the row across restarts
        // survives the reload. An already-live Slot keeps its
        // live pin — restoring the stored value there would
        // silently reverse an acknowledged unpin whose store
        // write failed.
        let mut record = slot_record(slot, now_ms);
        // NEW-vs-REUSED from the load itself (finding 17): the
        // returned Slot is the snapshot Slot only when its pid
        // matches exactly (the scheduler stamps `now_ms` into
        // `last_used` on reuse, so that field cannot identify).
        // `(true, None) == (true, None)` (both pids unknown) also
        // counts as reuse — the pre-load slot was live either
        // way. A reused Slot keeps its live pin; a genuinely new
        // Slot (no snapshot, or a different pid after
        // prune+respawn) inherits the stored pin.
        let reused = snapshot_pid.0 && snapshot_pid.1 == slot.pid;
        if !reused
            && let Some(store) = self.store.as_ref()
            && let Ok(Some(stored)) = store.get_slot(&slot.id).await
            && stored.pinned
            && !record.pinned
        {
            record.pinned = true;
            // State restoration, NOT an operator pin (review
            // M-2): restoring the stored pin must not reset the
            // S-05 flap count — only an operator `pin` does.
            let _ = self.scheduler.pin_for_state_restore(&slot.id, true);
        }
        // S-25 assignment pin mirror: persistent pin intent on the
        // Assignment re-pins its Slot on (re)load, also via state
        // restoration (never the operator pin, so the S-05 flap
        // count is untouched — the M-2 lesson). Best-effort: a
        // failure warns and the load still succeeds.
        if assignment.pinned && !record.pinned {
            match self.scheduler.pin_for_state_restore(&slot.id, true) {
                Ok(()) => record.pinned = true,
                Err(error) => warn!(
                    slot_id = %slot.id,
                    error = %error,
                    "failed to mirror assignment pin onto slot (continuing unpinned)"
                ),
            }
        }
        persist_slot_best_effort(self.store.as_ref(), &record).await;
        // Sweep AGAIN (finding 11): the child may have exited
        // during the persist awaits above, leaving a `running`
        // row for a now-dead Slot until some later call. This
        // also catches a just-loaded Slot that died instantly —
        // its row was just upserted above and is swept here.
        self.delete_evicted_slot_rows().await;
        Ok(UpstreamTarget {
            base_url: format!("http://127.0.0.1:{port}"),
            engine: slot.engine,
            slot_id: slot.id.clone(),
            max_inflight: assignment.max_inflight,
        })
    }

    /// Resolves every waiter whose starter has settled (S-29):
    /// polls each pending load (the one path that preserves the
    /// starter's own error for the waiter replies), falling back
    /// to retained-map state for a load settled off-poll by an
    /// entry-point reconcile. Runs on starter wake, on every
    /// command entry, and at the head of the watchdog tick, so
    /// completion latency is wake-bound in practice.
    async fn resolve_settled_ensures(&mut self) {
        if self.waiters.is_empty() {
            return;
        }
        let slot_ids: Vec<String> = self.waiters.keys().cloned().collect();
        for slot_id in slot_ids {
            let Some(entry) = self.waiters.get(&slot_id) else {
                continue;
            };
            let (port, snapshot_pid, now_ms, assignment) = (
                entry.port,
                entry.snapshot_pid,
                entry.now_ms,
                entry.assignment.clone(),
            );
            match self.scheduler.poll_pending_outcome(&slot_id, now_ms) {
                Some(Ok(slot)) => {
                    let entry = self.waiters.remove(&slot_id).expect("waiter entry present");
                    let result = self
                        .finish_load(&slot, port, snapshot_pid, now_ms, &assignment)
                        .await;
                    reply_to_all(entry.replies, &result);
                }
                Some(Err(error)) => {
                    let entry = self.waiters.remove(&slot_id).expect("waiter entry present");
                    // Failed replacement loads still evicted
                    // others (finding 6): sweep, then propagate
                    // the starter error unchanged to every waiter.
                    self.delete_evicted_slot_rows().await;
                    let result = Err(GatewayError::from(error));
                    reply_to_all(entry.replies, &result);
                }
                None => {
                    if self.scheduler.load_pending(&slot_id) {
                        continue;
                    }
                    // Settled off-poll (an entry-point reconcile
                    // applied the outcome first): read the
                    // retained verdict. Running finishes through
                    // the normal post-load path; anything else
                    // mirrors the scheduler joiner verdicts
                    // (breaker refusal, else startup-failed).
                    let entry = self.waiters.remove(&slot_id).expect("waiter entry present");
                    match self.scheduler.slot_snapshot(&slot_id) {
                        Some(slot) if SlotScheduler::is_ready_for_dispatch(&slot) => {
                            let result = self
                                .finish_load(&slot, port, snapshot_pid, now_ms, &assignment)
                                .await;
                            reply_to_all(entry.replies, &result);
                        }
                        Some(_) => {
                            self.delete_evicted_slot_rows().await;
                            let result =
                                Err(match self.scheduler.crash_loop_refusal(&slot_id, now_ms) {
                                    Some(refusal) => GatewayError::from(refusal),
                                    None => GatewayError::Backend(format!(
                                        "slot {slot_id} startup failed"
                                    )),
                                });
                            reply_to_all(entry.replies, &result);
                        }
                        None => {
                            self.delete_evicted_slot_rows().await;
                            let result =
                                Err(match self.scheduler.crash_loop_refusal(&slot_id, now_ms) {
                                    Some(refusal) => GatewayError::from(refusal),
                                    None => GatewayError::Backend(format!(
                                        "slot {slot_id} startup did not complete"
                                    )),
                                });
                            reply_to_all(entry.replies, &result);
                        }
                    }
                }
            }
        }
    }

    /// Shutdown drain for in-flight starters (#239): cancellation is
    /// latched before entry so starters kill/reap their children
    /// promptly; polls waiter completion and pending settlement until
    /// no waiter and no pending load remains, bounded by the
    /// one-unload lifecycle budget (the same derived bound the Drop
    /// ack wait builds on). Only a genuinely stuck starter remains at
    /// the deadline; waiters get a shutting-down error and the
    /// scheduler's cancel latch stays set for a final kill attempt.
    async fn drain_pending_for_shutdown(&mut self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(lifecycle_timeout_s(0, 1));
        loop {
            self.resolve_settled_ensures().await;
            self.scheduler.reconcile_pending();
            if self.waiters.is_empty() && !self.scheduler.has_pending_loads()
                || std::time::Instant::now() >= deadline
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if !self.waiters.is_empty() {
            let abandoned: Vec<String> = self.waiters.keys().cloned().collect();
            warn!(
                slot_ids = %abandoned.join(","),
                "pending slot loads did not settle by shutdown drain deadline"
            );
            let shutdown_result = Err(GatewayError::Backend("scheduler shutting down".to_string()));
            for (_, entry) in self.waiters.drain() {
                reply_to_all(entry.replies, &shutdown_result);
            }
        }
        // Re-request cancellation and apply any outcome parked during
        // the drain; a stuck starter is reported by shutdown_all.
        self.scheduler.cancel_pending_loads();
        self.scheduler.reconcile_pending();
    }
}

/// Default S-05 watchdog tick interval on the scheduler worker:
/// 3s (spec range 2–5s) — deaths surface within a few seconds
/// without polling `Engine` health endpoints more often than the
/// probes' own cost warrants.
pub const DEFAULT_WATCHDOG_INTERVAL: Duration = Duration::from_secs(3);

/// First port handed out to a scheduler-backed `Slot`.
pub const FIRST_SLOT_PORT: u16 = 19_000;
/// Last port in the sequential `Slot` allocator range.
pub const LAST_SLOT_PORT: u16 = 19_999;

/// Whether `127.0.0.1:port` can currently be bound (allocator
/// occupancy probe, finding 2). Any bind error (address in use,
/// permission, transient) counts as unavailable — skipping a
/// possibly-free port is safer than handing out an occupied one.
fn slot_port_available(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Injective assignment-name-to-slot-id mapping (S-25): the same
/// encoding `slot_id_for_alias` applied to aliases moves to the
/// `Assignment` name, so two aliases naming one `Assignment`
/// share one `Slot`. Port-safe characters pass through;
/// everything else is percent-escaped (`%XX` uppercase hex)
/// so distinct names (`a/b` vs `a-b` vs `a%2Db`) never collide.
/// `-`, `_`, `.` pass through (they are unambiguous passthroughs:
/// only `%` itself is escaped, keeping the encoding reversible).
fn slot_id_for_assignment(name: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Whether two Assignments share the same launch binding (pinned
/// intent excluded: flipping pinned never requires a Slot reload).
fn same_assignment_binding(left: &Assignment, right: &Assignment) -> bool {
    left.name == right.name
        && left.recipe_id == right.recipe_id
        && left.tune_ref == right.tune_ref
        && left.execution_mode == right.execution_mode
        && left.priority == right.priority
        && left.overrides == right.overrides
        && left.max_inflight == right.max_inflight
}

/// Live-stream credential revocation registry (S-40): SSE
/// streams register their API-key fingerprint at connect;
/// rotating or deleting that key revokes every live stream
/// immediately (the stream yields `event: revoked` and ends).
pub(crate) struct StreamRevocationRegistry {
    subs: std::sync::Mutex<HashMap<String, Vec<tokio::sync::oneshot::Sender<()>>>>,
}

impl StreamRevocationRegistry {
    fn new() -> Self {
        Self {
            subs: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn register(&self, fingerprint: &str) -> tokio::sync::oneshot::Receiver<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut subs = self
            .subs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = subs.entry(fingerprint.to_string()).or_default();
        entry.retain(|sender| !sender.is_closed());
        entry.push(tx);
        rx
    }

    fn revoke(&self, fingerprint: &str) {
        let senders = self
            .subs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(fingerprint);
        if let Some(senders) = senders {
            for sender in senders {
                let _ = sender.send(());
            }
        }
    }
}

/// Back-compat wrapper: alias-era tests naming
/// `slot_id_for_alias` now derive from the assignment name
/// (identical encoding; production code calls
/// [`slot_id_for_assignment`]). Kept for the alias-era unit test;
/// intentionally not `#[cfg(test)]` (the authz source-scan ratchet
/// splits production source at the first `#[cfg(test)]`).
#[allow(dead_code)]
fn slot_id_for_alias(alias: &str) -> String {
    slot_id_for_assignment(alias)
}

/// Builds a host memory guard snapshot from the sysfs reading (MB-08):
/// returns `None` when no host snapshot or no guard counter is known.
fn host_guard_snapshot_for(
    host_memory: Option<&strixd_sysfs::HostMemory>,
) -> Option<HostGuardSnapshot> {
    let snapshot = host_memory
        .map(|host| HostGuardSnapshot::new(host.gpu_usable_free_bytes(), host.order9_free_bytes))?;
    snapshot.is_known().then_some(snapshot)
}

/// Boot-time warning when the host guard starts below its floor: new Slot
/// loads will be refused by admission until free memory recovers.
fn warn_if_host_guard_below_floor(snapshot: Option<HostGuardSnapshot>, policy: HostGuardPolicy) {
    let Some(snapshot) = snapshot else {
        return;
    };
    let status = snapshot.status(policy);
    if status.ok == Some(false) {
        warn!(
            gpu_usable_free_bytes = ?status.gpu_usable_free_bytes,
            reserve_bytes = status.reserve_bytes,
            order9_free_bytes = ?status.order9_free_bytes,
            buddy_margin_bytes = status.buddy_margin_bytes,
            "host memory guard below floor: new Slot loads will be refused until host free memory recovers"
        );
    }
}

/// Build the scheduler's live-footprint probe (S-32) over a
/// sysfs root: fresh telemetry per admission evaluation.
fn live_probe_for(sysfs_root: PathBuf) -> strixd_runtime::LiveProbe {
    Arc::new(move || {
        let snapshot = strixd_sysfs::read_telemetry(&sysfs_root);
        strixd_sysfs::live_used_total(&snapshot).map(|(used, total)| LiveFootprint {
            used_bytes: used,
            total_bytes: total,
        })
    })
}

/// Default S-30 admission wait budget: a request that cannot get a
/// permit within this budget sheds with `503` `admission_timeout` +
/// `Retry-After`. Request deadlines (`X-Strixd-Request-Timeout-Ms`
/// or the CLI `--request-timeout-ms`) use `408 deadline_exceeded`.
pub(crate) const ADMISSION_WAIT_TIMEOUT: Duration = Duration::from_secs(45);
/// Default SSE heartbeat interval (MB-05; `MBufo` `: ping` 15s).
pub(crate) const DEFAULT_SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
/// Default deferred stream-header delay (MB-05; `MBufo` 5s): after
/// this long waiting for upstream headers on a stream request the
/// gateway commits `200 text/event-stream` and emits heartbeats.
pub(crate) const DEFAULT_STREAM_HEADERS_TIMEOUT: Duration =
    strixd_core::budget::STREAM_HEADERS_TIMEOUT;
/// Default per-response output byte limit while streaming (MB-05;
/// `MBufo` 1 MiB). `0` disables the ceiling.
pub(crate) const DEFAULT_STREAM_MAX_OUTPUT_BYTES: u64 = 1024 * 1024;

/// Structured fields of the one-per-request route decision line
/// (S-34, ADR-0006): `{alias, recipe, slot, reason}`. `recipe`/
/// `slot` are `null` when resolution failed before they were
/// known. Pure shape so tests can pin it without a subscriber.
fn route_decision_fields(
    alias: &str,
    recipe_id: Option<&str>,
    slot_id: Option<&str>,
    reason: &str,
) -> serde_json::Value {
    serde_json::json!({
        "alias": alias,
        "recipe": recipe_id,
        "slot": slot_id,
        "reason": reason,
    })
}

/// Emit the single route decision line for one inference
/// dispatch (S-34, ADR-0006). Called exactly once per
/// `begin_ensure` invocation — the worker chokepoint both the
/// `OpenAI` and Anthropic handlers funnel through — on every
/// exit path (unresolved, joined, refused, resolved). The
/// decision records *resolution*, not load outcome: a
/// `resolved` line may still be followed by a starter failure
/// the waiter observes as its reply.
fn log_route_decision(alias: &str, recipe_id: Option<&str>, slot_id: Option<&str>, reason: &str) {
    let fields = route_decision_fields(alias, recipe_id, slot_id, reason);
    tracing::info!(route_decision = %fields, "route decision");
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

impl SlotBackend for SchedulerBackend {
    fn ensure_loaded(&self, alias: &str) -> BackendFuture<Result<UpstreamTarget, GatewayError>> {
        let sender = self.sender.clone();
        let alias = alias.to_string();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::Ensure {
                    alias,
                    target: None,
                    log_decision: true,
                    reply,
                })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn ensure_loaded_route(
        &self,
        route_alias: &str,
        assignment_name: &str,
    ) -> BackendFuture<Result<UpstreamTarget, GatewayError>> {
        let sender = self.sender.clone();
        let route_alias = route_alias.to_string();
        let assignment_name = assignment_name.to_string();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::Ensure {
                    alias: route_alias,
                    target: Some(assignment_name),
                    log_decision: false,
                    reply,
                })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn loaded_target(
        &self,
        alias: &str,
    ) -> BackendFuture<Result<Option<UpstreamTarget>, GatewayError>> {
        let sender = self.sender.clone();
        let alias = alias.to_string();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::LoadedTarget { alias, reply })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn touch(&self, alias: &str) -> BackendFuture<()> {
        // The worker resolves the model name (assignment-first,
        // then alias) to the assignment-derived slot id (S-25).
        let sender = self.sender.clone();
        let model = alias.to_string();
        Box::pin(async move {
            if let Some(sender) = sender {
                let _ = sender.send(BackendCommand::Touch { model }).await;
            }
        })
    }

    fn mark_in_use(&self, alias: &str) -> BackendFuture<bool> {
        let sender = self.sender.clone();
        let model = alias.to_string();
        Box::pin(async move {
            let Some(sender) = sender else {
                return false;
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            if sender
                .send(BackendCommand::MarkInUse { model, reply })
                .await
                .is_err()
            {
                return false;
            }
            response.await.ok().flatten().is_some()
        })
    }

    fn mark_in_use_slot(&self, alias: &str) -> BackendFuture<Option<String>> {
        let sender = self.sender.clone();
        let model = alias.to_string();
        Box::pin(async move {
            let sender = sender?;
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::MarkInUse { model, reply })
                .await
                .ok()?;
            response.await.ok().flatten()
        })
    }

    fn assess_fit(&self, recipe_id: &str) -> BackendFuture<Result<FitAssessment, GatewayError>> {
        let sender = self.sender.clone();
        let recipe_id = recipe_id.to_string();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::AssessFit { recipe_id, reply })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn memory_status(&self) -> BackendFuture<Result<MemoryStatus, GatewayError>> {
        let sender = self.sender.clone();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::MemoryStatus { reply })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))
        })
    }

    fn unmark_in_use(&self, alias: &str) -> BackendFuture<()> {
        let sender = self.sender.clone();
        let model = alias.to_string();
        Box::pin(async move {
            if let Some(sender) = sender {
                let _ = sender.send(BackendCommand::UnmarkInUse { model }).await;
            }
        })
    }

    fn unmark_in_use_slot(&self, slot_id: &str) -> BackendFuture<()> {
        let sender = self.sender.clone();
        let slot_id = slot_id.to_string();
        Box::pin(async move {
            if let Some(sender) = sender {
                let _ = sender
                    .send(BackendCommand::UnmarkInUseSlot { slot_id })
                    .await;
            }
        })
    }

    fn record_request_outcome(&self, alias: &str, success: bool, ttft_ms: Option<f64>) {
        let Some(sender) = self.sender.clone() else {
            return;
        };
        let model = alias.to_string();
        // Fire-and-forget on a detached task: the caller is a
        // stream-drop path where awaiting could stall teardown.
        tokio::spawn(async move {
            let _ = sender
                .send(BackendCommand::RecordOutcome {
                    model,
                    success,
                    ttft_ms,
                })
                .await;
        });
    }

    fn list_slots(&self) -> BackendFuture<Vec<Slot>> {
        let sender = self.sender.clone();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Vec::new();
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            if sender
                .send(BackendCommand::ListSlots { reply })
                .await
                .is_err()
            {
                return Vec::new();
            }
            response.await.unwrap_or_default()
        })
    }

    fn in_use_count(&self, slot_id: &str) -> BackendFuture<Option<u32>> {
        let sender = self.sender.clone();
        let slot_id = slot_id.to_string();
        Box::pin(async move {
            let sender = sender?;
            let (reply, response) = tokio::sync::oneshot::channel();
            if sender
                .send(BackendCommand::InUseCount { slot_id, reply })
                .await
                .is_err()
            {
                return None;
            }
            response.await.ok().flatten()
        })
    }

    fn tombstones(&self) -> BackendFuture<Vec<SlotTombstone>> {
        let sender = self.sender.clone();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Vec::new();
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            if sender
                .send(BackendCommand::Tombstones { reply })
                .await
                .is_err()
            {
                return Vec::new();
            }
            response.await.unwrap_or_default()
        })
    }

    fn crash_loop_states(&self) -> BackendFuture<Vec<SlotBreakerState>> {
        let sender = self.sender.clone();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Vec::new();
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            if sender
                .send(BackendCommand::CrashLoopStates { reply })
                .await
                .is_err()
            {
                return Vec::new();
            }
            response.await.unwrap_or_default()
        })
    }

    fn event_bus(&self) -> Arc<sse_bus::EventBus> {
        Arc::clone(&self.event_bus)
    }

    fn pin_slot(&self, slot_id: &str, pinned: bool) -> BackendFuture<Result<bool, GatewayError>> {
        let sender = self.sender.clone();
        let slot_id = slot_id.to_string();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::PinSlot {
                    slot_id,
                    pinned,
                    reply,
                })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn unload_slot(&self, slot_id: &str) -> BackendFuture<Result<bool, GatewayError>> {
        let sender = self.sender.clone();
        let slot_id = slot_id.to_string();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::UnloadSlot { slot_id, reply })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn slot_logs(&self, slot_id: &str) -> BackendFuture<Result<Vec<String>, GatewayError>> {
        let slice = self.slot_log_snapshot(slot_id);
        Box::pin(async move { slice.await.map(|snapshot| snapshot.lines) })
    }

    fn slot_log_snapshot(
        &self,
        slot_id: &str,
    ) -> BackendFuture<Result<SlotLogSnapshot, GatewayError>> {
        let sender = self.sender.clone();
        let slot_id = slot_id.to_string();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::SlotLogs { slot_id, reply })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn recipes(&self) -> BackendFuture<Vec<Recipe>> {
        let recipes = self.recipes_snapshot.clone();
        Box::pin(async move { recipes })
    }

    fn kits(&self) -> BackendFuture<Vec<strixd_core::CatalogKit>> {
        let kits = self.kits_snapshot.clone();
        Box::pin(async move { kits })
    }

    fn replace_lineup(
        &self,
        assignments: Vec<Assignment>,
        routes: Vec<Route>,
    ) -> BackendFuture<Result<(), GatewayError>> {
        let sender = self.sender.clone();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::ReplaceLineup {
                    assignments,
                    routes,
                    reply,
                })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn add_route(&self, route: Route) -> BackendFuture<Result<(), GatewayError>> {
        let sender = self.sender.clone();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            // Enqueue confirmation is the send itself completing
            // (the bounded channel accepted the command). A
            // closed worker channel is an error, never silent 201.
            sender
                .send(BackendCommand::AddRoute { route })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))
        })
    }

    fn add_assignment(&self, assignment: Assignment) -> BackendFuture<Result<(), GatewayError>> {
        let sender = self.sender.clone();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            sender
                .send(BackendCommand::AddAssignment { assignment })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))
        })
    }

    fn remove_assignment(&self, name: &str) -> BackendFuture<Result<bool, GatewayError>> {
        let sender = self.sender.clone();
        let name = name.to_string();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::RemoveAssignment { name, reply })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn effective_tune(
        &self,
        assignment_name: &str,
    ) -> BackendFuture<Result<Option<EffectiveTune>, GatewayError>> {
        let sender = self.sender.clone();
        let assignment_name = assignment_name.to_string();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::ResolveTune {
                    assignment_name,
                    reply,
                })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn validate_assignment(
        &self,
        assignment: Assignment,
    ) -> BackendFuture<Result<Assignment, GatewayError>> {
        let sender = self.sender.clone();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::ValidateAssignment { assignment, reply })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn list_assignments(&self) -> BackendFuture<Result<Vec<Assignment>, GatewayError>> {
        let sender = self.sender.clone();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::ListAssignments { reply })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn quarantined_assignments(
        &self,
    ) -> BackendFuture<Result<Vec<QuarantinedAssignment>, GatewayError>> {
        let sender = self.sender.clone();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::ListQuarantinedAssignments { reply })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn tunes(&self) -> BackendFuture<Vec<TuneSnapshot>> {
        let sender = self.sender.clone();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Vec::new();
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            if sender
                .send(BackendCommand::ListTunes { reply })
                .await
                .is_err()
            {
                return Vec::new();
            }
            response.await.unwrap_or_default()
        })
    }

    fn apply_tune_edit(&self, tune: Tune) -> BackendFuture<Result<TuneSnapshot, GatewayError>> {
        let sender = self.sender.clone();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::ApplyTuneEdit { tune, reply })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn restore_tune(&self, id: &str) -> BackendFuture<Result<TuneSnapshot, GatewayError>> {
        let sender = self.sender.clone();
        let id = id.to_string();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::RestoreTune { id, reply })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))?
        })
    }

    fn remove_route(&self, expected: Route) -> BackendFuture<Result<bool, GatewayError>> {
        let sender = self.sender.clone();
        Box::pin(async move {
            let Some(sender) = sender else {
                return Err(GatewayError::Backend(
                    "scheduler backend is shut down".to_string(),
                ));
            };
            let (reply, response) = tokio::sync::oneshot::channel();
            sender
                .send(BackendCommand::RemoveRoute { expected, reply })
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker closed".to_string()))?;
            response
                .await
                .map_err(|_| GatewayError::Backend("scheduler worker dropped reply".to_string()))
        })
    }
}

/// Gateway configuration: bind address and credentials.
#[derive(Debug, Clone)]
pub struct GatewayConfig {
    /// Socket address the gateway binds.
    pub bind: SocketAddr,
    /// Valid (non-disabled) API keys enforced on `/v1/*`.
    pub api_keys: Vec<ApiKeyConfig>,
    /// UI token for management endpoints (enforced from M9).
    pub ui_token: Option<String>,
    /// `Origin` allowlist for state-changing requests (S-09,
    /// from `STRIXD_ALLOWED_ORIGINS`); empty admits only
    /// IP-literal same-host origins (and absent `Origin`).
    pub allowed_origins: OriginPolicy,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8080".parse().expect("valid default bind"),
            api_keys: Vec::new(),
            ui_token: None,
            allowed_origins: OriginPolicy::default(),
        }
    }
}

/// Required `RecipeTask` for a gateway modality endpoint (`#283`).
/// `/v1/messages` and `/v1/responses` are LLM endpoints; each
/// companion modality maps to its canonical task. `None` for
/// non-inference paths or unknown paths.
#[must_use]
pub fn endpoint_required_task(path: &str) -> Option<RecipeTask> {
    match path {
        "/v1/chat/completions" | "/v1/responses" | "/v1/messages" | "/v1/messages/count_tokens" => {
            Some(RecipeTask::Llm)
        }
        "/v1/embeddings" => Some(RecipeTask::Embedding),
        "/v1/rerank" | "/v2/rerank" => Some(RecipeTask::Rerank),
        "/v1/audio/speech" => Some(RecipeTask::Tts),
        "/v1/audio/transcriptions" | "/v1/audio/translations" => Some(RecipeTask::Asr),
        "/v1/images/generations" | "/v1/images/edits" => Some(RecipeTask::Image),
        "/v1/systemone" | "/v1/classify" => Some(RecipeTask::Decision),
        _ => None,
    }
}

/// Returns `true` when `addr` is a loopback address
/// (`127.0.0.0/8` or `::1`).
#[must_use]
pub fn is_loopback_bind(addr: &SocketAddr) -> bool {
    addr.ip().is_loopback()
}

/// Validates that a non-loopback bind has bearer auth configured.
///
/// Loopback binds always pass. Non-loopback binds require at
/// least one API key or a UI token.
///
/// # Errors
///
/// Returns [`GatewayError::AuthNotConfigured`] when `bind` is
/// non-loopback and both key sets are empty.
pub fn validate_bind_auth(
    bind: SocketAddr,
    api_keys: &[ApiKeyConfig],
    ui_token: Option<&str>,
) -> Result<(), GatewayError> {
    if is_loopback_bind(&bind) {
        return Ok(());
    }
    let has_key = api_keys.iter().any(|key| !key.disabled);
    let has_token = ui_token.is_some_and(|token| !token.is_empty());
    if has_key || has_token {
        return Ok(());
    }
    Err(GatewayError::AuthNotConfigured { bind })
}

/// Lowercase hex `SHA-256` digest of `value`.
#[must_use]
pub fn sha256_hex(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(value.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0x0f) as usize] as char);
    }
    hex
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let len = a.len().max(b.len());
    for index in 0..len {
        let left = a.get(index).copied().unwrap_or(0);
        let right = b.get(index).copied().unwrap_or(0);
        diff |= usize::from(left ^ right);
    }
    diff == 0
}

/// Fingerprint prefix of a stored key hash (S-12 audit actor):
/// the first 8 hex characters. Derived from the STORED hash only
/// — the presented plaintext is never stored or logged.
fn key_fingerprint(stored_hash: &str) -> String {
    stored_hash.chars().take(8).collect()
}

/// One matched API key credential (S-40): its scope tier plus
/// the audit/store identifiers, never key material.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AuthenticatedKey {
    scope: strixd_core::KeyScope,
    fingerprint: String,
    id: String,
    /// Store-backed keys revalidate by id on streams (S-40);
    /// env keys have no store row to revalidate against.
    from_store: bool,
}

/// Matches `presented` against in-memory API keys, returning
/// the authenticated key if any. Every key is compared (no
/// early exit) so the position of a match does not leak
/// through timing.
fn api_key_auth(presented: &str, api_keys: &[ApiKeyConfig]) -> Option<AuthenticatedKey> {
    let candidate_hash = sha256_hex(presented);
    let mut matched: Option<AuthenticatedKey> = None;
    for key in api_keys.iter().filter(|key| !key.disabled) {
        if constant_time_eq(candidate_hash.as_bytes(), key.key_hash.as_bytes()) {
            matched = Some(AuthenticatedKey {
                scope: key.scopes,
                fingerprint: key_fingerprint(&key.key_hash),
                id: key.id.clone(),
                from_store: false,
            });
        }
    }
    matched
}

/// Whether `presented` matches the configured UI token. The
/// stored value is the token's SHA-256 hash (S-40: plaintext
/// is hashed at ingestion in `with_store` and never retained).
fn ui_token_match(presented: &str, ui_token_hash: Option<&str>) -> bool {
    match ui_token_hash {
        Some(hash) if !hash.is_empty() => {
            constant_time_eq(sha256_hex(presented).as_bytes(), hash.as_bytes())
        }
        _ => false,
    }
}

/// Credential tier presented to `state` (S-08 auth-status):
/// loopback bypass first, then in-memory/store API key, then
/// UI token. Store lookup failures fail closed to
/// `Unauthenticated` (see `store_key_auth`). Tier semantics
/// and precedence live in [`authz`].
pub(crate) async fn presented_tier_for_state(
    state: &GatewayState,
    presented: Option<&str>,
) -> PresentedTier {
    if is_loopback_bind(&state.bind) {
        return PresentedTier::Loopback;
    }
    let Some(presented) = presented else {
        return PresentedTier::Unauthenticated;
    };
    let in_memory = api_key_auth(presented, &state.api_keys);
    let stored = match &in_memory {
        None => store_key_auth(state, Some(presented)).await,
        Some(_) => None,
    };
    let ui = ui_token_match(presented, state.ui_token_hash.as_deref());
    let scope = in_memory.as_ref().or(stored.as_ref()).map(|key| key.scope);
    authz::presented_tier_for(false, scope, ui)
}

/// One parsed `STRIXD_API_KEYS` entry (`#267`): `admin:<key>` grants
/// admin scope; `inference:<key>` (or a bare key, the safe backward-
/// compatible default) grants inference scope only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvApiKey {
    /// Plaintext key value with the scope prefix stripped (never
    /// logged or stored).
    pub key: String,
    /// Effective credential scope.
    pub scope: strixd_core::KeyScope,
}

/// Parses `STRIXD_API_KEYS` entries with optional scope prefixes:
/// comma-separated entries, trimmed, empty entries skipped;
/// `admin:<key>` marks an admin-scoped key, `inference:<key>` (or
/// bare `<key>`) is inference-scoped. Invalid prefixes with an empty
/// key, whitespace/control characters in a key, and duplicate keys
/// fail loud without echoing key material.
///
/// # Errors
///
/// Returns [`GatewayError::InvalidConfig`] on malformed/duplicate
/// entries (fail-closed boot).
pub fn parse_env_api_key_entries(value: Option<&str>) -> Result<Vec<EnvApiKey>, GatewayError> {
    let Some(raw) = value else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw_entry in raw.split(',') {
        let entry = raw_entry.trim();
        if entry.is_empty() {
            continue;
        }
        let (scope, key) = if let Some(rest) = entry.strip_prefix("admin:") {
            (strixd_core::KeyScope::Admin, rest)
        } else if let Some(rest) = entry.strip_prefix("inference:") {
            (strixd_core::KeyScope::Inference, rest)
        } else {
            (strixd_core::KeyScope::Inference, entry)
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(GatewayError::InvalidConfig(
                "invalid STRIXD_API_KEYS entry: empty key after scope prefix".to_string(),
            ));
        }
        if key.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
            return Err(GatewayError::InvalidConfig(
                "invalid STRIXD_API_KEYS entry: key contains whitespace or control characters"
                    .to_string(),
            ));
        }
        if !seen.insert(key.to_string()) {
            return Err(GatewayError::InvalidConfig(
                "duplicate key entry in STRIXD_API_KEYS (key values are never echoed)".to_string(),
            ));
        }
        entries.push(EnvApiKey {
            key: key.to_string(),
            scope,
        });
    }
    Ok(entries)
}

/// Builds [`ApiKeyConfig`]s from plaintext bearer keys.
///
/// Keys are hashed with `SHA-256` at load; plaintext is never
/// stored. Ids are `env-1`, `env-2`, ... in order. All keys are
/// inference-scoped (the safe default).
#[must_use]
pub fn api_keys_from_plaintext(keys: &[String]) -> Vec<ApiKeyConfig> {
    plaintext_keys_with_scope(keys, strixd_core::KeyScope::Inference, "env")
}

fn plaintext_keys_with_scope(
    keys: &[String],
    scope: strixd_core::KeyScope,
    prefix: &str,
) -> Vec<ApiKeyConfig> {
    keys.iter()
        .enumerate()
        .map(|(index, key)| ApiKeyConfig {
            id: format!("{prefix}-{}", index + 1),
            label: String::new(),
            key_hash: sha256_hex(key),
            created_at_unix_ms: None,
            disabled: false,
            scopes: scope,
        })
        .collect()
}

/// Parses comma-separated plaintext keys from an environment value,
/// stripping an optional `admin:`/`inference:` scope prefix (legacy
/// inference-only helper; scoped parsing lives in
/// [`parse_env_api_key_entries`]).
#[must_use]
pub fn parse_env_api_keys(value: Option<&str>) -> Vec<String> {
    value.map_or_else(Vec::new, |raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                entry
                    .strip_prefix("admin:")
                    .or_else(|| entry.strip_prefix("inference:"))
                    .unwrap_or(entry)
                    .trim()
                    .to_string()
            })
            .filter(|key| !key.is_empty())
            .collect()
    })
}

/// Shared gateway state: routes, credentials, backend, HTTP client.
///
/// `routes` is shared interior state (`Arc<Mutex<Vec<Route>>>`):
/// axum clones `GatewayState` per request, so a plain `Vec` would
/// snapshot at router build and `POST /api/v1/routes` mutations
/// would be invisible to later requests. When the state carries
/// a `Store`, routes created via the API are persisted to the
/// `routes` table (migration `0002`) before registration and
/// loaded back at boot, so they survive a restart; without a
/// store they stay memory-only (tests/dev). See `docs/NOTES.md`.
pub struct GatewayState {
    routes: Arc<std::sync::Mutex<Vec<Route>>>,
    api_keys: Vec<ApiKeyConfig>,
    /// SHA-256 hash of the UI token (S-40: plaintext hashed at
    /// ingestion in `with_store`, never retained).
    ui_token_hash: Option<String>,
    bind: SocketAddr,
    backend: Arc<dyn SlotBackend>,
    client: reqwest::Client,
    store: Option<Store>,
    config: Arc<std::sync::RwLock<StrixdConfig>>,
    /// Shared `MCP` visibility policy, operator tool-defaults
    /// overlay and `tools/list_changed` announcement state.
    mcp_runtime: Arc<mcp::McpRuntime>,
    /// Effective `Tier Store` for downloads (S-17 system-service
    /// remap of an unset `model_dir`); defaults to
    /// `config.tier_store`. Kept separate from `config` so the
    /// S-28 changeset base stays the config as loaded from disk.
    effective_tier_store: TierStore,
    /// Optional injected downloader for the management download
    /// route (test seam only; `None` builds the production
    /// public-HTTPS downloader with DNS/redirect guards on demand).
    downloader: Option<Downloader>,
    config_path: Option<PathBuf>,
    sysfs_roots: SysfsRoots,
    /// Injectable paths for the CLI-appended doctor checks (#237);
    /// defaults are the real host `/`, `/etc/passwd`,
    /// `/run/systemd/dynamic-uid`, and env-derived store DB path.
    doctor_paths: doctor::DoctorPaths,
    telemetry_interval: Duration,
    runners_url: Option<String>,
    /// Optional injected `runners.json` client (test seam only;
    /// `None` builds the production public-HTTPS registry client).
    runner_registry_client: Option<RunnerRegistryClient>,
    origin_policy: OriginPolicy,
    /// Per-Slot admission registry (S-30/MB-05), shared across
    /// clones so permits/accounting are process-global per Slot.
    admission: Arc<SlotAdmission>,
    admission_timeout: Duration,
    /// Fair bounded admission policy (MB-05): global and per-client
    /// pending caps. Defaults 16/16 (serve default per-client is
    /// `--max-pending`, not `MBufo` header default 4).
    admission_policy: AdmissionPolicy,
    /// Optional per-request deadline budget (0 = none) applied from
    /// dispatch start; header `X-Strixd-Request-Timeout-Ms` can
    /// still set an earlier per-request deadline.
    admission_request_timeout: Duration,
    /// Process counters exposed on `/metrics`.
    metrics: Arc<GatewayMetrics>,
    /// Gateway-side liveness state (`device_lost` sticky + no-progress
    /// stall watchdog) merged into status and dispatch gating.
    liveness: Arc<GatewayLiveness>,
    /// Live-stream revocation registry (S-40), shared across clones.
    stream_registry: Arc<StreamRevocationRegistry>,
    /// Single-bus SSE event bus (S-41), shared across clones.
    event_bus: Arc<sse_bus::EventBus>,
    /// Streaming stall guard bounds (S-33): idle gap after the
    /// first chunk, and optional total stream lifetime.
    stream_idle_timeout: Duration,
    stream_total_timeout: Duration,
    /// Opt-in strict preflight validation (`STRIXD_PREFLIGHT`).
    preflight_enabled: bool,
    /// Opt-in repeated-history loop guard (`STRIXD_LOOP_GUARD`).
    loop_guard_enabled: bool,
    /// Opt-in per-model sampling preset injection
    /// (`STRIXD_SAMPLING_PRESETS`); default off preserves raw bytes.
    sampling_presets_enabled: bool,
    /// SSE heartbeat interval (MB-05; default 15s, zero disables).
    sse_heartbeat_interval: Duration,
    /// Deferred stream-header delay (MB-05; default 5s, zero
    /// disables early header commit).
    stream_headers_timeout: Duration,
    /// Per-response streamed output byte ceiling (MB-05; default
    /// 1 MiB, zero disables).
    stream_max_output_bytes: u64,
    /// Recipe/model paths for `/props` (admin-only; redacted for
    /// inference-scoped callers).
    model_paths: Arc<HashMap<String, PathBuf>>,
    /// Shared lineup-mutation boundary (S-59): serializes lineup
    /// converge/export with every other writer of assignments/routes
    /// (operator pin changes, route creation and its detached
    /// settlement/rollback).
    lineup_lock: Arc<tokio::sync::Mutex<()>>,
    /// Per-entry startup auto-load outcomes (PB-09/MB-06), shared with
    /// the detached boot-restore task and surfaced by
    /// `GET /api/v1/startup-models`.
    startup_outcomes: Arc<std::sync::Mutex<Vec<StartupOutcome>>>,
}

impl GatewayState {
    /// Builds state from routes and keys, validating both.
    ///
    /// Disabled keys are dropped. Duplicate route aliases and
    /// invalid routes or keys are rejected.
    ///
    /// # Errors
    ///
    /// Returns [`GatewayError::InvalidConfig`] for invalid or
    /// duplicate routes/keys, or when the HTTP client cannot build.
    pub fn new(
        routes: Vec<Route>,
        api_keys: Vec<ApiKeyConfig>,
        ui_token: Option<String>,
        bind: SocketAddr,
        backend: Arc<dyn SlotBackend>,
    ) -> Result<Self, GatewayError> {
        Self::with_store(routes, api_keys, ui_token, bind, backend, None)
    }

    /// Validates this state's bind/auth combination.
    ///
    /// # Errors
    ///
    /// Returns [`GatewayError::AuthNotConfigured`] for a
    /// non-loopback bind without credentials.
    pub fn validate(&self) -> Result<(), GatewayError> {
        validate_bind_auth(self.bind, &self.api_keys, self.ui_token_hash.as_deref())
    }

    /// Builds state with an optional store for API-key lookups.
    ///
    /// # Errors
    ///
    /// Returns [`GatewayError::InvalidConfig`] on invalid input.
    #[allow(clippy::needless_pass_by_value)]
    pub fn with_store(
        routes: Vec<Route>,
        api_keys: Vec<ApiKeyConfig>,
        ui_token: Option<String>,
        bind: SocketAddr,
        backend: Arc<dyn SlotBackend>,
        store: Option<Store>,
    ) -> Result<Self, GatewayError> {
        let mut seen_aliases: Vec<&str> = Vec::new();
        for route in &routes {
            route
                .validate()
                .map_err(|error| GatewayError::InvalidConfig(error.to_string()))?;
            if seen_aliases.contains(&route.alias.as_str()) {
                return Err(GatewayError::InvalidConfig(format!(
                    "duplicate route alias: {}",
                    route.alias
                )));
            }
            seen_aliases.push(&route.alias);
        }
        let mut valid_keys: Vec<ApiKeyConfig> = Vec::new();
        for key in &api_keys {
            key.validate()
                .map_err(|error| GatewayError::InvalidConfig(error.to_string()))?;
            if !key.disabled {
                valid_keys.push(key.clone());
            }
        }
        // Fail closed at construction: non-loopback binds must carry
        // credentials in the SAME state the middleware enforces.
        validate_bind_auth(bind, &valid_keys, ui_token.as_deref())?;
        let event_bus = backend.event_bus();
        let metrics = Arc::new(GatewayMetrics::new());
        let liveness = Arc::new(GatewayLiveness::new(Duration::ZERO, Arc::clone(&metrics)));
        Ok(Self {
            routes: Arc::new(std::sync::Mutex::new(routes)),
            api_keys: valid_keys,
            ui_token_hash: ui_token
                .as_deref()
                .filter(|token| !token.is_empty())
                .map(sha256_hex),
            bind,
            backend,
            client: upstream_client()?,
            store,
            config: Arc::new(std::sync::RwLock::new(StrixdConfig::default())),
            mcp_runtime: Arc::new(mcp::McpRuntime::default()),
            effective_tier_store: StrixdConfig::default().tier_store,
            downloader: None,
            config_path: None,
            sysfs_roots: SysfsRoots::default(),
            doctor_paths: doctor::DoctorPaths::default(),
            telemetry_interval: crate::api::DEFAULT_TELEMETRY_INTERVAL,
            runners_url: None,
            runner_registry_client: None,
            origin_policy: OriginPolicy::default(),
            admission: Arc::new(SlotAdmission::new()),
            admission_timeout: ADMISSION_WAIT_TIMEOUT,
            admission_policy: AdmissionPolicy::default(),
            admission_request_timeout: Duration::ZERO,
            metrics,
            liveness,
            stream_registry: Arc::new(StreamRevocationRegistry::new()),
            event_bus,
            stream_idle_timeout: strixd_core::budget::HEALTH_TIMEOUT,
            stream_total_timeout: Duration::ZERO,
            preflight_enabled: preflight::preflight_enabled_from_env(),
            loop_guard_enabled: loop_guard::loop_guard_enabled_from_env(),
            sampling_presets_enabled: sampling_presets_enabled_from_env(),
            sse_heartbeat_interval: DEFAULT_SSE_HEARTBEAT_INTERVAL,
            stream_headers_timeout: DEFAULT_STREAM_HEADERS_TIMEOUT,
            stream_max_output_bytes: DEFAULT_STREAM_MAX_OUTPUT_BYTES,
            model_paths: Arc::new(HashMap::new()),
            lineup_lock: Arc::new(tokio::sync::Mutex::new(())),
            startup_outcomes: Arc::new(std::sync::Mutex::new(Vec::new())),
        })
    }

    /// Bare loopback gateway: no routes, no keys, no backend.
    ///
    /// Completions for any model answer `404` (no routes) and
    /// `/v1/models` returns an empty list. Store-backed endpoints
    /// answer `503` until a state is built with
    /// [`Self::with_store`] (the CLI `serve` arm does this).
    #[must_use]
    pub fn default_local() -> Self {
        Self::new(
            Vec::new(),
            Vec::new(),
            None,
            "127.0.0.1:8080".parse().expect("valid default bind"),
            Arc::new(UnavailableBackend),
        )
        .expect("default local gateway state is valid")
    }

    /// Router with this state and bind-aware auth applied.
    pub fn app(&self) -> Router {
        build_router_with_state(self)
    }

    /// Clones shared state for router construction.
    #[must_use]
    pub fn clone_state(&self) -> Self {
        Self {
            routes: Arc::clone(&self.routes),
            api_keys: self.api_keys.clone(),
            ui_token_hash: self.ui_token_hash.clone(),
            bind: self.bind,
            backend: Arc::clone(&self.backend),
            client: self.client.clone(),
            store: self.store.clone(),
            config: Arc::clone(&self.config),
            mcp_runtime: Arc::clone(&self.mcp_runtime),
            effective_tier_store: self.effective_tier_store.clone(),
            downloader: self.downloader.clone(),
            config_path: self.config_path.clone(),
            sysfs_roots: self.sysfs_roots.clone(),
            doctor_paths: self.doctor_paths.clone(),
            telemetry_interval: self.telemetry_interval,
            runners_url: self.runners_url.clone(),
            runner_registry_client: self.runner_registry_client.clone(),
            origin_policy: self.origin_policy.clone(),
            admission: Arc::clone(&self.admission),
            admission_timeout: self.admission_timeout,
            admission_policy: self.admission_policy,
            admission_request_timeout: self.admission_request_timeout,
            metrics: Arc::clone(&self.metrics),
            liveness: Arc::clone(&self.liveness),
            stream_registry: Arc::clone(&self.stream_registry),
            event_bus: Arc::clone(&self.event_bus),
            stream_idle_timeout: self.stream_idle_timeout,
            stream_total_timeout: self.stream_total_timeout,
            preflight_enabled: self.preflight_enabled,
            loop_guard_enabled: self.loop_guard_enabled,
            sampling_presets_enabled: self.sampling_presets_enabled,
            sse_heartbeat_interval: self.sse_heartbeat_interval,
            stream_headers_timeout: self.stream_headers_timeout,
            stream_max_output_bytes: self.stream_max_output_bytes,
            model_paths: Arc::clone(&self.model_paths),
            lineup_lock: Arc::clone(&self.lineup_lock),
            startup_outcomes: Arc::clone(&self.startup_outcomes),
        }
    }

    /// Current per-entry startup auto-load outcomes (empty before the
    /// boot restore task starts).
    #[must_use]
    pub fn startup_outcomes(&self) -> Vec<StartupOutcome> {
        self.startup_outcomes
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Spawns the detached boot restore for the configured
    /// `startup_models` set: primary first, per-entry failures logged
    /// and recorded non-fatally. Returns the task handle so tests can
    /// await it; production boot fires-and-forgets it so listener bind
    /// is never blocked by heavy model loads.
    #[must_use]
    pub fn spawn_startup_models(&self) -> tokio::task::JoinHandle<Vec<StartupOutcome>> {
        let backend = Arc::clone(&self.backend);
        let entries = self.config_snapshot().startup_models;
        let outcomes = Arc::clone(&self.startup_outcomes);
        tokio::spawn(async move { startup::load_startup_models(backend, &entries, outcomes).await })
    }

    /// Spawns the startup restore only when `startup_models` is non-empty;
    /// `None` for the common empty case (boot leaves no background task).
    #[must_use]
    pub fn maybe_spawn_startup_models(
        &self,
    ) -> Option<tokio::task::JoinHandle<Vec<StartupOutcome>>> {
        if self.config_snapshot().startup_models.is_empty() {
            None
        } else {
            Some(self.spawn_startup_models())
        }
    }

    /// Sets the admission wait budget (S-30; default
    /// [`ADMISSION_WAIT_TIMEOUT`]). Tests use a short budget to
    /// exercise the shed path without waiting in real time.
    #[must_use]
    pub fn with_admission_timeout(mut self, timeout: Duration) -> Self {
        self.admission_timeout = timeout;
        self
    }

    /// The shared SSE event bus (S-41) adopted from the backend.
    #[must_use]
    pub fn event_bus(&self) -> Arc<sse_bus::EventBus> {
        Arc::clone(&self.event_bus)
    }

    /// Sets the streaming idle timeout (S-33; default
    /// [`strixd_core::budget::HEALTH_TIMEOUT`], 300s): max gap
    /// between chunks after the first chunk of a streamed
    /// response. Zero disables the idle bound.
    #[must_use]
    pub fn with_stream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.stream_idle_timeout = timeout;
        self
    }

    /// Sets the streaming total timeout (S-33; default zero =
    /// off): hard cap on one streamed response's lifetime.
    #[must_use]
    pub fn with_stream_total_timeout(mut self, timeout: Duration) -> Self {
        self.stream_total_timeout = timeout;
        self
    }

    /// Enables opt-in strict preflight validation (tests/builder).
    #[must_use]
    pub fn with_preflight_enabled(mut self, enabled: bool) -> Self {
        self.preflight_enabled = enabled;
        self
    }

    /// Enables the opt-in repeated-history loop guard.
    #[must_use]
    pub fn with_loop_guard_enabled(mut self, enabled: bool) -> Self {
        self.loop_guard_enabled = enabled;
        self
    }

    /// Enables opt-in sampling preset injection (mutates request JSON
    /// only when enabled; default pass-through stays byte-exact).
    #[must_use]
    pub fn with_sampling_presets_enabled(mut self, enabled: bool) -> Self {
        self.sampling_presets_enabled = enabled;
        self
    }

    pub(crate) const fn preflight_enabled(&self) -> bool {
        self.preflight_enabled
    }

    pub(crate) const fn loop_guard_enabled(&self) -> bool {
        self.loop_guard_enabled
    }

    pub(crate) const fn sampling_presets_enabled(&self) -> bool {
        self.sampling_presets_enabled
    }

    /// Ordered candidate identifiers for one model/assignment/alias
    /// (model, assignment, recipe id, recipe name) used for
    /// conservative reasoning/sampling capability inference.
    async fn model_identifiers(&self, model: &str) -> Vec<String> {
        if strixd_core::reasoning::infer_family(model)
            != strixd_core::reasoning::ReasoningFamily::Unknown
        {
            return vec![model.to_string()];
        }
        let assignments = self.backend.list_assignments().await.unwrap_or_default();
        let recipes = self.backend.recipes().await;
        let mut identifiers = collect_model_identifiers(model, &assignments, &recipes);
        for route in self.routes_snapshot() {
            if route.alias == model || route.assignment_name == model {
                for candidate in [&route.assignment_name, &route.alias] {
                    for identifier in collect_model_identifiers(candidate, &assignments, &recipes) {
                        if !identifiers.contains(&identifier) {
                            identifiers.push(identifier);
                        }
                    }
                }
            }
        }
        identifiers
    }

    pub(crate) async fn reasoning_capability_for_model(
        &self,
        model: &str,
    ) -> strixd_core::reasoning::ReasoningCapability {
        let identifiers = self.model_identifiers(model).await;
        strixd_core::reasoning::capability_for_identifiers(identifiers.iter().map(String::as_str))
    }

    /// Builder: sets the fair bounded admission policy (MB-05).
    #[must_use]
    pub fn with_admission_policy(mut self, policy: AdmissionPolicy) -> Self {
        self.admission_policy = policy;
        self
    }

    /// Builder: sets the per-request deadline budget (0 disables).
    #[must_use]
    pub fn with_admission_request_timeout(mut self, timeout: Duration) -> Self {
        self.admission_request_timeout = timeout;
        self
    }

    /// Builder: sets the SSE heartbeat interval (zero disables).
    #[must_use]
    pub fn with_sse_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.sse_heartbeat_interval = interval;
        self
    }

    /// Builder: sets the deferred stream-header delay (zero disables).
    #[must_use]
    pub fn with_stream_headers_timeout(mut self, timeout: Duration) -> Self {
        self.stream_headers_timeout = timeout;
        self
    }

    /// Builder: sets the streamed output byte ceiling (zero disables).
    #[must_use]
    pub fn with_stream_max_output_bytes(mut self, max_bytes: u64) -> Self {
        self.stream_max_output_bytes = max_bytes;
        self
    }

    /// Builder: installs model paths for admin-only `/props`.
    #[must_use]
    pub fn with_model_paths(mut self, model_paths: HashMap<String, PathBuf>) -> Self {
        self.model_paths = Arc::new(model_paths);
        self
    }

    /// Builder: enables the no-progress stall watchdog (zero disables).
    #[must_use]
    pub fn with_stall_timeout(mut self, timeout: Duration) -> Self {
        self.liveness = Arc::new(GatewayLiveness::new(timeout, Arc::clone(&self.metrics)));
        self
    }

    /// Effective per-request deadline: the earlier of the configured
    /// dispatch budget and an `X-Strixd-Request-Timeout-Ms` header.
    fn request_deadline(&self, headers: &HeaderMap, started: Instant) -> Option<Instant> {
        let configured = (!self.admission_request_timeout.is_zero())
            .then(|| started + self.admission_request_timeout);
        let header = headers
            .get("x-strixd-request-timeout-ms")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|millis| *millis > 0)
            .map(|millis| started + Duration::from_millis(millis));
        match (configured, header) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Acquire an admission permit for `target`'s Slot (S-30/MB-05).
    async fn acquire_admission(
        &self,
        target: &UpstreamTarget,
        client: &str,
        deadline: Option<Instant>,
    ) -> AdmissionOutcome {
        self.admission
            .admit(AdmissionRequest {
                slot_id: target.slot_id.clone(),
                max_inflight: target.max_inflight,
                client: client.to_string(),
                timeout: self.admission_timeout,
                deadline,
                policy: self.admission_policy,
            })
            .await
    }

    /// Sets the daemon config used by the management API
    /// (`nvme_tier_dir` for `doctor`, `Tier Store` layout for
    /// downloads). Builder for tests and the CLI `serve` arm.
    #[must_use]
    pub fn with_config(mut self, config: StrixdConfig) -> Self {
        self.effective_tier_store = config.tier_store.clone();
        self.mcp_runtime
            .set_policy(mcp::McpPolicy::from_config(&config.mcp));
        self.mcp_runtime
            .set_tool_defaults(config.mcp.tool_defaults.clone());
        *self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config;
        self
    }

    /// Snapshot of the in-memory config used by management handlers.
    #[must_use]
    pub fn config_snapshot(&self) -> StrixdConfig {
        self.config
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Shared `MCP` runtime state.
    #[must_use]
    pub fn mcp_runtime(&self) -> Arc<mcp::McpRuntime> {
        Arc::clone(&self.mcp_runtime)
    }

    /// Replaces the in-memory config snapshot after a persisted
    /// config update. Restart-required runtime switches stay on
    /// their boot values; only the settings API base and
    /// read-only projections read this snapshot.
    pub fn set_config_snapshot(&self, config: StrixdConfig) {
        *self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config;
    }

    /// Current `MCP` visibility policy.
    #[must_use]
    pub fn mcp_policy(&self) -> mcp::McpPolicy {
        self.mcp_runtime.policy()
    }

    /// Replaces the runtime `MCP` visibility policy (used by
    /// tests and future hot settings; no restart required).
    pub fn set_mcp_policy(&self, policy: mcp::McpPolicy) {
        self.mcp_runtime.set_policy(policy);
    }

    /// Current operator tool-defaults overlay.
    #[must_use]
    pub fn tool_defaults(&self) -> Vec<strixd_core::ToolDefaultsEntry> {
        self.mcp_runtime.tool_defaults()
    }

    /// Applies an immediate operator tool-defaults update to the
    /// runtime overlay and the in-memory config leaf (the on-disk
    /// write is performed by the caller through `ConfigStore`).
    pub fn apply_tool_defaults(&self, entries: &[strixd_core::ToolDefaultsEntry]) {
        self.mcp_runtime.set_tool_defaults(entries.to_vec());
        self.config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .mcp
            .tool_defaults = entries.to_vec();
    }

    /// Overrides the effective `Tier Store` used by downloads
    /// (the CLI `serve` arm passes the S-17-remapped store
    /// here while `config` stays as loaded from disk, so S-28
    /// changeset bases match the file). Builder for tests and
    /// the CLI `serve` arm.
    #[must_use]
    pub fn with_effective_tier_store(mut self, tier_store: TierStore) -> Self {
        self.effective_tier_store = tier_store;
        self
    }

    /// Injects a specific downloader for `POST /api/v1/downloads`
    /// (test seam: tests inject an explicit loopback-mock downloader
    /// instead of weakening the production default; production
    /// leaves this unset so the public-HTTPS SSRF policy applies).
    #[must_use]
    pub fn with_downloader(mut self, downloader: Downloader) -> Self {
        self.downloader = Some(downloader);
        self
    }

    /// Sets the on-disk config file path for the S-28
    /// `PUT /api/v1/config` write seam (`None` keeps PUT
    /// answering `503 config_not_configured`; preview still
    /// computes against [`Self::with_config`]'s in-memory
    /// config). Builder for tests and the CLI `serve` arm,
    /// which resolves the same path `load_config` reads.
    #[must_use]
    pub fn with_config_path(mut self, path: Option<PathBuf>) -> Self {
        self.config_path = path;
        self
    }

    /// Sets the injectable `sysfs` roots (real `/sys`, `/dev`,
    /// `/opt`, `/proc/self/status`, `/etc/group` by default;
    /// tests inject temp fixtures).
    #[must_use]
    pub fn with_sysfs_roots(mut self, roots: SysfsRoots) -> Self {
        self.sysfs_roots = roots;
        self
    }

    /// Sets the telemetry SSE tick interval (default `2s`;
    /// tests use `50ms`). A zero interval is clamped to `10ms`
    /// so the stream can never busy-loop.
    #[must_use]
    pub fn with_telemetry_interval(mut self, interval: Duration) -> Self {
        self.telemetry_interval = if interval.is_zero() {
            Duration::from_millis(10)
        } else {
            interval
        };
        self
    }

    /// Sets injectable paths for the CLI-appended doctor checks
    /// (`permissions` audit root/passwd/dynamic-uid and schema DB
    /// override); builder for tests (#237).
    #[must_use]
    pub fn with_doctor_paths(mut self, paths: doctor::DoctorPaths) -> Self {
        self.doctor_paths = paths;
        self
    }

    /// Sets the `runners.json` registry URL for
    /// `GET /api/v1/runners` (`None` keeps the endpoint `503`).
    /// Empty/whitespace URLs normalize to `None`.
    #[must_use]
    pub fn with_runners_url(mut self, url: Option<String>) -> Self {
        self.runners_url = url.filter(|url| !url.trim().is_empty());
        self
    }

    /// Injects a specific registry client for `GET /api/v1/runners`
    /// (test seam: tests inject an explicit loopback-mock client
    /// instead of weakening the production public-HTTPS policy).
    #[must_use]
    pub fn with_runner_registry_client(mut self, client: RunnerRegistryClient) -> Self {
        self.runner_registry_client = Some(client);
        self
    }

    /// Sets the `Origin` allowlist for state-changing
    /// requests (S-09; from `STRIXD_ALLOWED_ORIGINS` at boot
    /// via [`parse_allowed_origins`]). Builder for tests and
    /// the CLI `serve` arm.
    #[must_use]
    pub fn with_origin_policy(mut self, policy: OriginPolicy) -> Self {
        self.origin_policy = policy;
        self
    }

    fn find_route(&self, alias: &str) -> Option<Route> {
        self.routes_snapshot()
            .into_iter()
            .find(|route| route.alias == alias)
    }

    /// Whether `model` resolves to a `Route`: as an `Assignment`
    /// name (primary, S-25) or as a `Route` alias (one-release
    /// compat shim). The backend worker applies the same two-map
    /// resolution authoritatively.
    fn resolve_model(&self, model: &str) -> bool {
        self.routes_snapshot()
            .iter()
            .any(|route| route.alias == model || route.assignment_name == model)
    }

    fn routes_snapshot(&self) -> Vec<Route> {
        lock_routes(&self.routes).clone()
    }

    /// Removes a runtime `Route` by alias (rollback helper for
    /// create-then-persist; returns whether one was present).
    fn remove_route(&self, alias: &str) -> bool {
        let mut routes = lock_routes(&self.routes);
        let before = routes.len();
        routes.retain(|existing| existing.alias != alias);
        routes.len() != before
    }

    /// Inserts a runtime `Route`; returns `false` when the alias
    /// already exists.
    fn insert_route(&self, route: Route) -> bool {
        let mut routes = lock_routes(&self.routes);
        if routes.iter().any(|existing| existing.alias == route.alias) {
            return false;
        }
        routes.push(route);
        true
    }

    /// Replaces the gateway's in-memory Route registry (S-59 lineup
    /// converge; the backend worker applies the same target map).
    fn set_routes(&self, routes: Vec<Route>) {
        *lock_routes(&self.routes) = routes;
    }

    /// Replaces one runtime Route by alias (route update lifecycle,
    /// issue #281). Returns `false` when the alias is absent.
    fn replace_route(&self, route: Route) -> bool {
        let mut routes = lock_routes(&self.routes);
        let Some(existing) = routes.iter_mut().find(|entry| entry.alias == route.alias) else {
            return false;
        };
        *existing = route;
        true
    }

    /// Assignment name -> Recipe id snapshot for resolve-time logging
    /// and attribution. Store rows first, then any backend-only
    /// runtime/mock Assignments not in the store.
    async fn assignment_recipe_map(&self) -> HashMap<String, String> {
        let mut map = HashMap::new();
        if let Some(store) = &self.store
            && let Ok(rows) = store.list_assignments().await
        {
            for row in rows {
                map.insert(row.name, row.recipe_id);
            }
        }
        if let Ok(rows) = self.backend.list_assignments().await {
            for assignment in rows {
                map.entry(assignment.name).or_insert(assignment.recipe_id);
            }
        }
        map
    }

    /// Resolves the ordered `Assignment` chain for one model string
    /// (Route alias or direct Assignment name). Mirrors the worker's
    /// assignment-first collision rule: an Assignment name referenced
    /// by another Route wins over a colliding Route alias; a Route's
    /// own primary Assignment (same name as an implicit alias) uses
    /// that Route's full chain.
    async fn inference_attempts(&self, model: &str) -> Option<Vec<RouteAttempt>> {
        let routes = self.routes_snapshot();
        let references_model_as_assignment = routes
            .iter()
            .any(|route| route.alias != model && route.assignment_names().contains(&model));
        let chain: Vec<String> = if !references_model_as_assignment {
            if let Some(route) = routes.iter().find(|route| route.alias == model) {
                route
                    .assignment_names()
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            } else if routes
                .iter()
                .any(|route| route.assignment_names().contains(&model))
            {
                vec![model.to_string()]
            } else {
                return None;
            }
        } else if routes
            .iter()
            .any(|route| route.assignment_names().contains(&model))
        {
            vec![model.to_string()]
        } else {
            return None;
        };
        let recipes = self.assignment_recipe_map().await;
        Some(
            chain
                .into_iter()
                .map(|assignment_name| {
                    let recipe_id = recipes.get(&assignment_name).cloned();
                    let slot_id = slot_id_for_assignment(&assignment_name);
                    RouteAttempt {
                        assignment_name,
                        recipe_id,
                        slot_id,
                    }
                })
                .collect(),
        )
    }

    /// Returns the resolved `RecipeTask` of any attempt in `model`'s
    /// chain that is known from the backend catalog and differs
    /// from `required`. `None` means every known attempt matches
    /// (or no task metadata is available, e.g. test doubles).
    /// Checked before `ensure_target_for_model` so a cross-modality
    /// request is rejected without loading a `Slot`.
    pub(crate) async fn incompatible_model_task(
        &self,
        model: &str,
        required: RecipeTask,
    ) -> Option<RecipeTask> {
        let attempts = self.inference_attempts(model).await?;
        let recipes = self.backend.recipes().await;
        let tasks_by_id: HashMap<&str, RecipeTask> = recipes
            .iter()
            .map(|recipe| (recipe.id.as_str(), recipe.task))
            .collect();
        for attempt in &attempts {
            let Some(recipe_id) = attempt.recipe_id.as_deref() else {
                continue;
            };
            let Some(task) = tasks_by_id.get(recipe_id).copied() else {
                continue;
            };
            if task != required {
                return Some(task);
            }
        }
        None
    }

    /// Attempts the resolved chain in order on backend/load failures,
    /// logging one structured decision line per attempt with the
    /// alias, recipe, slot, and reason/fallback cause. Stops on the
    /// first success; client/validation errors never reach this path.
    pub(crate) async fn ensure_target_for_model(
        &self,
        model: &str,
    ) -> Result<SelectedTarget, GatewayError> {
        let Some(attempts) = self.inference_attempts(model).await else {
            return Err(GatewayError::Backend(format!(
                "unknown route alias: {model}"
            )));
        };
        let total = attempts.len();
        let mut last_error: Option<GatewayError> = None;
        let mut previous_failure = String::new();
        for (index, attempt) in attempts.iter().enumerate() {
            match self
                .backend
                .ensure_loaded_route(model, &attempt.assignment_name)
                .await
            {
                Ok(target) => {
                    let reason = if index == 0 {
                        "resolved".to_string()
                    } else {
                        format!("resolved: failover after {previous_failure}")
                    };
                    log_route_decision(
                        model,
                        attempt.recipe_id.as_deref(),
                        Some(&attempt.slot_id),
                        &reason,
                    );
                    return Ok(SelectedTarget {
                        target,
                        assignment_name: attempt.assignment_name.clone(),
                    });
                }
                Err(error) if failover_eligible(&error) => {
                    let detail = redact_log_line(&error.to_string());
                    let summary = format!(
                        "{} ({detail})",
                        attempt
                            .recipe_id
                            .as_deref()
                            .unwrap_or(attempt.assignment_name.as_str())
                    );
                    if index + 1 < total {
                        log_route_decision(
                            model,
                            attempt.recipe_id.as_deref(),
                            Some(&attempt.slot_id),
                            &format!("fallback: {detail}"),
                        );
                    } else {
                        log_route_decision(
                            model,
                            attempt.recipe_id.as_deref(),
                            Some(&attempt.slot_id),
                            &format!("failed: {detail}"),
                        );
                    }
                    previous_failure = summary;
                    last_error = Some(error);
                }
                Err(error) => {
                    let detail = redact_log_line(&error.to_string());
                    log_route_decision(
                        model,
                        attempt.recipe_id.as_deref(),
                        Some(&attempt.slot_id),
                        &format!("refused: {detail}"),
                    );
                    return Err(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            GatewayError::Backend(format!("no dispatch target for route alias: {model}"))
        }))
    }

    /// Zero-side-effect chain read for `/v1/messages/count_tokens`:
    /// returns the first already-loaded dispatch-ready Slot in the
    /// Route's ordered chain without loading or mutating anything.
    pub(crate) async fn loaded_target_for_model(
        &self,
        model: &str,
    ) -> Result<Option<UpstreamTarget>, GatewayError> {
        let Some(attempts) = self.inference_attempts(model).await else {
            return Ok(None);
        };
        let mut last_error = None;
        for attempt in attempts {
            match self.backend.loaded_target(&attempt.assignment_name).await {
                Ok(Some(target)) => return Ok(Some(target)),
                Ok(None) => {}
                Err(error) if failover_eligible(&error) => {
                    last_error = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        match last_error {
            Some(error) => Err(error),
            None => Ok(None),
        }
    }
}

fn lock_routes(
    routes: &Arc<std::sync::Mutex<Vec<Route>>>,
) -> std::sync::MutexGuard<'_, Vec<Route>> {
    routes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Clone for GatewayState {
    fn clone(&self) -> Self {
        self.clone_state()
    }
}

/// Builds the upstream HTTP client: loopback `http` plus `https`
/// with native roots, no total timeout (long generations), a
/// bounded redirect policy, and the shared upstream connect /
/// read-idle budgets (`strixd_core::budget`, S-06) also used by
/// the runtime fetch clients.
///
/// # Errors
///
/// Returns [`GatewayError::HttpClient`] when the client cannot build.
pub fn upstream_client() -> Result<reqwest::Client, GatewayError> {
    reqwest::Client::builder()
        .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
        .read_timeout(UPSTREAM_READ_IDLE)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| GatewayError::HttpClient(error.to_string()))
}

async fn healthz() -> Json<Value> {
    let has_ui = WebAssets::get("index.html").is_some();
    Json(json!({
        "status": "ok",
        "service": "strixd",
        "embedded_ui": has_ui,
    }))
}

#[derive(Debug, Serialize)]
struct ModelEntry {
    id: String,
    object: &'static str,
    created: u64,
    owned_by: &'static str,
    /// `ReasoningCapability` JSON shape (`unknown` for unmapped families).
    reasoning: Value,
    /// models.dev-shaped `reasoning_options` array.
    reasoning_options: Value,
    /// Resolved sampling preset defaults metadata (metadata-only; the
    /// gateway does not inject these unless explicitly opted in).
    sampling_defaults: Value,
    /// Declared `RecipeTask` of the model's resolved Recipe (`#283`);
    /// omitted when the backend snapshot carries no assignment/recipe.
    #[serde(skip_serializing_if = "Option::is_none")]
    task: Option<&'static str>,
}

fn collect_model_identifiers(
    model: &str,
    assignments: &[Assignment],
    recipes: &[Recipe],
) -> Vec<String> {
    let mut identifiers = vec![model.to_string()];
    if let Some(assignment) = assignments
        .iter()
        .find(|assignment| assignment.name == model)
    {
        identifiers.push(assignment.recipe_id.clone());
        if let Some(recipe) = recipes
            .iter()
            .find(|recipe| recipe.id == assignment.recipe_id)
        {
            identifiers.push(recipe.name.clone());
        }
    }
    identifiers
}

async fn list_models(State(state): State<GatewayState>) -> Json<Value> {
    // S-25: models are Assignment names. The list is the distinct
    // `assignment_name` set of the loaded Routes (first-seen
    // order): an Assignment no Route names is not model-callable,
    // and aliases are the one-release compat shim, not advertised.
    // S-63: quarantined Assignments are not advertised as
    // available models; the rest of the list still serves.
    let quarantined: std::collections::HashSet<String> = state
        .backend
        .quarantined_assignments()
        .await
        .map(|entries| entries.into_iter().map(|entry| entry.name).collect())
        .unwrap_or_default();
    let assignments = state.backend.list_assignments().await.unwrap_or_default();
    let recipes = state.backend.recipes().await;
    let mut seen: Vec<String> = Vec::new();
    let mut data: Vec<ModelEntry> = Vec::new();
    for route in state.routes_snapshot() {
        if quarantined.contains(&route.assignment_name) {
            continue;
        }
        if seen.contains(&route.assignment_name) {
            continue;
        }
        seen.push(route.assignment_name.clone());
        let mut identifiers =
            collect_model_identifiers(&route.assignment_name, &assignments, &recipes);
        for identifier in collect_model_identifiers(&route.alias, &assignments, &recipes) {
            if !identifiers.contains(&identifier) {
                identifiers.push(identifier);
            }
        }
        let capability = strixd_core::reasoning::capability_for_identifiers(
            identifiers.iter().map(String::as_str),
        );
        let sampling_defaults = strixd_core::sampling::resolved_sampling_metadata_for_identifiers(
            identifiers.iter().map(String::as_str),
            None,
        );
        let task = assignments
            .iter()
            .find(|assignment| assignment.name == route.assignment_name)
            .and_then(|assignment| {
                recipes
                    .iter()
                    .find(|recipe| recipe.id == assignment.recipe_id)
            })
            .map(|recipe| recipe.task.as_str());
        data.push(ModelEntry {
            id: route.assignment_name.clone(),
            object: "model",
            created: 0,
            owned_by: "strixd",
            reasoning: capability.to_json(),
            reasoning_options: capability.options_json(),
            sampling_defaults,
            task,
        });
    }
    Json(json!({ "object": "list", "data": data }))
}

fn openai_error(status: StatusCode, message: &str, kind: &str, code: &str) -> Response {
    openai_error_with_param(status, message, kind, code, None)
}

fn openai_error_with_param(
    status: StatusCode,
    message: &str,
    kind: &str,
    code: &str,
    param: Option<&str>,
) -> Response {
    let body = json!({
        "error": {
            "message": message,
            "type": kind,
            "param": param,
            "code": code,
        }
    });
    (status, Json(body)).into_response()
}

/// Authenticated-but-insufficient-scope rejection (S-40): the
/// credential is valid, its tier does not admit this route
/// class. Distinct from `401` (no/invalid credential).
fn forbidden_scope() -> Response {
    openai_error(
        StatusCode::FORBIDDEN,
        "credential scope does not admit this route class",
        "invalid_request_error",
        "insufficient_scope",
    )
}

fn unauthorized() -> Response {
    openai_error(
        StatusCode::UNAUTHORIZED,
        "invalid or missing API key",
        "invalid_request_error",
        "invalid_api_key",
    )
}

fn model_not_found(alias: &str) -> Response {
    openai_error(
        StatusCode::NOT_FOUND,
        &format!("model {alias:?} not found"),
        "invalid_request_error",
        "model_not_found",
    )
}

fn backend_unavailable(error: &GatewayError) -> Response {
    // S-03: a crash-loop refusal is still `503`, but carries the
    // breaker's `Retry-After` (seconds, `> 0`) so clients back off
    // instead of retrying at request cadence. This refusal is
    // generated before any upstream call, so it cannot clobber (or
    // be clobbered by) upstream error forwarding (e.g. a `429`
    // from the `Engine`, which still forwards verbatim).
    if let GatewayError::CrashLooping {
        slot_id,
        retry_after_secs,
    } = error
    {
        let mut response = openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!(
                "slot {slot_id} unavailable: crash-looping after repeated load failures; \
                 retry after {retry_after_secs}s"
            ),
            "server_error",
            "slot_crash_looping",
        );
        response.headers_mut().insert(
            header::RETRY_AFTER,
            crash_loop_retry_after_header(*retry_after_secs),
        );
        return response;
    }
    if let GatewayError::SlotNotReady { slot_id } = error {
        // S-04: structured not-ready refusal from the single
        // scheduler predicate — same `503` backend envelope with
        // a distinguishable code so clients can tell "still
        // warming, retry shortly" from a hard backend failure.
        return openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!("slot {slot_id} is not ready for dispatch (still warming)"),
            "server_error",
            "slot_not_ready",
        );
    }
    if let GatewayError::AssignmentQuarantined { name, reason } = error {
        // S-63: naming a quarantined persisted Assignment is a
        // structured refusal carrying its quarantine reason.
        let message = redact_log_line(&format!("assignment {name} is quarantined: {reason}"));
        return openai_error(
            StatusCode::CONFLICT,
            &message,
            "invalid_request_error",
            "assignment_quarantined",
        );
    }
    // S-11: only the message WE synthesize from backend/upstream
    // error text is scanned; the client envelope shape is unchanged.
    let message = redact_log_line(&format!("backend unavailable: {error}"));
    openai_error(
        StatusCode::SERVICE_UNAVAILABLE,
        &message,
        "server_error",
        "backend_unavailable",
    )
}

/// Stable admission rejection response (MB-05): 429 `queue_full` /
/// `client_queue_full`, 503 `admission_timeout` (S-30 legacy), or
/// 408 `deadline_exceeded`. `Retry-After: 1` only on retryable
/// reasons. Generated pre-engine so it never clobbers verbatim
/// upstream errors.
pub(crate) fn admission_rejection_response(
    reason: AdmissionRejection,
    slot_id: &str,
    anthropic: bool,
) -> Response {
    let message = reason.message(slot_id);
    let mut response = if anthropic {
        let kind = match reason {
            AdmissionRejection::QueueFull | AdmissionRejection::ClientQueueFull => {
                "rate_limit_error"
            }
            AdmissionRejection::DeadlineExceeded => "invalid_request_error",
            AdmissionRejection::AdmissionTimeout => "overloaded_error",
        };
        anthropic::anthropic_error(reason.http_status(), kind, &message)
    } else {
        let kind = match reason {
            AdmissionRejection::QueueFull | AdmissionRejection::ClientQueueFull => {
                "rate_limit_error"
            }
            AdmissionRejection::DeadlineExceeded => "invalid_request_error",
            AdmissionRejection::AdmissionTimeout => "server_error",
        };
        openai_error(reason.http_status(), &message, kind, reason.code())
    };
    if let Some(retry_after) = reason.retry_after() {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static(retry_after));
    }
    response
}

/// Sticky `device_lost` refusal: 503, no `Retry-After` (the Slot
/// requires a restart/reload, retrying immediately cannot help).
pub(crate) fn device_lost_response(slot_id: &str, anthropic: bool) -> Response {
    let message = format!("slot {slot_id} GPU context lost (device_lost); restart required");
    if anthropic {
        anthropic::anthropic_error(StatusCode::SERVICE_UNAVAILABLE, "api_error", &message)
    } else {
        openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            &message,
            "server_error",
            "device_lost",
        )
    }
}

/// No-progress stall watchdog gate: 503 `slot_unresponsive` with
/// `Retry-After: 1` so clients back off instead of piling onto a
/// slot whose active work has made no progress.
pub(crate) fn slot_unresponsive_response(slot_id: &str, anthropic: bool) -> Response {
    let message = format!(
        "slot {slot_id} is unresponsive: active requests made no progress within the stall watchdog window"
    );
    let mut response = if anthropic {
        anthropic::anthropic_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "overloaded_error",
            &message,
        )
    } else {
        openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            &message,
            "server_error",
            "slot_unresponsive",
        )
    };
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

/// Marks a Slot sticky `device_lost` when an upstream `503` body
/// reports a lost GPU context. Shared by every inference proxy
/// (`OpenAI`, native Anthropic, translated Anthropic).
pub(crate) fn note_upstream_503_liveness(
    state: &GatewayState,
    slot_id: &str,
    bytes: &[u8],
) -> bool {
    if liveness::body_indicates_device_lost(bytes) && state.liveness.mark_device_lost(slot_id) {
        warn!(
            slot_id = %slot_id,
            "upstream reported device_lost; marking slot sticky device_lost"
        );
        true
    } else {
        false
    }
}

/// Buffers an upstream `503` body verbatim, records sticky
/// `device_lost` liveness state, and returns the original status
/// and content type.
pub(crate) async fn upstream_503_response(
    state: &GatewayState,
    slot_id: &str,
    response: reqwest::Response,
    content_type: HeaderValue,
    is_sse: bool,
) -> Result<Response, GatewayError> {
    let bytes = response.bytes().await.map_err(GatewayError::Upstream)?;
    let _ = note_upstream_503_liveness(state, slot_id, &bytes);
    let mut builder = Response::builder().status(StatusCode::SERVICE_UNAVAILABLE);
    if let Some(map) = builder.headers_mut() {
        map.insert(header::CONTENT_TYPE, content_type);
        if is_sse {
            map.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        }
    }
    builder
        .body(Body::from(bytes))
        .map_err(|_| GatewayError::InvalidConfig("invalid upstream response".to_string()))
}

/// Ceiling for proxied inference request bodies (CWE-502 bounded parse).
const MAX_PROXY_BODY_BYTES: usize = 32 * 1024 * 1024;

fn invalid_request_body(error: &dyn std::fmt::Display) -> Response {
    openai_error(
        StatusCode::BAD_REQUEST,
        &format!("invalid request body: {error}"),
        "invalid_request_error",
        "invalid_request",
    )
}

fn read_proxy_body(
    body: Result<axum::body::Bytes, BytesRejection>,
) -> Result<axum::body::Bytes, Response> {
    match body {
        Ok(bytes) => Ok(bytes),
        Err(rejection) => {
            let status = rejection.status();
            if status == StatusCode::PAYLOAD_TOO_LARGE {
                Err(openai_error(
                    status,
                    "request body exceeds 32 MiB limit",
                    "invalid_request_error",
                    "request_too_large",
                ))
            } else {
                Err(openai_error(
                    StatusCode::BAD_REQUEST,
                    "invalid request body",
                    "invalid_request_error",
                    "invalid_request",
                ))
            }
        }
    }
}

struct ParsedProxyRequest {
    model: String,
    stream: bool,
    parsed_body: Option<Value>,
}

fn parse_multipart_request(
    headers: &HeaderMap,
    raw: &axum::body::Bytes,
) -> Result<ParsedProxyRequest, Response> {
    if raw.len() > MAX_PROXY_BODY_BYTES {
        return Err(openai_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body exceeds 32 MiB limit",
            "invalid_request_error",
            "request_too_large",
        ));
    }
    let meta = multipart::parse_multipart_meta(headers, raw).map_err(|error| {
        openai_error(
            StatusCode::BAD_REQUEST,
            &format!("invalid multipart request: {error}"),
            "invalid_request_error",
            "invalid_request",
        )
    })?;
    Ok(ParsedProxyRequest {
        model: meta.model,
        stream: meta.stream,
        parsed_body: None,
    })
}

fn is_multipart_content_type(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("multipart/form-data")
        })
}

fn parse_proxy_request(
    path: &str,
    headers: &HeaderMap,
    raw: &axum::body::Bytes,
) -> Result<ParsedProxyRequest, Response> {
    match path {
        "/v1/audio/transcriptions" | "/v1/audio/translations" => {
            parse_multipart_request(headers, raw)
        }
        "/v1/images/edits" if is_multipart_content_type(headers) => {
            parse_multipart_request(headers, raw)
        }
        _ => {
            let (model, stream, parsed_body) = parse_proxy_body(raw)?;
            Ok(ParsedProxyRequest {
                model,
                stream,
                parsed_body: Some(parsed_body),
            })
        }
    }
}

/// Extracts `model`/`stream` from a raw JSON request body WITHOUT
/// re-serializing it: the bytes forwarded upstream are the client's
/// exact bytes (key order, number precision, duplicates intact).
///
/// The parse is explicitly bounded before deserializing untrusted
/// request bytes: the body must fit `MAX_PROXY_BODY_BYTES` and is
/// read through `serde_json::Deserializer` (default recursion limit,
/// trailing-data check), mirroring `serde_json::from_slice` semantics.
fn parse_proxy_body(raw: &axum::body::Bytes) -> Result<(String, bool, Value), Response> {
    if raw.len() > MAX_PROXY_BODY_BYTES {
        return Err(invalid_request_body(&"request body exceeds 32 MiB limit"));
    }
    let mut deserializer = serde_json::Deserializer::from_slice(raw);
    let value = Value::deserialize(&mut deserializer)
        .and_then(|value| {
            deserializer.end()?;
            Ok(value)
        })
        .map_err(|error| invalid_request_body(&error))?;
    let model = value.get("model").and_then(Value::as_str).ok_or_else(|| {
        openai_error(
            StatusCode::BAD_REQUEST,
            "request body model must be a non-empty string",
            "invalid_request_error",
            "invalid_request",
        )
    })?;
    if model.trim().is_empty() {
        return Err(openai_error(
            StatusCode::BAD_REQUEST,
            "request body model must be a non-empty string",
            "invalid_request_error",
            "invalid_request",
        ));
    }
    let stream = value
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok((model.to_string(), stream, value))
}

fn preflight_failure_response(failure: &preflight::PreflightFailure) -> Response {
    let kind = match failure.code.status() {
        StatusCode::BAD_REQUEST
        | StatusCode::NOT_FOUND
        | StatusCode::CONFLICT
        | StatusCode::UNPROCESSABLE_ENTITY => "invalid_request_error",
        _ => "server_error",
    };
    openai_error_with_param(
        failure.code.status(),
        &failure.message,
        kind,
        failure.code.as_str(),
        failure.param,
    )
}

fn validate_upstream_base(base_url: &str) -> Result<reqwest::Url, GatewayError> {
    let url = reqwest::Url::parse(base_url)
        .map_err(|error| GatewayError::InvalidConfig(error.to_string()))?;
    let loopback = url
        .host_str()
        .is_some_and(|host| host == "127.0.0.1" || host == "[::1]" || host == "::1");
    let allowed = (url.scheme() == "https" && url.host_str().is_some_and(|host| !host.is_empty()))
        || (url.scheme() == "http" && loopback);
    if !allowed {
        return Err(GatewayError::InvalidConfig(format!(
            "upstream base URL must be https or loopback http: {base_url}"
        )));
    }
    Ok(url)
}

mod client_identity {
    use crate::admission::ANONYMOUS_CLIENT;
    use crate::authz::{ActorInfo, PresentedTier};

    pub(crate) fn for_actor(actor: Option<&ActorInfo>) -> String {
        let Some(actor) = actor else {
            return ANONYMOUS_CLIENT.to_string();
        };
        match actor.tier {
            PresentedTier::Loopback => "loopback".to_string(),
            PresentedTier::UiToken => "ui_token".to_string(),
            PresentedTier::Unauthenticated => "unauthenticated".to_string(),
            PresentedTier::ApiKey | PresentedTier::ApiKeyAdmin => actor
                .key_id
                .clone()
                .or_else(|| actor.fingerprint.as_ref().map(|fp| format!("key:{fp}")))
                .unwrap_or_else(|| "api_key".to_string()),
        }
    }
}

fn admission_client(actor: Option<&ActorInfo>) -> String {
    client_identity::for_actor(actor)
}

async fn proxy_route_body(
    state: GatewayState,
    actor: Option<Extension<ActorInfo>>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, BytesRejection>,
    path: &str,
) -> Response {
    let body = match read_proxy_body(body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    proxy_with_model(
        &state,
        &headers,
        body,
        path,
        actor.as_ref().map(|Extension(actor)| actor),
    )
    .await
}

async fn proxy_completion(
    State(state): State<GatewayState>,
    actor: Option<Extension<ActorInfo>>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, BytesRejection>,
) -> Response {
    proxy_route_body(state, actor, headers, body, "/v1/chat/completions").await
}

async fn proxy_responses(
    State(state): State<GatewayState>,
    actor: Option<Extension<ActorInfo>>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, BytesRejection>,
) -> Response {
    proxy_route_body(state, actor, headers, body, "/v1/responses").await
}

async fn proxy_embeddings(
    State(state): State<GatewayState>,
    actor: Option<Extension<ActorInfo>>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, BytesRejection>,
) -> Response {
    proxy_route_body(state, actor, headers, body, "/v1/embeddings").await
}

async fn proxy_rerank(
    State(state): State<GatewayState>,
    actor: Option<Extension<ActorInfo>>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, BytesRejection>,
) -> Response {
    proxy_route_body(state, actor, headers, body, "/v1/rerank").await
}

async fn proxy_rerank_v2(
    State(state): State<GatewayState>,
    actor: Option<Extension<ActorInfo>>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, BytesRejection>,
) -> Response {
    proxy_route_body(state, actor, headers, body, "/v2/rerank").await
}

async fn proxy_audio_speech(
    State(state): State<GatewayState>,
    actor: Option<Extension<ActorInfo>>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, BytesRejection>,
) -> Response {
    proxy_route_body(state, actor, headers, body, "/v1/audio/speech").await
}

async fn proxy_audio_transcriptions(
    State(state): State<GatewayState>,
    actor: Option<Extension<ActorInfo>>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, BytesRejection>,
) -> Response {
    proxy_route_body(state, actor, headers, body, "/v1/audio/transcriptions").await
}

async fn proxy_audio_translations(
    State(state): State<GatewayState>,
    actor: Option<Extension<ActorInfo>>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, BytesRejection>,
) -> Response {
    proxy_route_body(state, actor, headers, body, "/v1/audio/translations").await
}

async fn proxy_images_generations(
    State(state): State<GatewayState>,
    actor: Option<Extension<ActorInfo>>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, BytesRejection>,
) -> Response {
    proxy_route_body(state, actor, headers, body, "/v1/images/generations").await
}

async fn proxy_images_edits(
    State(state): State<GatewayState>,
    actor: Option<Extension<ActorInfo>>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, BytesRejection>,
) -> Response {
    proxy_route_body(state, actor, headers, body, "/v1/images/edits").await
}

async fn proxy_systemone(
    State(state): State<GatewayState>,
    actor: Option<Extension<ActorInfo>>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, BytesRejection>,
) -> Response {
    proxy_route_body(state, actor, headers, body, "/v1/systemone").await
}

async fn proxy_classify(
    State(state): State<GatewayState>,
    actor: Option<Extension<ActorInfo>>,
    headers: HeaderMap,
    body: Result<axum::body::Bytes, BytesRejection>,
) -> Response {
    proxy_route_body(state, actor, headers, body, "/v1/classify").await
}

/// Request-scoped eviction protection: marks the target Slot in-use
/// on creation and releases exactly once when dropped (response body
/// completion, error, or cancellation detaches the stream). The
/// release fires an async unmark via a spawned task since `Drop`
/// cannot await.
pub(crate) struct SlotGuard {
    backend: Arc<dyn SlotBackend>,
    /// Immutable Slot identity captured when the mark was recorded.
    /// Release uses this identity directly, so a Route alias rewritten
    /// mid-request (e.g. lineup converge changing `r -> A` to `r -> B`)
    /// can never decrement a different Slot's mark.
    slot_identity: Option<String>,
    /// Whether a mark was actually recorded. Release must only unmark
    /// marks this guard recorded — an unrecorded release would
    /// decrement a LATER request's mark on the same Slot and make it
    /// evictable mid-flight.
    marked: bool,
    released: bool,
}

impl SlotGuard {
    pub(crate) async fn acquire(backend: Arc<dyn SlotBackend>, alias: &str) -> Self {
        backend.touch(alias).await;
        let slot_identity = backend.mark_in_use_slot(alias).await;
        let marked = slot_identity.is_some();
        Self {
            backend,
            slot_identity,
            marked,
            released: false,
        }
    }

    fn release(&mut self) {
        if self.released || !self.marked {
            self.released = true;
            return;
        }
        self.released = true;
        let backend = Arc::clone(&self.backend);
        let Some(slot_id) = self.slot_identity.take() else {
            return;
        };
        tokio::spawn(async move {
            backend.unmark_in_use_slot(&slot_id).await;
        });
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Stream wrapper holding the dispatch guards (slot mark +
/// admission permit) plus the outcome/usage recorder for the
/// response-body lifetime (W2-04): when the body stream
/// terminates — last item yielded or dropped mid-flight — a
/// detached task runs `finish_async` exactly once. Drop-only
/// recording would lose the usage row whenever a client
/// disconnects cleanly.
struct GuardedStream {
    inner: stream::ByteStream,
    outcome: OutcomeRecorder,
    guard: SlotGuard,
    permit: AdmissionPermit,
    progress: ProgressGuard,
    finished: bool,
}

impl futures_util::Stream for GuardedStream {
    type Item = stream::ByteStreamItem;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let result = self.inner.as_mut().poll_next(cx);
        match &result {
            std::task::Poll::Ready(Some(item)) => {
                if item
                    .as_ref()
                    .is_ok_and(|bytes| bytes.as_ref() != b": ping\n\n")
                {
                    self.progress.note_progress();
                }
                self.outcome.note_item(item);
            }
            std::task::Poll::Ready(None) => {
                if !self.finished {
                    self.finished = true;
                    let mut outcome = self.outcome.take_for_finish();
                    outcome.finish_async(true);
                }
            }
            std::task::Poll::Pending => {}
        }
        result
    }
}

impl Drop for GuardedStream {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            let _ = &self.guard;
            let _ = &self.permit;
            let _ = &self.progress;
            let mut outcome = self.outcome.take_for_finish();
            outcome.finish_async(false);
        }
    }
}

/// Wraps a response body so `guard` lives until the body finishes
/// (completion/error/cancel), for handlers built outside lib.rs.
pub(crate) fn attach_guard_to_response(
    response: &mut Response,
    guard: SlotGuard,
    admission_permit: AdmissionPermit,
    progress: ProgressGuard,
    mut outcome: OutcomeRecorder,
) {
    let placeholder = Response::builder()
        .status(StatusCode::OK)
        .body(Body::empty())
        .expect("static placeholder response");
    let (parts, body) = std::mem::replace(response, placeholder).into_parts();
    if let Some(capture) = &mut outcome.usage {
        capture.http_status = Some(i64::from(parts.status.as_u16()));
    }
    let mapped = body.into_data_stream().map(
        |item| -> Result<axum::body::Bytes, Box<dyn std::error::Error + Send + Sync>> {
            item.map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { Box::new(error) })
        },
    );
    let is_sse = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/event-stream"));
    let inner: stream::ByteStream = if is_sse {
        if let Some(capture) = &outcome.usage {
            let state = capture.state.clone();
            let slot_id = capture.ctx.slot_id.clone().unwrap_or_default();
            let stream = output_budget_stream(
                mapped,
                state.stream_max_output_bytes,
                Some(Arc::clone(&state.metrics)),
                &slot_id,
            );
            sse_heartbeat_stream(
                stream,
                state.sse_heartbeat_interval,
                Some(Arc::clone(&state.metrics)),
            )
        } else {
            Box::pin(mapped)
        }
    } else {
        Box::pin(mapped)
    };
    let stream = GuardedStream {
        inner,
        outcome,
        guard,
        permit: admission_permit,
        progress,
        finished: false,
    };
    *response = Response::from_parts(parts, Body::from_stream(stream));
}

#[allow(clippy::too_many_lines)]
pub(crate) async fn proxy_with_model(
    state: &GatewayState,
    headers: &HeaderMap,
    body: axum::body::Bytes,
    path: &str,
    actor: Option<&ActorInfo>,
) -> Response {
    let dispatch_started = Instant::now();
    let parsed_request = match parse_proxy_request(path, headers, &body) {
        Ok(parsed) => parsed,
        Err(response) => return response,
    };
    let model = parsed_request.model;
    let stream = parsed_request.stream;
    let parsed_is_json = parsed_request.parsed_body.is_some();
    let parsed_body = parsed_request.parsed_body.unwrap_or(Value::Null);
    if !state.resolve_model(&model) {
        // S-34: requests rejected here never reach the worker, so
        // log their decision at this boundary (exactly one line
        // per inference request, ADR-0006).
        log_route_decision(&model, None, None, "unresolved: unknown model");
        return model_not_found(&model);
    }
    if let Some(required) = endpoint_required_task(path)
        && let Some(actual) = state.incompatible_model_task(&model, required).await
    {
        return endpoint_task_mismatch_response(path, &model, required, actual);
    }
    let decision_spec = match path {
        "/v1/systemone" => {
            match decision::validate_request(decision::DecisionRoute::SystemOne, &parsed_body) {
                Ok(spec) => Some(spec),
                Err(failure) => return preflight_failure_response(&failure),
            }
        }
        "/v1/classify" => {
            match decision::validate_request(decision::DecisionRoute::Classify, &parsed_body) {
                Ok(spec) => Some(spec),
                Err(failure) => return preflight_failure_response(&failure),
            }
        }
        _ => None,
    };
    let identifiers = state.model_identifiers(&model).await;
    let capability =
        strixd_core::reasoning::capability_for_identifiers(identifiers.iter().map(String::as_str));
    let mut forwarded_body = body.clone();
    let mut reasoning_applied: Option<strixd_core::reasoning::ReasoningApplied> = None;
    if state.preflight_enabled() {
        let result = match path {
            "/v1/chat/completions" => preflight::validate_chat_request(&parsed_body, &capability),
            "/v1/responses" => preflight::validate_responses_request(&parsed_body, &capability),
            "/v1/embeddings" => preflight::validate_embeddings_request(&parsed_body).map(|()| None),
            "/v1/rerank" | "/v2/rerank" => {
                preflight::validate_rerank_request(&parsed_body).map(|()| None)
            }
            "/v1/audio/speech" => preflight::validate_tts_request(&parsed_body).map(|()| None),
            "/v1/images/generations" | "/v1/images/edits" if parsed_is_json => {
                preflight::validate_image_generation_request(&parsed_body).map(|()| None)
            }
            _ => Ok(None),
        };
        match result {
            Ok(applied) => reasoning_applied = applied,
            Err(failure) => return preflight_failure_response(&failure),
        }
    } else if matches!(path, "/v1/chat/completions" | "/v1/responses")
        && preflight::mapped_capability(&capability)
    {
        // Capability-gated fail-fast for mapped model families; the
        // request bytes still pass through unchanged (no mutation).
        let parsed_reasoning = if path == "/v1/chat/completions" {
            strixd_core::reasoning::parse_chat_reasoning(&parsed_body)
        } else {
            strixd_core::reasoning::parse_responses_reasoning(&parsed_body)
        };
        match parsed_reasoning
            .map_err(|error| error.to_string())
            .and_then(|mut options| {
                strixd_core::reasoning::resolve_effective_reasoning(
                    &capability,
                    &mut options,
                    &strixd_core::reasoning::ReasoningOptions::default(),
                )
                .map_err(|error| error.to_string())
            }) {
            Ok(applied) => reasoning_applied = Some(applied),
            Err(message) => {
                return openai_error_with_param(
                    StatusCode::BAD_REQUEST,
                    &message,
                    "invalid_request_error",
                    preflight::ErrorCode::InvalidReasoning.as_str(),
                    None,
                );
            }
        }
    }
    if path == "/v1/chat/completions"
        && (state.loop_guard_enabled() || state.sampling_presets_enabled())
    {
        let mut mutated = parsed_body.clone();
        let mut changed = false;
        if state.loop_guard_enabled() {
            let report = loop_guard::wash_chat_body(&mut mutated);
            changed |= report.changed;
        }
        if state.sampling_presets_enabled() {
            let preset = strixd_core::sampling::preset_for_identifiers(
                identifiers.iter().map(String::as_str),
            );
            if preset != strixd_core::sampling::TextModelPreset::Unspecified {
                let thinking = reasoning_applied
                    .as_ref()
                    .map(|applied| applied.enabled)
                    .or_else(|| {
                        strixd_core::reasoning::parse_chat_reasoning(&parsed_body)
                            .ok()
                            .and_then(|options| options.enabled)
                    });
                let (configured, overrides) = preflight::extract_request_sampling(&parsed_body);
                let resolved = strixd_core::sampling::resolve_text_sampling(
                    preset,
                    thinking,
                    &configured,
                    &overrides,
                );
                changed |= strixd_core::sampling::inject_resolved_sampling(&mut mutated, &resolved);
            }
        }
        if changed && let Ok(bytes) = serde_json::to_vec(&mutated) {
            forwarded_body = axum::body::Bytes::from(bytes);
        }
    }
    let selected = match state.ensure_target_for_model(&model).await {
        Ok(selected) => selected,
        Err(error) => return backend_unavailable(&error),
    };
    let target = selected.target;
    let selected_assignment = selected.assignment_name;
    // Issue #284: engines without native `/v1/responses` get a
    // Responses -> Chat Completions request translator; native
    // engines (`gufo`) keep byte-exact passthrough.
    let translate_responses =
        path == "/v1/responses" && !strixd_runtime::supports_native_responses(target.engine);
    let upstream_path = if translate_responses {
        "/v1/chat/completions"
    } else {
        path
    };
    let forwarded_body = if translate_responses {
        let mut translated = responses::responses_request_to_chat(&parsed_body);
        if let Some(applied) = &reasoning_applied {
            responses::apply_resolved_reasoning_to_chat_request(
                &parsed_body,
                &mut translated,
                &capability,
                applied,
            );
        }
        if state.loop_guard_enabled() {
            let _ = loop_guard::wash_chat_body(&mut translated);
        }
        match serde_json::to_vec(&translated) {
            Ok(bytes) => axum::body::Bytes::from(bytes),
            Err(_) => {
                return openai_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "failed to encode translated upstream request",
                    "server_error",
                    "translation_failed",
                );
            }
        }
    } else {
        forwarded_body
    };
    // MB-05 liveness gate: sticky device_lost refuses without
    // Retry-After; a wedged slot (active work, no progress) sheds
    // pre-engine with slot_unresponsive + Retry-After.
    if state.liveness.is_device_lost(&target.slot_id) {
        return device_lost_response(&target.slot_id, false);
    }
    if state.liveness.is_wedged(&target.slot_id) {
        return slot_unresponsive_response(&target.slot_id, false);
    }
    // S-30/MB-05: per-Slot fair bounded admission after load,
    // before dispatch. The eviction-protection mark is taken
    // BEFORE the wait so a queued request's Slot cannot be
    // evicted mid-wait; the guard drops on shed return.
    let mut guard = SlotGuard::acquire(Arc::clone(&state.backend), &selected_assignment).await;
    let client = admission_client(actor);
    let deadline = state.request_deadline(headers, dispatch_started);
    let admitted_at = Instant::now();
    let admission_permit = match state.acquire_admission(&target, &client, deadline).await {
        AdmissionOutcome::Granted(permit) => permit,
        AdmissionOutcome::Rejected(reason) => {
            return admission_rejection_response(reason, &target.slot_id, false);
        }
    };
    if !guard.marked {
        // The pre-wait mark failed (slot raced away): retry
        // once now that admission is held; still unmarked means
        // the target is stale — shed instead of dispatching to
        // an unprotected, possibly stopped endpoint.
        guard = SlotGuard::acquire(Arc::clone(&state.backend), &selected_assignment).await;
        if !guard.marked {
            return admission_rejection_response(
                AdmissionRejection::AdmissionTimeout,
                &target.slot_id,
                false,
            );
        }
    }
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return admission_rejection_response(
            AdmissionRejection::DeadlineExceeded,
            &target.slot_id,
            false,
        );
    }
    let admission_ms = dispatch_started
        .elapsed()
        .saturating_sub(admitted_at.elapsed())
        .as_secs_f64()
        * 1000.0;
    let endpoint = match path {
        "/v1/responses" => usage::Endpoint::Responses,
        "/v1/embeddings" => usage::Endpoint::Embeddings,
        "/v1/rerank" | "/v2/rerank" => usage::Endpoint::Rerank,
        "/v1/audio/speech" => usage::Endpoint::AudioSpeech,
        "/v1/audio/transcriptions" => usage::Endpoint::AudioTranscriptions,
        "/v1/audio/translations" => usage::Endpoint::AudioTranslations,
        "/v1/images/generations" => usage::Endpoint::ImageGenerations,
        "/v1/images/edits" => usage::Endpoint::ImageEdits,
        "/v1/systemone" => usage::Endpoint::SystemOne,
        "/v1/classify" => usage::Endpoint::Classify,
        _ => usage::Endpoint::ChatCompletions,
    };
    let usage_ctx = usage::UsageContext::resolve(
        state,
        &target,
        &model,
        Some(&selected_assignment),
        endpoint,
        stream,
    )
    .await;
    let request_id = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut recorder = OutcomeRecorder::new(
        Arc::clone(&state.backend),
        selected_assignment,
        dispatch_started,
        Arc::clone(&state.metrics),
    );
    recorder.usage = Some(UsageCapture {
        state: state.clone(),
        ctx: usage_ctx,
        request_id,
        http_status: None,
        stream,
        tap: if translate_responses {
            usage::UsageTap::translated_tap()
        } else {
            usage::UsageTap::default()
        },
        saw_item: false,
        original_cell: Arc::new(std::sync::Mutex::new(usage::ExtractedUsage::default())),
    });
    let progress = state.liveness.begin(&target.slot_id);
    let mut response = proxy_to_upstream_guarded(
        state,
        &target,
        UpstreamCall {
            path: upstream_path,
            body: forwarded_body,
            stream,
            headers,
            responses_fallback_model: translate_responses.then_some(model.as_str()),
        },
        DispatchGuards {
            slot_guard: guard,
            admission_permit,
            progress,
            outcome: recorder,
            decision: decision_spec,
        },
    )
    .await;
    let upstream_ms = admitted_at.elapsed().as_secs_f64() * 1000.0;
    observability::set_server_timing(
        &mut response,
        &[("admission", admission_ms), ("upstream", upstream_ms)],
    );
    if let Some(applied) = reasoning_applied {
        preflight::attach_reasoning_header(&mut response, &applied);
    }
    response
}

/// Proxy variant that holds `guard` inside the streaming body: the
/// guard drops (releasing the mark) only when the stream completes,
/// errors, or is cancelled — never at header time. Non-streaming
/// bodies complete inside `proxy_to_upstream` before returning, so
/// their guard drops with the response future.
/// Response-lifetime holds for one dispatch: the eviction-protection
/// slot mark plus the S-30 admission permit, both released when
/// the response body finishes/errors/cancels.
struct DispatchGuards {
    slot_guard: SlotGuard,
    admission_permit: AdmissionPermit,
    progress: ProgressGuard,
    /// S-37 outcome recorder: backend + original model name +
    /// request start. Dropping (stream end/error/cancel) records
    /// the outcome exactly once via `finished` take-semantics.
    outcome: OutcomeRecorder,
    /// `strixd.decision.v1` response contract for Decision routes;
    /// validated on successful buffered JSON before returning.
    decision: Option<decision::DecisionSpec>,
}

struct OutcomeRecorder {
    backend: Arc<dyn SlotBackend>,
    model: String,
    started: Instant,
    first_content_at: Option<Instant>,
    saw_error: bool,
    done: bool,
    metrics: Arc<GatewayMetrics>,
    /// W2-04 usage-ledger capture: attribution context, the SSE
    /// usage tap, and the upstream HTTP status. Set at dispatch;
    /// `None` keeps the recorder S-37-only (unit tests, early
    /// returns before `ensure_loaded`).
    usage: Option<UsageCapture>,
}

struct UsageCapture {
    state: GatewayState,
    ctx: usage::UsageContext,
    request_id: Option<String>,
    http_status: Option<i64>,
    stream: bool,
    tap: usage::UsageTap,
    saw_item: bool,
    /// Pre-translation upstream counts cell (review fix): the
    /// Anthropic translated path writes the original `OpenAI`
    /// figures here (non-stream at translation time, streamed at
    /// translator finish); `finish_async` folds them into the
    /// tap so zero-fills never read as reported usage.
    original_cell: Arc<std::sync::Mutex<usage::ExtractedUsage>>,
}

impl OutcomeRecorder {
    fn new(
        backend: Arc<dyn SlotBackend>,
        model: String,
        started: Instant,
        metrics: Arc<GatewayMetrics>,
    ) -> Self {
        Self {
            backend,
            model,
            started,
            first_content_at: None,
            saw_error: false,
            done: false,
            metrics,
            usage: None,
        }
    }

    fn note_item<E>(&mut self, item: &Result<axum::body::Bytes, E>) {
        match item {
            Ok(chunk) => {
                if self.first_content_at.is_none() && !chunk.is_empty() {
                    // Cheap content sniff mirroring the CLI bench
                    // definition (first chunk carrying delta content
                    // is approximated by first non-empty chunk here;
                    // exact SSE parsing stays in the CLI).
                    self.first_content_at = Some(Instant::now());
                }
                if let Some(capture) = &mut self.usage {
                    capture.saw_item = true;
                    if capture.stream {
                        capture.tap.note_chunk(chunk);
                    } else if capture.ctx.endpoint == usage::Endpoint::Messages {
                        // Anthropic non-stream bodies stream through
                        // the guard wrapper as whole documents:
                        // parse the chunk directly.
                        let value = serde_json::from_slice::<serde_json::Value>(chunk)
                            .unwrap_or(serde_json::Value::Null);
                        let extracted = usage::extract_anthropic_usage(&value);
                        if extracted.has_any() {
                            capture.tap.merge_anthropic(extracted);
                        }
                    }
                }
            }
            Err(_) => self.saw_error = true,
        }
    }

    fn note_nonstream_body(&mut self, bytes: &[u8]) {
        // TTFT parity with the streamed path (review): observing
        // the nonempty buffered body is the first content.
        if self.first_content_at.is_none() && !bytes.is_empty() {
            self.first_content_at = Some(Instant::now());
        }
        if let Some(capture) = &mut self.usage {
            capture.saw_item = true;
            if !bytes.is_empty() {
                let value = serde_json::from_slice::<serde_json::Value>(bytes)
                    .unwrap_or(serde_json::Value::Null);
                if capture.ctx.endpoint == usage::Endpoint::Messages {
                    let extracted = usage::extract_anthropic_usage(&value);
                    if extracted.has_any() {
                        capture.tap.merge_anthropic(extracted);
                    }
                } else if capture.ctx.endpoint == usage::Endpoint::Responses {
                    // Responses API naming is Anthropic-shaped
                    // (`input_tokens`/`output_tokens`).
                    let extracted = usage::extract_anthropic_usage(&value);
                    if extracted.has_any() && !capture.tap.anthropic {
                        capture.tap.merge_openai(extracted);
                    }
                } else {
                    let extracted = usage::extract_openai_usage(&value);
                    if extracted.has_any() && !capture.tap.anthropic {
                        capture.tap.merge_openai(extracted);
                    }
                }
            }
        }
    }

    /// Takes this recorder for the detached finish task, leaving
    /// a spent shell behind (the stream's `Drop` must never
    /// double-record; the shell starts `done` so its own Drop is
    /// a no-op — review fix for the double-counter bug).
    fn take_for_finish(&mut self) -> Self {
        let mut shell = Self::new(
            Arc::clone(&self.backend),
            self.model.clone(),
            self.started,
            Arc::clone(&self.metrics),
        );
        shell.done = true;
        std::mem::replace(self, shell)
    }

    fn finish(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let ttft_ms = self
            .first_content_at
            .map(|at| at.duration_since(self.started).as_secs_f64() * 1000.0);
        self.backend
            .record_request_outcome(&self.model, !self.saw_error, ttft_ms);
    }

    /// Why a dispatch ended (review fix): completion vs
    /// cancellation is carried explicitly by the EOF/Drop paths
    /// instead of being inferred from `saw_item` — a client
    /// disconnect after one chunk is `Cancelled`, and a first-item
    /// transport error is `Error` even with zero items seen.
    fn finish_async(&mut self, completed: bool) {
        if self.done {
            return;
        }
        self.finish();
        let Some(mut capture) = self.usage.take() else {
            return;
        };
        let saw_error = self.saw_error || capture.tap.saw_error_event;
        let outcome = if saw_error {
            // Documented taxonomy only (review fix): application
            // SSE errors are upstream errors, not "stream_error".
            usage::UsageOutcome::Error("upstream_error")
        } else if !completed {
            usage::UsageOutcome::Cancelled
        } else {
            match capture.http_status {
                Some(status)
                    if usage::UsageOutcome::from_http_status(status)
                        == usage::UsageOutcome::Error("upstream_error") =>
                {
                    usage::UsageOutcome::Error("upstream_error")
                }
                _ => usage::UsageOutcome::Ok,
            }
        };
        self.metrics
            .requests_total
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match &outcome {
            usage::UsageOutcome::Ok => {
                self.metrics
                    .requests_ok
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            usage::UsageOutcome::Cancelled => {
                self.metrics
                    .requests_cancelled
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            usage::UsageOutcome::Error(_) => {
                self.metrics
                    .requests_failed
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let ttft_ms = self
            .first_content_at
            .map(|at| at.duration_since(self.started).as_secs_f64() * 1000.0);
        // Fold pre-translation originals (review fix) before
        // deriving the ledger counts.
        let original = capture
            .original_cell
            .lock()
            .map(|guard| *guard)
            .unwrap_or_default();
        capture.tap.merge_original(original);
        let finish = usage::UsageFinish {
            request_id: capture.request_id,
            http_status: capture.http_status,
            outcome,
            extracted: capture.tap.effective(),
            started: self.started,
            ttft_ms,
        };
        let state = capture.state;
        let ctx = capture.ctx;
        tokio::spawn(async move {
            usage::record_usage(&state, &ctx, finish).await;
        });
    }
}

impl Drop for OutcomeRecorder {
    fn drop(&mut self) {
        // Cancellation-safe finalization (review): a dispatch
        // future dropped before the stream hooks run still
        // persists its ledger row — detached, so Drop never
        // blocks. `done` guards exactly-once (take_for_finish
        // shells and finished recorders no-op here).
        if !self.done && self.usage.is_some() {
            self.finish_async(false);
        } else {
            self.finish();
        }
    }
}

struct UpstreamCall<'a> {
    path: &'a str,
    body: axum::body::Bytes,
    stream: bool,
    headers: &'a HeaderMap,
    /// Original model name when the upstream call is a translated
    /// `/v1/responses` request (`#284`); `None` for passthrough.
    responses_fallback_model: Option<&'a str>,
}

async fn proxy_to_upstream_guarded(
    state: &GatewayState,
    target: &UpstreamTarget,
    call: UpstreamCall<'_>,
    guards: DispatchGuards,
) -> Response {
    let UpstreamCall {
        path,
        body,
        stream,
        headers,
        responses_fallback_model,
    } = call;
    let response = proxy_to_upstream(state, target, path, body, stream, headers).await;
    let (parts, body) = response.into_parts();
    let mut guards = guards;
    let decision_spec = guards.decision.take();
    if let Some(capture) = &mut guards.outcome.usage {
        capture.http_status = Some(i64::from(parts.status.as_u16()));
    }
    if !stream {
        return finish_nonstream_guarded(
            parts,
            body,
            decision_spec,
            responses_fallback_model,
            guards.outcome,
        )
        .await;
    }
    let mapped = body.into_data_stream().map(
        |item| -> Result<axum::body::Bytes, Box<dyn std::error::Error + Send + Sync>> {
            item.map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { Box::new(error) })
        },
    );
    finish_stream_guarded(parts, mapped, responses_fallback_model, guards)
}

async fn finish_nonstream_guarded(
    parts: axum::http::response::Parts,
    body: Body,
    decision_spec: Option<decision::DecisionSpec>,
    responses_fallback_model: Option<&str>,
    mut outcome: OutcomeRecorder,
) -> Response {
    // Non-stream terminal JSON: buffer the (already-complete)
    // body here so token extraction sees the whole document,
    // then record from the extracted counts — detached, so a
    // slow/locked store never delays the response or the
    // admission release (review). Error statuses keep their
    // passthrough bytes even when the read fails midway.
    let bytes = axum::body::to_bytes(body, usize::MAX).await;
    match bytes {
        Ok(bytes) => {
            if parts.status.is_success()
                && let Some(spec) = &decision_spec
                && let Err(reason) = decision::validate_response_bytes(spec, &bytes)
            {
                outcome.saw_error = true;
                if let Some(capture) = &mut outcome.usage {
                    capture.http_status = Some(i64::from(StatusCode::BAD_GATEWAY.as_u16()));
                }
                outcome.finish_async(true);
                let reason: String = reason.chars().take(240).collect();
                return openai_error_with_param(
                    StatusCode::BAD_GATEWAY,
                    &format!("upstream decision response violated strixd.decision.v1: {reason}"),
                    "server_error",
                    preflight::ErrorCode::InvalidDecisionResponse.as_str(),
                    None,
                );
            }
            let bytes = match translate_nonstream_body(
                &mut outcome,
                parts.status,
                bytes,
                responses_fallback_model,
            ) {
                Ok(bytes) => bytes,
                Err(response) => return response,
            };
            outcome.note_nonstream_body(&bytes);
            outcome.finish_async(true);
            Response::from_parts(parts, Body::from(bytes))
        }
        Err(error) => {
            outcome.saw_error = true;
            outcome.finish_async(false);
            let _ = error;
            if parts.status.is_success() {
                return backend_unavailable(&GatewayError::InvalidConfig(
                    "invalid upstream response".to_string(),
                ));
            }
            // Non-success passthrough preserved: empty body
            // with the upstream status (bytes were lost to the
            // read failure; the status contract is kept).
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = parts.status;
            resp
        }
    }
}

fn translate_nonstream_body(
    outcome: &mut OutcomeRecorder,
    status: StatusCode,
    bytes: axum::body::Bytes,
    responses_fallback_model: Option<&str>,
) -> Result<axum::body::Bytes, Response> {
    let Some(fallback_model) = responses_fallback_model else {
        return Ok(bytes);
    };
    if !status.is_success() {
        return Ok(bytes);
    }
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(chat) => {
            if let Some(capture) = &outcome.usage
                && let Ok(mut cell) = capture.original_cell.lock()
            {
                *cell = usage::extract_openai_usage(&chat);
            }
            let translated = responses::chat_response_to_responses(&chat, Some(fallback_model));
            Ok(serde_json::to_vec(&translated).map_or(bytes, axum::body::Bytes::from))
        }
        Err(error) => {
            outcome.saw_error = true;
            if let Some(capture) = &mut outcome.usage {
                capture.http_status = Some(i64::from(StatusCode::BAD_GATEWAY.as_u16()));
            }
            outcome.finish_async(true);
            Err(openai_error(
                StatusCode::BAD_GATEWAY,
                &format!("invalid upstream response: {error}"),
                "server_error",
                "invalid_upstream_response",
            ))
        }
    }
}

fn finish_stream_guarded<S>(
    mut parts: axum::http::response::Parts,
    mapped: S,
    responses_fallback_model: Option<&str>,
    guards: DispatchGuards,
) -> Response
where
    S: futures_util::Stream<
            Item = Result<axum::body::Bytes, Box<dyn std::error::Error + Send + Sync>>,
        > + Send
        + 'static,
{
    let inner: stream::ByteStream = if let Some(model) = responses_fallback_model
        && parts.status.is_success()
    {
        let original_cell = guards.outcome.usage.as_ref().map_or_else(
            || Arc::new(std::sync::Mutex::new(usage::ExtractedUsage::default())),
            |capture| Arc::clone(&capture.original_cell),
        );
        if let Ok(content_type) = HeaderValue::from_str("text/event-stream") {
            parts.headers.insert(header::CONTENT_TYPE, content_type);
        }
        responses::translate_chat_stream_to_responses(mapped, Some(model), original_cell)
    } else {
        Box::pin(mapped)
    };
    let stream = GuardedStream {
        inner,
        outcome: guards.outcome,
        guard: guards.slot_guard,
        permit: guards.admission_permit,
        progress: guards.progress,
        finished: false,
    };
    Response::from_parts(parts, Body::from_stream(stream))
}

/// Client request headers forwarded to a `Slot` engine: only
/// content negotiation/body type. Gateway bearer credentials
/// (`Authorization`), cookies, proxy headers and hop-by-hop headers
/// are never forwarded to engine processes.
fn forwarded_upstream_content_type(headers: &HeaderMap) -> HeaderValue {
    headers
        .get(header::CONTENT_TYPE)
        .filter(|value| value.to_str().is_ok_and(|text| !text.trim().is_empty()))
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static("application/json"))
}

/// Sends raw `body` bytes to `{target}{path}` preserving the client's
/// `Content-Type` (default `application/json`; multipart is passed
/// through untouched) and allowlisted `Accept`, but never forwarding
/// gateway `Authorization`/cookies/proxy headers to the engine.
/// Shared by the `OpenAI` proxy and both `Anthropic` paths; callers
/// map the error into their own envelope.
///
/// # Errors
///
/// Bubbles up base-URL validation and transport failures as
/// [`GatewayError`].
pub(crate) async fn send_upstream_bytes(
    state: &GatewayState,
    target: &UpstreamTarget,
    path: &str,
    body: axum::body::Bytes,
    headers: &HeaderMap,
) -> Result<reqwest::Response, GatewayError> {
    let base = validate_upstream_base(&target.base_url)?;
    let url = base
        .join(path)
        .map_err(|_| GatewayError::InvalidConfig(format!("invalid upstream path: {path}")))?;
    let mut request = state
        .client
        .post(url)
        .header(
            header::CONTENT_TYPE,
            forwarded_upstream_content_type(headers),
        )
        .body(body);
    if let Some(value) = headers.get(header::ACCEPT) {
        request = request.header(header::ACCEPT, value.clone());
    }
    Ok(request.send().await?)
}

/// Streaming stall guard (S-33): terminates the body when the
/// upstream goes silent. The idle bound applies only AFTER the
/// first chunk (first-byte latency is the reqwest read timeout's
/// job — S-06 budget); the optional total bounds the whole
/// stream lifetime. Slow-drip streams (chunk gaps under the idle
/// bound) complete unaffected however long they run. On stall
/// the stream yields one `TimedOut` error item and ends, which
/// drops the caller's guards (slot mark + admission permit).
fn stall_guarded_stream<S>(
    stream: S,
    idle_timeout: Duration,
    total_timeout: Duration,
    slot_id: &str,
) -> impl futures_util::Stream<
    Item = Result<axum::body::Bytes, Box<dyn std::error::Error + Send + Sync>>,
> + Send
+ 'static
where
    S: futures_util::Stream<
            Item = Result<axum::body::Bytes, Box<dyn std::error::Error + Send + Sync>>,
        > + Send
        + 'static,
{
    struct StallState<S> {
        inner: std::pin::Pin<Box<S>>,
        started: Instant,
        last_at: Instant,
        first_seen: bool,
        done: bool,
        idle: Duration,
        total: Duration,
        slot_id: String,
    }
    let state = StallState {
        inner: Box::pin(stream),
        started: Instant::now(),
        last_at: Instant::now(),
        first_seen: false,
        done: false,
        idle: idle_timeout,
        total: total_timeout,
        slot_id: slot_id.to_string(),
    };
    futures_util::stream::unfold(state, |mut st| async move {
        if st.done {
            return None;
        }
        let mut wait = Duration::MAX;
        if st.first_seen && !st.idle.is_zero() {
            wait = wait.min(st.idle.saturating_sub(st.last_at.elapsed()));
        }
        if !st.total.is_zero() {
            wait = wait.min(st.total.saturating_sub(st.started.elapsed()));
        }
        match tokio::time::timeout(wait, st.inner.next()).await {
            Ok(Some(item)) => {
                st.first_seen = true;
                st.last_at = Instant::now();
                Some((item, st))
            }
            Ok(None) => None,
            Err(_elapsed) => {
                st.done = true;
                let bound = if !st.total.is_zero() && st.started.elapsed() >= st.total {
                    "total"
                } else {
                    "idle"
                };
                warn!(
                    slot_id = %st.slot_id,
                    bound,
                    idle_ms = st.last_at.elapsed().as_millis(),
                    total_ms = st.started.elapsed().as_millis(),
                    "stream stall guard terminated response body"
                );
                Some((
                    Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "stream stalled: no chunk within timeout",
                    ))
                        as Box<dyn std::error::Error + Send + Sync>),
                    st,
                ))
            }
        }
    })
}

/// Wraps an upstream response byte stream with the shared S-33/MB-05
/// lifecycle layers: stall guard (streamed successes), bounded output
/// budget, and SSE `: ping` heartbeats.
pub(crate) fn wrap_response_stream<S>(
    stream: S,
    state: &GatewayState,
    slot_id: &str,
    stall_guard: bool,
    is_sse: bool,
) -> stream::ByteStream
where
    S: futures_util::Stream<Item = stream::ByteStreamItem> + Send + 'static,
{
    let stream: stream::ByteStream = if stall_guard {
        Box::pin(stall_guarded_stream(
            stream,
            state.stream_idle_timeout,
            state.stream_total_timeout,
            slot_id,
        ))
    } else {
        Box::pin(stream)
    };
    let budget = if stall_guard {
        state.stream_max_output_bytes
    } else {
        0
    };
    let stream = output_budget_stream(stream, budget, Some(Arc::clone(&state.metrics)), slot_id);
    if is_sse {
        sse_heartbeat_stream(
            stream,
            state.sse_heartbeat_interval,
            Some(Arc::clone(&state.metrics)),
        )
    } else {
        stream
    }
}

pub(crate) fn sse_response(status: StatusCode, byte_stream: stream::ByteStream) -> Response {
    let mut builder = Response::builder().status(status);
    if let Some(map) = builder.headers_mut() {
        map.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        map.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    }
    builder
        .body(Body::from_stream(byte_stream))
        .unwrap_or_else(|_| {
            backend_unavailable(&GatewayError::InvalidConfig(
                "invalid upstream response".to_string(),
            ))
        })
}

/// Proxies raw request bytes to an upstream `path`, streaming the
/// response back for `stream` requests (or upstream errors) and
/// buffering it otherwise. Status/body forward verbatim. Shared by
/// the `OpenAI` routes.
#[allow(clippy::too_many_lines)]
async fn proxy_to_upstream(
    state: &GatewayState,
    target: &UpstreamTarget,
    path: &str,
    body: axum::body::Bytes,
    stream: bool,
    headers: &HeaderMap,
) -> Response {
    let response = if stream && !state.stream_headers_timeout.is_zero() {
        let (mut result_tx, mut result_rx) = tokio::sync::oneshot::channel();
        let send_state = state.clone();
        let send_target = target.clone();
        let send_path = path.to_string();
        let send_body = body.clone();
        let send_headers = headers.clone();
        tokio::spawn(async move {
            let send = send_upstream_bytes(
                &send_state,
                &send_target,
                &send_path,
                send_body,
                &send_headers,
            );
            tokio::pin!(send);
            tokio::select! {
                result = &mut send => {
                    let _ = result_tx.send(result);
                }
                () = result_tx.closed() => {}
            }
        });
        match tokio::time::timeout(state.stream_headers_timeout, &mut result_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(GatewayError::Backend(
                "upstream send task cancelled".to_string(),
            )),
            Err(_elapsed) => {
                // Deferred headers (MB-05): commit 200 SSE now and
                // emit heartbeats while waiting for the upstream
                // response headers.
                let stream = stream::deferred_sse_stream(
                    result_rx,
                    DeferredErrorStyle::OpenAi,
                    Some(Arc::clone(&state.metrics)),
                    Some((Arc::clone(&state.liveness), target.slot_id.clone())),
                );
                let stream = wrap_response_stream(stream, state, &target.slot_id, true, true);
                return sse_response(StatusCode::OK, stream);
            }
        }
    } else {
        send_upstream_bytes(state, target, path, body, headers).await
    };
    let response = match response {
        Ok(response) => response,
        Err(error) => return backend_unavailable(&error),
    };
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| {
            if stream {
                HeaderValue::from_static("text/event-stream")
            } else {
                HeaderValue::from_static("application/json")
            }
        });
    // MB-05 sticky device_lost detection: inspect 503 bodies for
    // the engine's lost-GPU-context signal and gate future dispatch.
    if status == StatusCode::SERVICE_UNAVAILABLE {
        let is_sse = content_type
            .to_str()
            .is_ok_and(|value| value.contains("text/event-stream"));
        return match upstream_503_response(state, &target.slot_id, response, content_type, is_sse)
            .await
        {
            Ok(response) => response,
            Err(error) => backend_unavailable(&error),
        };
    }
    // Upstream error statuses forward their body verbatim. S-11
    // boundary: pass-through fidelity for client-requested inference
    // responses (success and upstream-error bodies, streamed or
    // buffered) is a feature — redaction targets logs, management
    // echoes, and synthesized diagnostic messages, never these bytes.
    let is_error = !status.is_success();
    if stream || is_error {
        let byte_stream = response.bytes_stream().map(|item| {
            item.map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { Box::new(error) })
        });
        let byte_stream: stream::ByteStream = if stream && path == "/v1/responses" {
            Box::pin(responses::normalize_responses_stream(Box::pin(byte_stream)))
        } else {
            Box::pin(byte_stream)
        };
        let is_sse = content_type
            .to_str()
            .is_ok_and(|value| value.contains("text/event-stream"));
        let byte_stream = wrap_response_stream(
            byte_stream,
            state,
            &target.slot_id,
            stream,
            stream && is_sse,
        );
        let mut builder = Response::builder().status(status);
        if let Some(map) = builder.headers_mut() {
            map.insert(header::CONTENT_TYPE, content_type);
            if is_sse {
                map.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            }
        }
        return builder
            .body(Body::from_stream(byte_stream))
            .unwrap_or_else(|_| {
                backend_unavailable(&GatewayError::InvalidConfig(
                    "invalid upstream response".to_string(),
                ))
            });
    }
    match response.bytes().await {
        Ok(bytes) => {
            let mut builder = Response::builder().status(status);
            if let Some(map) = builder.headers_mut() {
                map.insert(header::CONTENT_TYPE, content_type);
            }
            builder.body(Body::from(bytes)).unwrap_or_else(|_| {
                backend_unavailable(&GatewayError::InvalidConfig(
                    "invalid upstream response".to_string(),
                ))
            })
        }
        Err(error) => backend_unavailable(&GatewayError::Upstream(error)),
    }
}

async fn store_key_auth(state: &GatewayState, presented: Option<&str>) -> Option<AuthenticatedKey> {
    let store = state.store.as_ref()?;
    let presented = presented?;
    let hash = sha256_hex(presented);
    match store.get_api_key_by_hash(&hash).await {
        Ok(Some(record))
            if !record.disabled
                && constant_time_eq(record.key_hash.as_bytes(), hash.as_bytes()) =>
        {
            Some(AuthenticatedKey {
                // Fail-closed scope parse (S-40): unrecognized
                // stored text degrades to least-privilege
                // inference, never admin.
                scope: strixd_core::KeyScope::parse(&record.scopes).unwrap_or_default(),
                fingerprint: key_fingerprint(&record.key_hash),
                id: record.id,
                from_store: true,
            })
        }
        Ok(_) => None,
        Err(error) => {
            warn!(error = %error, "store api key lookup failed");
            None
        }
    }
}

/// Extracts the token from an `Authorization` header value,
/// accepting the `Bearer` scheme case-insensitively (RFC 6750).
pub(crate) fn bearer_token(value: &str) -> Option<&str> {
    let mut parts = value.trim().splitn(2, char::is_whitespace);
    let scheme = parts.next()?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    parts.next().map(str::trim)
}

/// `400` response for an endpoint/model task mismatch (`#283`):
/// explicit error in the surface's own envelope, naming the
/// endpoint, required task, and the model's declared task.
pub(crate) fn endpoint_task_mismatch_response(
    path: &str,
    model: &str,
    required: RecipeTask,
    actual: RecipeTask,
) -> Response {
    let message = format!(
        "endpoint {path} requires recipe task `{}`, but model {model:?} declares task `{}`",
        required.as_str(),
        actual.as_str()
    );
    if is_anthropic_envelope_path(path) {
        return anthropic::anthropic_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            &message,
        );
    }
    openai_error_with_param(
        StatusCode::BAD_REQUEST,
        &message,
        "invalid_request_error",
        "endpoint_task_mismatch",
        Some("model"),
    )
}

/// `403` body text for `Origin` rejections (S-09): names the
/// policy, never echoes the untrusted `Origin` value.
const ORIGIN_FORBIDDEN_MESSAGE: &str = "request Origin is not allowed";

/// `403` body text for `Host` rejections (`#268`): names the
/// policy, never echoes the untrusted `Host` value.
const HOST_FORBIDDEN_MESSAGE: &str = "request Host is not allowed";

/// `403` for a cross-origin state-changing request, in the
/// error envelope of the surface being hit (S-09):
/// `/v1/messages` → `Anthropic` `api_error` shape; `/api/v1/*`
/// → management `{error:{message,type,code}}` shape;
/// everything else (`/v1/*`) → `OpenAI` shape. All carry code
/// identity `origin_forbidden` where the envelope has a code.
fn origin_forbidden(path: &str) -> Response {
    if is_anthropic_envelope_path(path) {
        return anthropic::anthropic_error(
            StatusCode::FORBIDDEN,
            "api_error",
            ORIGIN_FORBIDDEN_MESSAGE,
        );
    }
    if path == "/api/v1" || path.starts_with("/api/v1/") {
        return api::api_error(
            StatusCode::FORBIDDEN,
            ORIGIN_FORBIDDEN_MESSAGE,
            "forbidden_error",
            "origin_forbidden",
        );
    }
    openai_error(
        StatusCode::FORBIDDEN,
        ORIGIN_FORBIDDEN_MESSAGE,
        "invalid_request_error",
        "origin_forbidden",
    )
}

fn host_forbidden(path: &str) -> Response {
    if is_anthropic_envelope_path(path) {
        return anthropic::anthropic_error(
            StatusCode::FORBIDDEN,
            "api_error",
            HOST_FORBIDDEN_MESSAGE,
        );
    }
    if path == "/api/v1" || path.starts_with("/api/v1/") {
        return api::api_error(
            StatusCode::FORBIDDEN,
            HOST_FORBIDDEN_MESSAGE,
            "forbidden_error",
            "host_forbidden",
        );
    }
    openai_error(
        StatusCode::FORBIDDEN,
        HOST_FORBIDDEN_MESSAGE,
        "invalid_request_error",
        "host_forbidden",
    )
}

fn is_anthropic_envelope_path(path: &str) -> bool {
    path == "/v1/messages" || path == "/v1/messages/count_tokens"
}

fn pre_auth_request_checks(
    state: &GatewayState,
    request: &Request<Body>,
    class: RouteClass,
) -> Option<Response> {
    if !class.requires_credential() {
        return None;
    }
    let path = request.uri().path().to_string();
    let uri_authority = request
        .uri()
        .authority()
        .map(axum::http::uri::Authority::as_str);
    // S-09/#268: pre-auth Origin defence, BEFORE the loopback bypass
    // and the credential check. State-changing methods and sensitive
    // management reads (`GET`/`HEAD` on Management/ManagementWrite
    // classes) are checked; absent Origin headers (curl/CLI) pass.
    let sensitive_read = matches!(*request.method(), Method::GET | Method::HEAD)
        && matches!(class, RouteClass::Management | RouteClass::ManagementWrite);
    let origin_checked = is_state_changing(request.method()) || sensitive_read;
    if !state
        .origin_policy
        .allows_origin_headers(origin_checked, request.headers(), uri_authority)
    {
        warn!(
            origin = %origin::origin_header_for_log(request.headers()),
            path = %path,
            method = %request.method(),
            "rejected cross-origin or sensitive-read request"
        );
        return Some(origin_forbidden(&path));
    }
    // #268: DNS-rebinding Host boundary. A foreign Host on a
    // loopback/LAN bind is rejected pre-auth (never reaches loopback
    // bypass or credential handling).
    if !origin::request_host_allowed(
        &state.bind,
        &state.origin_policy,
        request.headers(),
        uri_authority,
    ) {
        warn!(
            path = %path,
            method = %request.method(),
            "rejected untrusted Host header"
        );
        return Some(host_forbidden(&path));
    }
    None
}

async fn require_auth(
    State(state): State<GatewayState>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    // S-08: the static route-class table decides whether a
    // credential is required at all. `Public` passes outright;
    // every other class (including the deny-by-default
    // `ManagementWrite` for unclassified routes) preserves the
    // historical one-bit behavior below exactly — the
    // Management/ManagementWrite split is classification-only
    // groundwork for S-40 (see `authz`).
    let class = classify_route(request.method(), request.uri().path());
    if let Some(response) = pre_auth_request_checks(&state, &request, class) {
        return response;
    }
    // S-12: every pass path plants the audit `ActorInfo`
    // extension (tier label + API-key fingerprint prefix, never
    // key material) before the handler runs, mirroring the S-10
    // `RequestId` seam. The pass/fail decisions below are
    // byte-identical to the pre-S-12 middleware; only the
    // extension planting (and which fingerprint the actor
    // carries) is new. Public passes plant the bind-based tier
    // without consulting credentials (Public handlers never
    // consult the actor; the auth-status surface computes its
    // own presented tier outside this layer).
    if !class.requires_credential() {
        let actor = if is_loopback_bind(&state.bind) {
            ActorInfo::new(PresentedTier::Loopback, None)
        } else {
            ActorInfo::unauthenticated()
        };
        request.extensions_mut().insert(actor);
        return next.run(request).await;
    }
    if is_loopback_bind(&state.bind) {
        request
            .extensions_mut()
            .insert(ActorInfo::new(PresentedTier::Loopback, None));
        return next.run(request).await;
    }
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_token)
        .filter(|token| !token.is_empty());
    let in_memory_key = presented.and_then(|token| api_key_auth(token, &state.api_keys));
    let ui_token_valid =
        presented.is_some_and(|token| ui_token_match(token, state.ui_token_hash.as_deref()));
    // The store lookup runs whenever no in-memory key matched —
    // including when the UI token also matches — so the actor
    // tier/fingerprint follows the same api-key-over-ui-token
    // precedence as the auth-status surface (`presented_tier_for`)
    // on every credential path.
    let store_key = if in_memory_key.is_none() {
        store_key_auth(&state, presented).await
    } else {
        None
    };
    let authenticated = in_memory_key.or(store_key);
    if authenticated.is_some() || ui_token_valid {
        let tier = authz::presented_tier_for(
            false,
            authenticated.as_ref().map(|key| key.scope),
            ui_token_valid,
        );
        // S-40 tier admission: inference-scoped keys stop at the
        // Inference class (403 beyond it); admin keys and the UI
        // token admit every credential-required class.
        let admitted = match class {
            authz::RouteClass::Inference => true,
            _ => matches!(tier, PresentedTier::ApiKeyAdmin | PresentedTier::UiToken),
        };
        if !admitted {
            if is_anthropic_envelope_path(request.uri().path()) {
                return anthropic::anthropic_error(
                    StatusCode::FORBIDDEN,
                    "authentication_error",
                    "credential scope does not admit this route class",
                );
            }
            return forbidden_scope();
        }
        let (fingerprint, key_id) = match &authenticated {
            Some(key) => (
                Some(key.fingerprint.clone()),
                key.from_store.then(|| key.id.clone()),
            ),
            None => (None, None),
        };
        request
            .extensions_mut()
            .insert(ActorInfo::new(tier, fingerprint).with_key_id(key_id));
        return next.run(request).await;
    }
    // `/v1/messages` clients get the `Anthropic` error envelope
    // even for auth rejections; `/v1/*` `OpenAI` routes keep theirs.
    if is_anthropic_envelope_path(request.uri().path()) {
        return anthropic::anthropic_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "invalid or missing API key",
        );
    }
    unauthorized()
}

/// Builds the bare router (health only, no state) for compatibility.
pub fn build_router() -> Router {
    request_id::instrument(Router::new().route("/healthz", get(healthz)))
}

/// Builds the full gateway router for `state`.
///
/// `/healthz` and `GET /api/v1/auth/status` are always public
/// (the status surface carries no secrets; see [`api`]). The
/// auth middleware applies to `/v1/*` and to the management API
/// (`/api/v1/*`, see [`api`]) and consults
/// [`authz::ROUTE_CLASSES`] (S-08): loopback binds pass through,
/// non-loopback binds require a valid bearer key (in-memory or
/// store-backed) or the UI token presented as a bearer
/// credential. Unmatched non-API `GET`s fall back to the
/// embedded `WebUI` SPA (`index.html`).
pub fn build_router_with_state(state: &GatewayState) -> Router {
    let v1 = Router::new()
        .route("/v1/models", get(list_models))
        .route("/v1/slots", get(observability::slots))
        .route("/props", get(observability::props))
        .route("/slots", get(observability::slots))
        .route("/metrics", get(observability::metrics))
        .route("/v1/chat/completions", post(proxy_completion))
        .route("/v1/responses", post(proxy_responses))
        .route("/v1/embeddings", post(proxy_embeddings))
        .route("/v1/rerank", post(proxy_rerank))
        .route("/v2/rerank", post(proxy_rerank_v2))
        .route("/v1/audio/speech", post(proxy_audio_speech))
        .route("/v1/audio/transcriptions", post(proxy_audio_transcriptions))
        .route("/v1/audio/translations", post(proxy_audio_translations))
        .route("/v1/images/generations", post(proxy_images_generations))
        .route("/v1/images/edits", post(proxy_images_edits))
        .route("/v1/systemone", post(proxy_systemone))
        .route("/v1/classify", post(proxy_classify))
        .route("/v1/messages", post(anthropic::handle_messages))
        .route(
            "/v1/messages/count_tokens",
            post(anthropic::handle_count_tokens),
        )
        // Explicit request-body ceiling for proxy endpoints (axum's
        // implicit default is 2 MiB; long-context and multimodal
        // payloads need the stated 32 MiB ceiling).
        .layer(DefaultBodyLimit::max(MAX_PROXY_BODY_BYTES))
        .layer(middleware::from_fn_with_state(state.clone(), require_auth))
        .with_state(state.clone());
    // The auth-status surface is public (outside the auth
    // layer) but its handler reads gateway state, so it gets
    // its own `with_state` router before merging.
    let status = Router::new()
        .route("/api/v1/auth/status", get(api::auth_status))
        .with_state(state.clone());
    // PB-17 / MB-07: deny-by-default MCP surface behind the same
    // bind-aware auth + Origin middleware and a bounded body limit.
    let mcp = Router::new()
        .route("/mcp/admin", get(mcp::sse_stream).post(mcp::rpc_handler))
        .layer(DefaultBodyLimit::max(mcp::MAX_MCP_BODY_BYTES))
        .layer(middleware::from_fn_with_state(state.clone(), require_auth))
        .with_state(state.clone());
    // S-10: the request-id + access-log trace stack is the
    // OUTERMOST layer (see `request_id::instrument`): it runs
    // before `require_auth`/`Origin` on the sub-routers, so
    // `401`/`403` answers carry the header too, and its span
    // wraps every handler on every surface.
    request_id::instrument(
        Router::new()
            .route("/healthz", get(healthz))
            .merge(status)
            .merge(v1)
            .merge(mcp)
            .merge(api::router(state))
            .fallback(api::spa_fallback),
    )
}

/// Validates bind/auth, then binds and serves the gateway.
///
/// `state` is the SINGLE source of truth: validation reads
/// `state.bind`/`state.api_keys`/`state.ui_token_hash` (exactly what the
/// middleware enforces), and the bind is taken from `state.bind`.
/// There is deliberately no separate config parameter — a
/// config/state mismatch previously let a loopback-`state` pass
/// validation while serving unauthenticated on a public socket.
///
/// # Errors
///
/// Returns [`GatewayError::AuthNotConfigured`] for a non-loopback
/// bind without credentials, or an IO error on bind/serve failure.
pub async fn serve(state: GatewayState) -> Result<(), GatewayError> {
    validate_bind_auth(state.bind, &state.api_keys, state.ui_token_hash.as_deref())?;
    let listener = TcpListener::bind(state.bind).await?;
    // Boot restore starts only after auth validation and the listener
    // bind both succeeded, so a refused boot (missing credentials or
    // an occupied port) never launches heavy model loads.
    let _startup_task = state.maybe_spawn_startup_models();
    let router = build_router_with_state(&state);
    axum::serve(listener, router).await?;
    Ok(())
}

/// Pure env bootstrap configuration builder (testable without
/// mutating process environment).
///
/// `STRIXD_API_KEYS` entries are comma-separated plaintext keys;
/// `admin:<key>` grants admin scope (management/WebUI/`/mcp/admin`)
/// while bare or `inference:<key>` entries stay inference-scoped
/// (`#267`). Malformed/duplicate entries fail loud as
/// [`GatewayError::InvalidConfig`] without echoing key material.
/// `STRIXD_UI_TOKEN` is the alternate management bearer credential;
/// `STRIXD_ALLOWED_ORIGINS` seeds the `Origin` allowlist (also
/// fail-loud on invalid entries).
///
/// # Errors
///
/// Returns [`GatewayError::InvalidConfig`] on invalid/duplicate key
/// entries or invalid `STRIXD_ALLOWED_ORIGINS` entries.
pub fn gateway_config_from_parts(
    bind: SocketAddr,
    api_keys_value: Option<&str>,
    ui_token_value: Option<&str>,
    allowed_origins_value: Option<&str>,
) -> Result<GatewayConfig, GatewayError> {
    let entries = parse_env_api_key_entries(api_keys_value)?;
    let plain_keys: Vec<String> = entries.iter().map(|entry| entry.key.clone()).collect();
    let mut api_keys = api_keys_from_plaintext(&plain_keys);
    let mut inference_index = 0_usize;
    let mut admin_index = 0_usize;
    for (config, entry) in api_keys.iter_mut().zip(entries.iter()) {
        config.scopes = entry.scope;
        config.id = match entry.scope {
            strixd_core::KeyScope::Inference => {
                inference_index += 1;
                format!("env-{inference_index}")
            }
            strixd_core::KeyScope::Admin => {
                admin_index += 1;
                format!("env-admin-{admin_index}")
            }
        };
    }
    let ui_token = ui_token_value
        .filter(|token| !token.trim().is_empty())
        .map(ToString::to_string);
    let allowed_origins = parse_allowed_origins(allowed_origins_value)?;
    Ok(GatewayConfig {
        bind,
        api_keys,
        ui_token,
        allowed_origins,
    })
}

/// Loads environment bootstrap credentials.
///
/// `STRIXD_API_KEYS` (comma-separated plaintext, hashed at load,
/// inference-scoped by default with optional `admin:<key>` entries
/// for management/WebUI/MCP) and `STRIXD_UI_TOKEN` seed the
/// in-memory key set (`#267`). Store-backed keys are consulted
/// additionally when the state carries a `Store` (see
/// `store_key_auth`). `STRIXD_ALLOWED_ORIGINS` (comma-separated
/// `scheme://host[:port]` entries, S-09) seeds the `Origin`
/// allowlist.
///
/// # Errors
///
/// Returns [`GatewayError::InvalidConfig`] on malformed/duplicate
/// `STRIXD_API_KEYS` entries or when `STRIXD_ALLOWED_ORIGINS` holds
/// an invalid entry (fail-loud at boot — see
/// [`parse_allowed_origins`]).
pub fn env_gateway_config(bind: SocketAddr) -> Result<GatewayConfig, GatewayError> {
    let api_keys = std::env::var("STRIXD_API_KEYS").ok();
    let ui_token = std::env::var("STRIXD_UI_TOKEN").ok();
    let allowed_origins = std::env::var(ALLOWED_ORIGINS_ENV).ok();
    gateway_config_from_parts(
        bind,
        api_keys.as_deref(),
        ui_token.as_deref(),
        allowed_origins.as_deref(),
    )
}

/// Builds a stateful loopback `GatewayState` from environment keys.
///
/// # Errors
///
/// Bubbles up [`GatewayError::AuthNotConfigured`] (e.g. a keyless
/// non-loopback bind from `STRIXD_API_KEYS`/`STRIXD_UI_TOKEN` being
/// unset) or [`GatewayError::InvalidConfig`] (an invalid
/// `STRIXD_ALLOWED_ORIGINS` entry) instead of panicking, so the
/// CLI can report it cleanly.
pub fn env_state(bind: SocketAddr) -> Result<GatewayState, GatewayError> {
    let config = env_gateway_config(bind)?;
    Ok(GatewayState::new(
        Vec::new(),
        config.api_keys.clone(),
        config.ui_token.clone(),
        bind,
        Arc::new(UnavailableBackend),
    )?
    .with_origin_policy(config.allowed_origins))
}

#[cfg(test)]
mod tests {
    use super::*;
    use strixd_core::TuneSource;

    #[test]
    fn endpoint_task_matrix_covers_all_seven_modalities() {
        for (path, expected) in [
            ("/v1/chat/completions", RecipeTask::Llm),
            ("/v1/responses", RecipeTask::Llm),
            ("/v1/messages", RecipeTask::Llm),
            ("/v1/messages/count_tokens", RecipeTask::Llm),
            ("/v1/embeddings", RecipeTask::Embedding),
            ("/v1/rerank", RecipeTask::Rerank),
            ("/v2/rerank", RecipeTask::Rerank),
            ("/v1/audio/speech", RecipeTask::Tts),
            ("/v1/audio/transcriptions", RecipeTask::Asr),
            ("/v1/audio/translations", RecipeTask::Asr),
            ("/v1/images/generations", RecipeTask::Image),
            ("/v1/images/edits", RecipeTask::Image),
            ("/v1/systemone", RecipeTask::Decision),
            ("/v1/classify", RecipeTask::Decision),
        ] {
            assert_eq!(endpoint_required_task(path), Some(expected), "{path}");
        }
        assert_eq!(endpoint_required_task("/v1/models"), None);
    }

    #[test]
    fn router_constructs_cleanly() {
        let _router = build_router();
    }

    #[test]
    fn bind_auth_loopback_passes_without_keys() {
        let loopback_v4: SocketAddr = "127.0.0.1:8080".parse().expect("addr");
        let loopback_v4_range: SocketAddr = "127.5.0.9:8080".parse().expect("addr");
        let loopback_v6: SocketAddr = "[::1]:8080".parse().expect("addr");
        assert!(validate_bind_auth(loopback_v4, &[], None).is_ok());
        assert!(validate_bind_auth(loopback_v4_range, &[], None).is_ok());
        assert!(validate_bind_auth(loopback_v6, &[], None).is_ok());
    }

    #[test]
    fn bind_auth_non_loopback_without_keys_fails() {
        let wildcard: SocketAddr = "0.0.0.0:8080".parse().expect("addr");
        let lan: SocketAddr = "192.168.1.5:8080".parse().expect("addr");
        assert!(matches!(
            validate_bind_auth(wildcard, &[], None),
            Err(GatewayError::AuthNotConfigured { .. })
        ));
        assert!(matches!(
            validate_bind_auth(lan, &[], None),
            Err(GatewayError::AuthNotConfigured { .. })
        ));
        assert!(matches!(
            validate_bind_auth(wildcard, &[], Some("")),
            Err(GatewayError::AuthNotConfigured { .. })
        ));
    }

    #[test]
    fn bind_auth_non_loopback_with_key_or_token_passes() {
        let wildcard: SocketAddr = "0.0.0.0:8080".parse().expect("addr");
        let keys = api_keys_from_plaintext(&["secret".to_string()]);
        assert!(validate_bind_auth(wildcard, &keys, None).is_ok());
        assert!(validate_bind_auth(wildcard, &[], Some("ui-secret")).is_ok());
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex("secret"),
            "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b"
        );
    }

    #[test]
    fn env_keys_parse_and_hash() {
        let keys = parse_env_api_keys(Some(" secret , test-key ,,"));
        assert_eq!(keys, vec!["secret".to_string(), "test-key".to_string()]);
        let configs = api_keys_from_plaintext(&keys);
        assert_eq!(configs.len(), 2);
        assert_eq!(
            configs[0].key_hash,
            "2bb80d537b1da3e38bd30361aa855686bde0eacd7162fef6a25fe97bf527a25b"
        );
        assert_eq!(parse_env_api_keys(None), Vec::<String>::new());
        assert_eq!(parse_env_api_keys(Some("")), Vec::<String>::new());
    }

    #[test]
    fn admin_scoped_env_keys_parse_scopes_and_duplicates_fail_closed() {
        let bind: SocketAddr = "0.0.0.0:8080".parse().expect("bind");
        let config = gateway_config_from_parts(
            bind,
            Some(" infer-key , , inference:infer-two , admin:admin-key "),
            None,
            None,
        )
        .expect("valid config");
        assert_eq!(config.api_keys.len(), 3);
        assert_eq!(config.api_keys[0].id, "env-1");
        assert_eq!(config.api_keys[0].scopes, strixd_core::KeyScope::Inference);
        assert_eq!(config.api_keys[1].id, "env-2");
        assert_eq!(config.api_keys[1].scopes, strixd_core::KeyScope::Inference);
        assert_eq!(config.api_keys[2].id, "env-admin-1");
        assert_eq!(config.api_keys[2].scopes, strixd_core::KeyScope::Admin);
        assert_eq!(config.api_keys[2].key_hash.len(), 64, "admin env key hash");
        assert_ne!(config.api_keys[2].key_hash, "admin-key");
        assert!(validate_bind_auth(bind, &config.api_keys, None).is_ok());

        // Default stays inference-only when no admin: entry is set.
        let inference_only =
            gateway_config_from_parts(bind, Some("only-infer"), None, None).expect("valid config");
        assert_eq!(inference_only.api_keys.len(), 1);
        assert_eq!(
            inference_only.api_keys[0].scopes,
            strixd_core::KeyScope::Inference
        );

        // Fail-closed: empty scoped keys, whitespace, duplicates, and
        // the same key in two scopes are refused without echoing keys.
        for raw in [
            "admin:",
            "inference:",
            "admin:   ",
            "has space",
            "dup,dup",
            "same-key,admin:same-key",
            "admin:same-key,same-key",
        ] {
            let err = gateway_config_from_parts(bind, Some(raw), None, None)
                .expect_err("malformed env keys must refuse to boot");
            assert!(matches!(err, GatewayError::InvalidConfig(_)), "{err:?}");
            assert!(
                !err.to_string().contains("same-key")
                    && !err.to_string().contains("dup,dup")
                    && !err.to_string().contains("has space"),
                "error must not echo key material: {err}"
            );
        }
    }

    #[test]
    fn state_rejects_duplicate_alias_and_invalid_key() {
        let route = Route {
            alias: "alias".to_string(),
            assignment_name: "alias".to_string(),
            fallback_assignment_names: Vec::new(),
            owns_assignments: false,
            legacy_recipe_ids_json: None,
        };
        let duplicate = GatewayState::new(
            vec![route.clone(), route],
            Vec::new(),
            None,
            "127.0.0.1:8080".parse().expect("bind"),
            Arc::new(UnavailableBackend),
        );
        assert!(duplicate.is_err());

        let bad_key = ApiKeyConfig {
            id: "bad".to_string(),
            label: String::new(),
            key_hash: "not-a-hash".to_string(),
            created_at_unix_ms: None,
            disabled: false,
            scopes: strixd_core::KeyScope::Inference,
        };
        let invalid = GatewayState::new(
            Vec::new(),
            vec![bad_key],
            None,
            "127.0.0.1:8080".parse().expect("bind"),
            Arc::new(UnavailableBackend),
        );
        assert!(invalid.is_err());
    }

    #[test]
    fn default_local_has_no_routes() {
        let state = GatewayState::default_local();
        assert_eq!(state.routes_snapshot().len(), 0);
        assert!(is_loopback_bind(&state.bind));
    }

    fn sample_live_slot() -> Slot {
        Slot {
            id: "fake-model".to_string(),
            recipe_id: "recipes/test".to_string(),
            engine: Engine::LlamaCpp,
            state: strixd_core::SlotState::Running,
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

    #[test]
    fn slot_record_uses_persisted_state_names() {
        let record = slot_record(&sample_live_slot(), 1_700_000_100_000);
        assert_eq!(record.id, "fake-model");
        assert_eq!(record.engine, "llama-cpp");
        assert_eq!(record.state, "running");
        assert_eq!(record.pid, Some(4242));
        assert_eq!(record.created_at, 1_700_000_100_000);
        assert_eq!(record.failure_reason, None);
    }

    #[tokio::test]
    async fn persist_slot_best_effort_swallows_store_write_failure() {
        // Failure injection: a closed pool makes every write fail.
        // The sink is infallible by construction, so a load that
        // already succeeded cannot be failed by persistence.
        let store = Store::connect_memory().await.expect("memory store");
        store.pool().close().await;
        let record = slot_record(&sample_live_slot(), 1_700_000_100_000);
        persist_slot_best_effort(Some(&store), &record).await;
        // And with no store configured it is a no-op.
        persist_slot_best_effort(None, &record).await;
    }

    #[tokio::test]
    async fn persist_slot_best_effort_writes_row_when_store_healthy() {
        let store = Store::connect_memory().await.expect("memory store");
        let record = slot_record(&sample_live_slot(), 1_700_000_100_000);
        persist_slot_best_effort(Some(&store), &record).await;
        assert_eq!(
            store.get_slot("fake-model").await.expect("get slot"),
            Some(record)
        );
    }

    #[test]
    fn runtime_crash_looping_maps_to_typed_gateway_error() {
        // S-03: the typed refusal survives the runtime→gateway
        // conversion (the scheduler worker's `?` uses it); other
        // runtime failures keep the backend-string shape.
        let mapped = GatewayError::from(RuntimeError::CrashLooping {
            slot_id: "fake-model".to_string(),
            retry_after_secs: 42,
        });
        assert!(
            matches!(&mapped, GatewayError::CrashLooping { slot_id, retry_after_secs }
                if slot_id == "fake-model" && *retry_after_secs == 42),
            "got {mapped:?}"
        );

        let other = GatewayError::from(RuntimeError::HealthTimeout {
            url: "http://127.0.0.1:1/health".to_string(),
            timeout_secs: 300,
        });
        assert!(
            matches!(&other, GatewayError::Backend(message) if message.contains("timed out")),
            "got {other:?}"
        );
    }

    #[test]
    fn crash_looping_response_is_503_with_positive_retry_after() {
        // S-03 gateway mapping: `503` + `Retry-After`, sanitized to
        // at least 1 even if a zero ever arrives.
        for (given, expected) in [(42_u64, "42"), (0_u64, "1")] {
            let error = GatewayError::CrashLooping {
                slot_id: "fake-model".to_string(),
                retry_after_secs: given,
            };
            let response = backend_unavailable(&error);
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(
                response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok()),
                Some(expected),
                "given={given}"
            );
        }
    }

    #[test]
    fn slot_id_sanitizes_alias() {
        // Injective: `/` and space percent-escape (never both `-`),
        // so distinct aliases can never collide onto one Slot.
        assert_eq!(
            slot_id_for_alias("strixd/muse glimmer"),
            "strixd%2Fmuse%20glimmer"
        );
        assert_ne!(slot_id_for_alias("a/b"), slot_id_for_alias("a-b"));
        assert_ne!(slot_id_for_alias("a/b"), slot_id_for_alias("a%2Fb"));
        assert_eq!(slot_id_for_alias("plain-name_1.5"), "plain-name_1.5");
    }

    // ---- S-30 admission registry ----

    fn admission_registry() -> Arc<SlotAdmission> {
        Arc::new(SlotAdmission::new())
    }

    #[tokio::test]
    async fn admission_unlimited_never_queues() {
        let registry = admission_registry();
        let _p1 = registry
            .acquire("slot", None, Duration::from_millis(10))
            .await
            .expect("unlimited permit");
        let _p2 = registry
            .acquire("slot", None, Duration::from_millis(10))
            .await
            .expect("second unlimited permit");
        // Defensive: Some(0) is invalid at the Assignment edge
        // and treated as unlimited here, never a deadlock.
        let _p3 = registry
            .acquire("slot", Some(0), Duration::from_millis(10))
            .await
            .expect("zero cap treated as unlimited");
    }

    #[tokio::test]
    async fn admission_fifo_grants_in_arrival_order() {
        let registry = admission_registry();
        let holder = registry
            .acquire("slot", Some(1), Duration::from_secs(1))
            .await
            .expect("first permit");
        let (send1, recv1) = tokio::sync::oneshot::channel::<Option<AdmissionPermit>>();
        let (send2, recv2) = tokio::sync::oneshot::channel::<Option<AdmissionPermit>>();
        let reg1 = Arc::clone(&registry);
        tokio::spawn(async move {
            let _ = send1.send(reg1.acquire("slot", Some(1), Duration::from_secs(5)).await);
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let reg2 = Arc::clone(&registry);
        tokio::spawn(async move {
            let _ = send2.send(reg2.acquire("slot", Some(1), Duration::from_secs(5)).await);
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        drop(holder);
        let waiter1 = tokio::time::timeout(Duration::from_secs(1), recv1)
            .await
            .expect("first waiter granted promptly")
            .expect("channel live")
            .expect("first waiter permit");
        // Second waiter still queued while the first holds.
        let mut recv2 = recv2;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut recv2)
                .await
                .is_err(),
            "second waiter must wait for the first permit to drop"
        );
        drop(waiter1);
        let waiter2 = tokio::time::timeout(Duration::from_secs(1), recv2)
            .await
            .expect("second waiter granted after first drops")
            .expect("channel live")
            .expect("second waiter permit");
        drop(waiter2);
    }

    #[tokio::test]
    async fn admission_timeout_sheds_and_cap_counts_holders() {
        let registry = admission_registry();
        let _h1 = registry
            .acquire("slot", Some(2), Duration::from_secs(1))
            .await
            .expect("holder 1");
        let _h2 = registry
            .acquire("slot", Some(2), Duration::from_secs(1))
            .await
            .expect("holder 2");
        let shed = registry
            .acquire("slot", Some(2), Duration::from_millis(40))
            .await;
        assert!(shed.is_none(), "over-cap waiter sheds on timeout");
        // A different slot is unaffected.
        let other = registry
            .acquire("other-slot", Some(1), Duration::from_millis(10))
            .await;
        assert!(other.is_some(), "other slot grants independently");
    }

    #[tokio::test]
    async fn admission_cancelled_waiter_is_skipped() {
        let registry = admission_registry();
        let holder = registry
            .acquire("slot", Some(1), Duration::from_secs(1))
            .await
            .expect("holder");
        let reg1 = Arc::clone(&registry);
        let cancelled = tokio::spawn(async move {
            let _permit = reg1.acquire("slot", Some(1), Duration::from_secs(30)).await;
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancelled.abort();
        tokio::time::sleep(Duration::from_millis(30)).await;
        // Drop-guard cleanup removes the cancelled waiter
        // immediately, not at the next release.
        assert_eq!(
            registry.queued_depth("slot"),
            0,
            "cancelled waiter must leave the queue"
        );
        let (send2, recv2) = tokio::sync::oneshot::channel::<Option<AdmissionPermit>>();
        let reg2 = Arc::clone(&registry);
        tokio::spawn(async move {
            let _ = send2.send(reg2.acquire("slot", Some(1), Duration::from_secs(5)).await);
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(holder);
        let waiter2 = tokio::time::timeout(Duration::from_secs(1), recv2)
            .await
            .expect("live waiter granted after cancelled waiter skipped")
            .expect("channel live")
            .expect("live waiter permit");
        drop(waiter2);
    }

    #[test]
    fn route_decision_fields_shape_is_pinned() {
        // S-34/ADR-0006: exactly one structured line per dispatch
        // with {alias, recipe, slot, reason}; unresolved requests
        // carry null recipe/slot instead of omitting the fields.
        assert_eq!(
            route_decision_fields(
                "strixd/muse-glimmer",
                Some("llama-cpp/muse-glimmer-1.5"),
                Some("strixd%2Fmuse-glimmer"),
                "resolved",
            ),
            serde_json::json!({
                "alias": "strixd/muse-glimmer",
                "recipe": "llama-cpp/muse-glimmer-1.5",
                "slot": "strixd%2Fmuse-glimmer",
                "reason": "resolved",
            })
        );
        assert_eq!(
            route_decision_fields(
                "unknown-model",
                None,
                None,
                "unresolved: unknown route alias"
            ),
            serde_json::json!({
                "alias": "unknown-model",
                "recipe": null,
                "slot": null,
                "reason": "unresolved: unknown route alias",
            })
        );
    }
    #[tokio::test]
    async fn stall_guard_slow_drip_completes() {
        // S-33 semantics pin: reqwest's read timeout is per-read
        // idle, and this guard mirrors it — chunk gaps under the
        // idle bound complete however long the stream runs.
        use futures_util::StreamExt;
        let drip = futures_util::stream::unfold(0u32, |n| async move {
            if n >= 4 {
                None
            } else {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Some((
                    Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                        axum::body::Bytes::from_static(b"x"),
                    ),
                    n + 1,
                ))
            }
        });
        let mut guarded = Box::pin(stall_guarded_stream(
            drip,
            Duration::from_millis(80),
            Duration::ZERO,
            "slot-drip",
        ));
        let mut count = 0;
        while let Some(item) = guarded.next().await {
            item.expect("drip chunk");
            count += 1;
        }
        assert_eq!(count, 4);
    }

    #[tokio::test]
    async fn stall_guard_terminates_after_idle_gap() {
        use futures_util::StreamExt;
        let stalling = futures_util::stream::unfold(0u32, |n| async move {
            match n {
                0 => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    Some((
                        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                            axum::body::Bytes::from_static(b"first"),
                        ),
                        1,
                    ))
                }
                1 => {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    Some((
                        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                            axum::body::Bytes::from_static(b"late"),
                        ),
                        2,
                    ))
                }
                _ => None,
            }
        });
        let mut guarded = Box::pin(stall_guarded_stream(
            stalling,
            Duration::from_millis(50),
            Duration::ZERO,
            "slot-stall",
        ));
        let first = guarded
            .next()
            .await
            .expect("first chunk")
            .expect("first ok");
        assert_eq!(first.as_ref(), b"first");
        let stalled = guarded.next().await.expect("stall error item");
        let error = stalled.expect_err("idle gap must terminate the stream");
        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::TimedOut)
        );
        assert!(guarded.next().await.is_none(), "stream ends after stall");
    }

    #[tokio::test]
    async fn stream_registry_revokes_registered_fingerprints() {
        // S-40: rotate/delete revokes live streams by fingerprint;
        // registrations after a revoke stay pending.
        let registry = StreamRevocationRegistry::new();
        let rx = registry.register("fp12345678");
        registry.revoke("fp12345678");
        assert!(rx.await.is_ok(), "revoked stream receiver fires");

        registry.revoke("unknown-fp");
        let mut rx2 = registry.register("fp12345678");
        assert!(
            rx2.try_recv().is_err(),
            "registration after revoke must stay pending"
        );
    }

    #[test]
    fn bench_cell_key_is_identity_only_and_host_free() {
        // S-37: same workload+engine+lane => same cell; prompt
        // changes change the cell; host fields never enter.
        let a = crate::api::bench_cell_key(
            "llama-cpp",
            Some("sha256:abc"),
            Some("lane-0"),
            Some(r#"{"prompt_tokens":10}"#),
        );
        let b = crate::api::bench_cell_key(
            "llama-cpp",
            Some("sha256:abc"),
            Some("lane-0"),
            Some(r#"{"prompt_tokens":10}"#),
        );
        assert_eq!(a, b);
        let c = crate::api::bench_cell_key(
            "llama-cpp",
            Some("sha256:abc"),
            Some("lane-0"),
            Some(r#"{"prompt_tokens":99}"#),
        );
        assert_ne!(a, c, "distinct workloads must be distinct cells");
    }

    struct CapturingIdentityBackend {
        unmarked: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl SlotBackend for CapturingIdentityBackend {
        fn ensure_loaded(
            &self,
            _alias: &str,
        ) -> BackendFuture<Result<UpstreamTarget, GatewayError>> {
            Box::pin(async {
                Err(GatewayError::Backend(
                    "identity test backend does not load".to_string(),
                ))
            })
        }

        fn touch(&self, _alias: &str) -> BackendFuture<()> {
            Box::pin(async {})
        }

        fn mark_in_use_slot(&self, _alias: &str) -> BackendFuture<Option<String>> {
            Box::pin(async { Some("slot-A".to_string()) })
        }

        fn unmark_in_use_slot(&self, slot_id: &str) -> BackendFuture<()> {
            let unmarked = Arc::clone(&self.unmarked);
            let slot_id = slot_id.to_string();
            Box::pin(async move {
                unmarked.lock().expect("unmarked lock").push(slot_id);
            })
        }
    }

    #[tokio::test]
    async fn slot_guard_releases_captured_slot_identity_not_alias() {
        let unmarked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let backend: Arc<dyn SlotBackend> = Arc::new(CapturingIdentityBackend {
            unmarked: Arc::clone(&unmarked),
        });
        {
            let guard = SlotGuard::acquire(Arc::clone(&backend), "alias-that-may-change").await;
            assert!(guard.marked, "identity returned means marked");
        }
        for _ in 0..100 {
            if !unmarked.lock().expect("unmarked lock").is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            unmarked.lock().expect("unmarked lock").as_slice(),
            &["slot-A".to_string()],
            "release must use the captured immutable slot identity, not re-resolve the alias"
        );
    }

    // ---- W2-07/ADR-0007 tune-store load reconciliation ----

    fn sample_recipe_for_tune() -> Recipe {
        Recipe {
            schema: strixd_core::RECIPE_SCHEMA.to_string(),
            id: "recipes/test".to_string(),
            name: "Test Recipe".to_string(),
            engine: Engine::LlamaCpp,
            task: strixd_core::RecipeTask::Llm,
            revision: None,
            sha256: None,
            memory: strixd_core::RecipeMemory {
                estimated_ram_gib: 1.0,
                min_host_ram_gib: 16,
                context_assumption: None,
                kv_mib_per_1k_tokens: None,
                source: strixd_core::FootprintSource::Estimated,
                measured_on: None,
            },
            artifacts: vec![strixd_core::RecipeArtifact {
                kind: "weights".to_string(),
                tier: strixd_core::ArtifactTier::ModelDir,
                source: "local://model.gguf".to_string(),
                revision: None,
                sha256: None,
            }],
            overlays: Vec::new(),
            drafter: None,
            vision: None,
        }
    }

    fn tune_fixture(id: &str, context_length: u64) -> Tune {
        Tune {
            schema: strixd_core::TUNE_SCHEMA.to_string(),
            id: id.to_string(),
            name: "Fixture Tune".to_string(),
            engine: None,
            context_length,
            launch: strixd_core::TuneLaunch::default(),
            vision: false,
            speculation: false,
            speculation_mode: None,
            kv_cache_quant: None,
            enable_thinking: false,
        }
    }

    fn tune_record(tune: &Tune, stamp: &str, edited: bool) -> strixd_store::TuneRecord {
        strixd_store::TuneRecord {
            id: tune.id.clone(),
            tune_json: serde_json::to_string(tune).expect("fixture tune serializes"),
            seed_stamp: stamp.to_string(),
            edited,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_000,
        }
    }

    fn shipped_pair(tune: Tune) -> Vec<(String, Tune)> {
        vec![(tune.id.clone(), tune)]
    }

    #[tokio::test]
    async fn tune_load_applies_stamped_edit_with_seeded_provenance() {
        let shipped = tune_fixture("tune-a", 4_096);
        let mut edited = shipped.clone();
        edited.context_length = 8_192;
        let stamp = shipped.seed_stamp();
        let record = tune_record(&edited, &stamp, true);
        let catalog = shipped_pair(shipped.clone());
        let mut resolver = TuneResolver::from_tunes(catalog.iter().map(|(_, t)| t.clone()));

        let outcome = load_tunes_from_store(vec![record], &catalog, &mut resolver, None).await;
        assert_eq!(outcome.edited, vec!["tune-a".to_string()]);
        assert_eq!(outcome.default_updated, [] as [String; 0]);
        assert_eq!(outcome.quarantined, [] as [QuarantinedTune; 0]);
        assert!(resolver.is_edited("tune-a"));

        // The resolver now serves the edited values (preview ==
        // launch: the same effective_tune the worker calls).
        let recipe = sample_recipe_for_tune();
        let assignment = Assignment {
            name: "a".to_string(),
            recipe_id: recipe.id.clone(),
            tune_ref: Some("tune-a".to_string()),
            execution_mode: None,
            pinned: false,
            priority: None,
            overrides: TuneOverrides::default(),
            max_inflight: None,
        };
        let effective = resolver
            .effective_tune(&recipe, &assignment)
            .expect("edited tune resolves");
        assert_eq!(effective.tune.context_length, 8_192);
        assert_eq!(effective.sources.context_length, TuneSource::SeededEdit);
    }

    #[tokio::test]
    async fn tune_load_flags_default_updated_but_edit_still_wins() {
        let shipped = tune_fixture("tune-a", 4_096);
        let mut edited = shipped.clone();
        edited.context_length = 8_192;
        // Stamp from an older shipped tuple (context 2048).
        let older_stamp = tune_fixture("tune-a", 2_048).seed_stamp();
        let record = tune_record(&edited, &older_stamp, true);
        let catalog = shipped_pair(shipped);
        let mut resolver = TuneResolver::from_tunes(catalog.iter().map(|(_, t)| t.clone()));

        let outcome = load_tunes_from_store(vec![record], &catalog, &mut resolver, None).await;
        assert_eq!(outcome.default_updated, vec!["tune-a".to_string()]);
        assert_eq!(outcome.edited, vec!["tune-a".to_string()]);
        assert!(resolver.is_edited("tune-a"));
    }

    #[tokio::test]
    async fn tune_load_quarantines_stamp_less_and_corrupt_rows() {
        let shipped = tune_fixture("tune-a", 4_096);
        let mut edited = shipped.clone();
        edited.context_length = 8_192;
        let stamp = shipped.seed_stamp();
        let stamp_less = tune_record(&edited, "", true);
        let mut corrupt = tune_record(&edited, &stamp, true);
        corrupt.tune_json = "{not json".to_string();
        let catalog = shipped_pair(shipped.clone());
        let mut resolver = TuneResolver::from_tunes(catalog.iter().map(|(_, t)| t.clone()));

        let outcome =
            load_tunes_from_store(vec![stamp_less, corrupt], &catalog, &mut resolver, None).await;
        assert_eq!(outcome.edited, [] as [String; 0]);
        assert_eq!(outcome.quarantined.len(), 2);
        assert!(
            outcome
                .quarantined
                .iter()
                .all(|q| q.id == "tune-a" && !q.reason.is_empty())
        );
        assert!(!resolver.is_edited("tune-a"), "shipped values stay active");
        let recipe = sample_recipe_for_tune();
        let assignment = Assignment {
            name: "a".to_string(),
            recipe_id: recipe.id.clone(),
            tune_ref: Some("tune-a".to_string()),
            execution_mode: None,
            pinned: false,
            priority: None,
            overrides: TuneOverrides::default(),
            max_inflight: None,
        };
        let effective = resolver
            .effective_tune(&recipe, &assignment)
            .expect("shipped tune still resolves");
        assert_eq!(effective.tune.context_length, 4_096);
        assert_eq!(effective.sources.context_length, TuneSource::Tune);
    }

    #[tokio::test]
    async fn tune_load_drops_edit_back_to_shipped_and_refreshes_unedited() {
        let shipped = tune_fixture("tune-a", 4_096);
        let stamp = shipped.seed_stamp();
        let edit_back = tune_record(&shipped, &stamp, true);
        let stale_unedited = tune_record(&tune_fixture("tune-b", 2_048), "stale", false);
        let catalog = vec![
            (shipped.id.clone(), shipped.clone()),
            ("tune-b".to_string(), tune_fixture("tune-b", 4_096)),
        ];
        let store = Store::connect_memory().await.expect("memory store");
        store
            .insert_tune(&edit_back)
            .await
            .expect("insert edit-back row");
        store
            .insert_tune(&stale_unedited)
            .await
            .expect("insert stale unedited row");
        let mut resolver = TuneResolver::from_tunes(catalog.iter().map(|(_, t)| t.clone()));

        let outcome = load_tunes_from_store(
            vec![edit_back, stale_unedited],
            &catalog,
            &mut resolver,
            Some(&store),
        )
        .await;
        assert_eq!(
            outcome.edited,
            [] as [String; 0],
            "edit-back drops the edit"
        );
        assert!(!resolver.is_edited("tune-a"));

        let dropped = store
            .get_tune("tune-a")
            .await
            .expect("get dropped tune")
            .expect("row kept");
        assert!(!dropped.edited);
        assert_eq!(dropped.seed_stamp, stamp);

        let refreshed = store
            .get_tune("tune-b")
            .await
            .expect("get refreshed tune")
            .expect("row kept");
        assert!(!refreshed.edited);
        assert_eq!(refreshed.seed_stamp, catalog[1].1.seed_stamp());
        let refreshed_tune = Tune::from_json(&refreshed.tune_json).expect("refreshed tune parses");
        assert_eq!(refreshed_tune.context_length, 4_096);
    }

    #[tokio::test]
    async fn tune_load_seeds_absent_catalog_tunes() {
        let shipped = tune_fixture("tune-a", 4_096);
        let catalog = shipped_pair(shipped.clone());
        let store = Store::connect_memory().await.expect("memory store");
        let mut resolver = TuneResolver::from_tunes(catalog.iter().map(|(_, t)| t.clone()));

        let outcome =
            load_tunes_from_store(Vec::new(), &catalog, &mut resolver, Some(&store)).await;
        assert_eq!(outcome.edited, [] as [String; 0]);
        assert_eq!(outcome.quarantined, [] as [QuarantinedTune; 0]);
        let seeded = store
            .get_tune("tune-a")
            .await
            .expect("get seeded tune")
            .expect("catalog tune seeded on load");
        assert!(!seeded.edited);
        assert_eq!(seeded.seed_stamp, shipped.seed_stamp());
        let parsed = Tune::from_json(&seeded.tune_json).expect("seeded tune parses");
        assert_eq!(parsed, shipped);
    }

    #[tokio::test]
    async fn tune_load_keeps_orphaned_edits_dormant() {
        let shipped = tune_fixture("tune-a", 4_096);
        let orphan = tune_record(&tune_fixture("tune-gone", 8_192), "stamp-x", true);
        let catalog = shipped_pair(shipped);
        let mut resolver = TuneResolver::from_tunes(catalog.iter().map(|(_, t)| t.clone()));

        let outcome = load_tunes_from_store(vec![orphan], &catalog, &mut resolver, None).await;
        assert_eq!(outcome.orphaned, vec!["tune-gone".to_string()]);
        assert_eq!(outcome.edited, [] as [String; 0]);
        assert!(!resolver.is_edited("tune-gone"));
    }
}
