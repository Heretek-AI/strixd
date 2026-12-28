//! Multi-`Slot` unified-RAM scheduler.
//!
//! [`SlotScheduler`] owns one [`SlotSupervisor`] per loaded `Slot`,
//! accounts each `Slot`'s estimated unified-RAM bytes against
//! [`MemoryBudget::allocatable_bytes`], and evicts least-recently-used
//! (LRU) unpinned `Slots` when a new `Slot` would not otherwise fit.
//!
//! Accounting in M6 is estimated only: the sum of
//! `Slot::estimated_ram_bytes` (derived from `Recipe` memory
//! estimates) over live `Slots`. Live sysfs `GTT`/`VRAM` telemetry
//! integration is M7/M9 work; the scheduler does not read sysfs.
//! Since S-02 the effective ceiling is the configured
//! [`MemoryBudget`] capped by an injected live-pool snapshot
//! (`min(config, live_pool)`), and a load is refused before any
//! adapter build or eviction when the `Recipe`'s
//! `min_host_ram_gib` exceeds the injected host RAM. Both values
//! are plain snapshots taken at construction (see
//! [`SlotScheduler::with_host_memory`]); the scheduler still
//! reads no sysfs itself — the gateway/cli layer reads
//! `strixd_sysfs::HostMemory` and injects the primitives.
//!
//! Concurrency shape: every mutating method takes `&mut self` and
//! there is no interior mutability and no lock held across `.await`.
//! Callers that need shared access (the M7 gateway) wrap the
//! scheduler in `Arc<tokio::sync::Mutex<SlotScheduler>>` and hold
//! that `tokio` lock across `ensure_loaded`/`unload` awaits to
//! serialize loads and evictions, rather than using a `std` lock.
//!
//! The scheduler's copy of each `Slot` is authoritative for LRU
//! ordering (`last_used_at_unix_ms`, `pinned`): supervisor state
//! transitions stamp wall-clock time into the supervisor's own copy,
//! so after a successful start the scheduler overwrites
//! `last_used_at_unix_ms` with the caller-supplied `now_ms`.
//!
//! Crash-loop breaker (S-03): consecutive spawn/health load failures
//! (including S-04 post-spawn readiness/sentinel failures)
//! for a `Slot` id (held in [`SlotScheduler::crash_loops`], outside
//! the live-`Slot` map because a failed load leaves no live `Slot`)
//! throttle later loads with exponential backoff, park the id after
//! [`CRASH_LOOP_PARK_AFTER`] consecutive failures, and grant exactly
//! one half-open trial after a backoff expires. Only failures of an
//! actual spawn attempt feed the counter — preflight refusals
//! ([`RuntimeError::InvalidLaunch`] from launch validation,
//! [`RuntimeError::BudgetExceeded`],
//! [`RuntimeError::InsufficientHostRam`]) never do. A successful
//! start clears the counter; `pin`/`unload` reset it as operator
//! intent. State is in-memory only (v1; never persisted — a restart
//! starts with a clear breaker). See `docs/NOTES.md` (S-03) for the
//! chosen constants and rationale.
//!
//! Admission plan (S-19): [`SlotScheduler::plan_load`] is a pure
//! dry-run of the budget gate `ensure_loaded` runs. Both share the
//! one evaluation core (`evaluate_admission` over the retained
//! `Slot` map), so the planned victim sequence cannot drift from
//! the eviction loop over the same retained map ensure evaluates
//! after its entry prune; dead-unpruned slots count until pruned:
//! `protected` bytes (pinned, in-use, or
//! pending `Slots`) can never be reclaimed, evictable `Slots` are
//! ordered LRU (`last_used_at_unix_ms` ascending, slot-id tie-break)
//! exactly as eviction picks them, and the effective need is the
//! `Recipe` estimate plus the configured headroom (default 0,
//! saturating). The plan never mutates — no prune, no adapter
//! build, no eviction — and a refusal is evidenced
//! (`protected_bytes`, `evictable_bytes`, `shortfall_bytes` on
//! [`RuntimeError::BudgetExceeded`]) instead of only named.
//!
//! Watchdog + tombstones (S-05): [`SlotScheduler::watchdog_tick`] is
//! the background tick the gateway worker drives periodically: it
//! reconciles pending starts, prunes `Slots` whose child died
//! (recording a [`SlotTombstone`] and a `warn!` lifecycle event with
//! the per-id flap count — every death logs), and re-probes the
//! health URL of each live `Running` `Slot`, flagging `stalled`
//! after consecutive probe failures without killing anything.
//! Tombstones are a bounded in-memory ring (see
//! [`SlotScheduler::tombstones`]); a successful (re)load removes the
//! id's tombstone (live wins). Only deaths of a `Slot` that WAS live
//! are tombstoned — load failures never inserted a live `Slot` and
//! stay breaker-only business, and deliberate stops (explicit
//! `unload`, LRU eviction, shutdown) are operator/capacity actions,
//! not deaths. See `docs/NOTES.md` (S-05).

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use strixd_core::budget::{WATCHDOG_PROBE_TIMEOUT, lifecycle_timeout_s};
use strixd_core::host_guard::{
    HostGuardAssessment, HostGuardPolicy, HostGuardSnapshot, HostGuardStatus,
};
use strixd_core::{
    ContextEnvelope, Engine, ExecutionMode, MemoryBudget, Recipe, Slot, SlotBreakerState,
    SlotState, SlotTombstone, Tune, assess_context_envelope, effective_kv_mib_per_1k, kv_bytes_for,
};
use tracing::{info, warn};

use crate::adapters::{EngineAdapter, LaunchComponents, LaunchRequest};
use crate::error::RuntimeError;
use crate::supervisor::{SlotLaunch, SlotLogSnapshot, SlotSupervisor};

/// Factory producing a fresh boxed `EngineAdapter` for an `Engine`.
///
/// Each `SlotSupervisor` owns its adapter, so every load needs a new
/// boxed adapter. Adapters are `'static` structs, so
/// `Box<dyn EngineAdapter>` is sufficient. Production callers pass
/// `Arc::new(|engine| crate::adapter_for(engine))`; tests pass a
/// factory returning a fake adapter.
pub type AdapterFactory = Arc<dyn Fn(Engine) -> Box<dyn EngineAdapter> + Send + Sync>;

/// Base crash-loop backoff after the first consecutive load failure
/// (S-03): 30s — 10% of one default 300s health window, long enough
/// that fast spawn/early-exit crash loops cannot spawn at request
/// cadence, short enough that a transient fault half-opens within a
/// minute. See `docs/NOTES.md` (S-03).
const CRASH_LOOP_BASE_BACKOFF_MS: i64 = 30_000;
/// Cap for the exponential crash-loop backoff (S-03): 300s, exactly
/// one default health-timeout window.
const CRASH_LOOP_MAX_BACKOFF_MS: i64 = 300_000;
/// Consecutive spawn/health failures after which a `Slot` id is
/// parked (S-03): no automatic retry until operator reset
/// (`pin`/`unload`). Backoff sequence before parking:
/// 30s, 60s, 120s, 240s, then park on the 5th failure.
const CRASH_LOOP_PARK_AFTER: u32 = 5;
/// `retry_after_secs` reported while parked (S-03): the backoff cap
/// as a recheck hint. Parking is terminal until reset (unlike the
/// backoff phase it never half-opens on its own), so this is NOT an
/// auto-recovery promise — it bounds how long clients should wait
/// before re-asking (and being refused again, or succeeding once an
/// operator reset the breaker).
const CRASH_LOOP_PARKED_RETRY_AFTER_SECS: u64 = 300;
/// Maximum retained [`SlotTombstone`] records (S-05): a bounded
/// FIFO ring — the 65th death evicts the oldest tombstone.
pub const SLOT_TOMBSTONE_RING_CAPACITY: usize = 64;
/// Consecutive failed watchdog health probes after which a live
/// `Running` `Slot` is flagged `stalled` (S-05). The `Slot` is
/// reported only — never killed, never dispatch-gated on this flag.
/// The strike count is watchdog policy and stays here; the probe
/// timeout itself is a lifecycle budget (S-06,
/// `strixd_core::budget::WATCHDOG_PROBE_TIMEOUT`): short enough
/// that a hung-but-accepting `Engine` cannot wedge the tick
/// (probes run sequentially over the few live `Slot`s).
const STALL_PROBE_FAILURE_THRESHOLD: u32 = 3;

/// Per-`Slot` crash-loop breaker state (S-03), keyed by slot id
/// outside the live-`Slot` map: a failed confirmed-cleanup load
/// leaves no live `Slot` to hang the counter on.
#[derive(Debug, Clone, Copy)]
struct CrashLoopState {
    /// Consecutive spawn/health load failures since last success
    /// or operator reset.
    failures: u32,
    /// Caller-supplied `now_ms` of the most recent failure.
    last_failure_ms: i64,
}

/// Everything needed to (re)launch one `Slot` (S-27 rollback):
/// captured at registration so a failed replacement can respawn the
/// previous working configuration.
#[derive(Debug, Clone)]
struct LaunchSpec {
    slot_id: String,
    recipe: Recipe,
    tune: Tune,
    model_path: PathBuf,
    components: LaunchComponents,
    host: String,
    port: u16,
    mode: ExecutionMode,
    image: Option<String>,
    health_timeout: Duration,
    health_interval: Duration,
    /// Pin state captured for rollback preservation.
    pinned: bool,
    /// Eviction priority captured for rollback preservation
    /// (S-31): lower evicts first.
    priority: i64,
}

#[allow(clippy::too_many_arguments)]
fn make_launch_spec(
    slot_id: &str,
    recipe: &Recipe,
    tune: &Tune,
    model_path: &std::path::Path,
    components: LaunchComponents,
    host: &str,
    port: u16,
    mode: ExecutionMode,
    image: Option<&str>,
    health_timeout: Duration,
    health_interval: Duration,
    priority: i64,
) -> LaunchSpec {
    LaunchSpec {
        slot_id: slot_id.to_string(),
        recipe: recipe.clone(),
        tune: tune.clone(),
        model_path: model_path.to_path_buf(),
        components,
        host: host.to_string(),
        port,
        mode,
        image: image.map(ToString::to_string),
        health_timeout,
        health_interval,
        pinned: false,
        priority,
    }
}

/// One loaded `Slot` plus the supervisor running its child process.
struct ManagedSlot {
    slot: Slot,
    /// Effective `Tune` this `Slot` was launched with (S-26/S-27).
    /// A later load whose effective tune changes a restart-class key
    /// restarts the `Slot`; a change limited to `enable_thinking`
    /// updates this record without restarting (reserved toggle, not
    /// yet consumed by engine argv).
    tune: Tune,
    /// Eviction priority tier (S-31): lower evicts first under
    /// memory pressure; captured from the Assignment at load
    /// and preserved across rollback via [`LaunchSpec`].
    priority: i64,
    /// The live supervisor once startup finalized. `None` while a
    /// detached starter thread owns startup/operation (the
    /// supervisor is `!Send` and never crosses threads; controls
    /// for such slots route through the starter-owned command
    /// channel below — see `control`).
    supervisor: Option<SlotSupervisor>,
    /// Startup in flight (watermark): the detached starter task owns
    /// the real supervisor until it finalizes this record.
    pending: bool,
    /// Deferred stop acknowledgement for a pending starter whose
    /// cleanup was scheduled off the worker's blocking path (S-59
    /// lineup converge). The reservation stays owned until the ack
    /// confirms termination (or the starter confirms cleanup).
    deferred_unload: Option<std::sync::mpsc::Receiver<bool>>,
    /// Completion of the detached starter task (Some while pending):
    /// yields `(start result, finalized supervisor-backing outcome)`.
    /// Draining it (see `reconcile_pending`) installs the real
    /// supervisor even if the original `ensure_loaded` caller cancelled.
    completion: Option<tokio::sync::oneshot::Receiver<StartOutcome>>,
    /// Cooperative startup cancellation flag handed to the starter's
    /// `SlotLaunch` (#239): layout/shutdown paths latch it so a
    /// pending starter kills/reaps its child instead of waiting out
    /// the health budget.
    startup_cancel: Option<Arc<AtomicBool>>,
    /// Command channel to a starter-owned supervisor (Some while
    /// the starter thread owns the Slot's whole lifecycle).
    control: Option<std::sync::mpsc::Sender<SlotControl>>,
    /// In-flight requests currently served by this Slot.
    users: u32,
    /// Caller-supplied `now_ms` of the `ensure_loaded` call that
    /// spawned this record (S-03): the detached-completion paths
    /// (`reconcile_pending`) have no caller clock of their own, so
    /// breaker stamps derive from the spawning call's `now_ms`
    /// plus the attempt's real elapsed time (see
    /// `started_instant`) — the failure COMPLETION time, never the
    /// attempt start. Stamping the start would let a 300s health
    /// timeout consume every pre-park backoff before the first
    /// retry could even be attempted (review defect 1).
    started_at_ms: i64,
    /// Load-completion stamp for idle-age measurement (S-31):
    /// set at registration to the load-start stamp, then to
    /// the real completion time in `apply_start_outcome`.
    ready_at_ms: i64,
    /// Load-entry monotonic baseline (S-31 review): captured
    /// before victim eviction so readiness never predates the
    /// eviction stops the load itself performed.
    load_baseline_instant: Instant,
    /// Last release-to-idle stamp (S-31 review): set when the
    /// in-use count drops to zero; idle age measures from the
    /// release of the last in-flight request, not its start.
    idle_since_ms: i64,
    /// Real monotonic start of this spawn attempt (S-03):
    /// completion stamp = `started_at_ms + started_instant.elapsed()`.
    started_instant: Instant,
    /// Live `Slot` snapshots from the starter-owned supervisor
    /// (S-04): drained in `reconcile_pending` so `Starting`/
    /// `Warming` are observable while startup is still pending.
    state_rx: Option<std::sync::mpsc::Receiver<Slot>>,
    /// Health URL captured at registration (S-05): the watchdog
    /// re-probes it for live `Running` `Slot`s. `None` only for
    /// records that never went through registration (none today).
    health_url: Option<String>,
    /// Consecutive failed watchdog probes (S-05); at/above
    /// [`STALL_PROBE_FAILURE_THRESHOLD`] the `Slot` reports
    /// `stalled`. Reset by any successful probe.
    probe_failures: u32,
    /// Launch arguments of this record, used as the rollback source
    /// when a replacement fails startup (S-27).
    launch: LaunchSpec,
    /// For a replacement pending record: the previous working launch
    /// to respawn if this replacement fails startup.
    rollback: Option<LaunchSpec>,
    /// For a rolled-back record: the failing replacement tune. A
    /// repeat request for this same restart-class tune reuses the
    /// restored working slot instead of reapplying the failure.
    rejected_tune: Option<Tune>,
    /// Extra capacity reserved while a replacement is pending so a
    /// rollback can be respawned without overcommitting the budget
    /// (S-27 review). Released when the replacement settles.
    held_reserve_bytes: u64,
    /// LRU victims evicted for this pending load (MB-06 transactional
    /// hot-load): restored on post-spawn failure so a failed load never
    /// leaves previously working Slots evicted.
    evicted_victims: Vec<LaunchSpec>,
    /// True when this record was spawned by the rollback/victim-restore
    /// path (no gateway waiter owns its startup completion), so the
    /// gateway persists the replacement PID/row when it becomes Running.
    restored: bool,
}

/// Commands understood by a starter-owned Slot thread.
enum SlotControl {
    /// Stop the child (SIGTERM->SIGKILL confirmed); ack when done.
    Stop { ack: std::sync::mpsc::Sender<bool> },
    /// Poll liveness via the owned supervisor; ack with result
    /// (S-05: exit info rides along for the tombstone).
    Poll {
        ack: std::sync::mpsc::Sender<SlotPoll>,
    },
    /// Snapshot the supervisor log ring; ack with lines + sequence head.
    Logs {
        ack: std::sync::mpsc::Sender<SlotLogSnapshot>,
    },
}

/// Liveness poll result from a `Slot`'s owning supervisor (S-05).
#[derive(Debug, Clone)]
struct SlotPoll {
    running: bool,
    exit_code: Option<i32>,
    exit_signal: Option<i32>,
    exit_status: Option<String>,
    /// The starter thread/control channel is gone, so the child
    /// exit is unconfirmed (never silently treated as clean).
    starter_gone: bool,
}

impl SlotPoll {
    /// Fail-safe poll (timeout/unavailable owner): assume running
    /// so a maybe-live `Slot` is never pruned on a guess.
    fn assume_running() -> Self {
        Self {
            running: true,
            exit_code: None,
            exit_signal: None,
            exit_status: None,
            starter_gone: false,
        }
    }
}

/// Outcome handed back by a detached starter thread. The
/// supervisor itself NEVER travels back (it is `!Send` and stays
/// confined to the starter thread for the Slot's whole life — the
/// same confinement `SchedulerBackend` uses in the gateway): only
/// `Send` status + a slot snapshot cross back. On the
/// confirmed-cleanup path the starter drops its supervisor inside
/// the thread after the child is stopped/reaped.
struct StartOutcome {
    result: Result<(), RuntimeError>,
    slot: Slot,
}

/// Synchronous portion of a load (S-29): the preflight gates
/// (budget, crash-loop breaker, launch validation), any LRU
/// eviction stops, and the pending-reservation registration all
/// ran — only the detached starter's spawn/health wait remains
/// outstanding for the `Pending`/`JoinPending` outcomes.
#[derive(Debug, Clone)]
pub enum BeginLoad {
    /// An existing live `Slot` for the id (already-loaded
    /// idempotent path; `last_used` stamped). May be a retained
    /// `Failed` reservation under the legacy reuse semantics —
    /// dispatch callers apply [`SlotScheduler::is_ready_for_dispatch`].
    Ready(Slot),
    /// This call registered the pending reservation and spawned
    /// the detached starter; completion is observed via
    /// [`SlotScheduler::poll_pending_outcome`] / reconcile paths.
    Pending,
    /// A starter from an earlier (possibly cancelled) call is
    /// still in flight for this id; this call joined it without
    /// building or spawning anything.
    JoinPending,
}

/// One `Slot` an admission plan would evict, in eviction order:
/// priority tier ascending first (S-31: lower evicts first),
/// then least-recently-used (`last_used_at_unix_ms` ascending),
/// slot-id tie-break — the order `ensure_loaded` evicts in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvictionCandidate {
    /// Identifier of the evictable `Slot`.
    pub slot_id: String,
    /// Estimated unified-RAM bytes the eviction would reclaim.
    pub estimated_ram_bytes: u64,
    /// `last_used_at_unix_ms` the LRU ordering is based on.
    pub last_used_at_unix_ms: i64,
    /// Eviction priority tier the ordering is based on (S-31).
    pub priority: i64,
}

/// Pure dry-run answer to "would a new `Slot` for this `Recipe`
/// fit, and what would be evicted?" (S-19), produced by
/// [`SlotScheduler::plan_load`] from the same evaluation core
/// `ensure_loaded` gates on, so the victim sequence cannot drift.
///
/// Accounting is over the retained `Slot` map as-is: `used_bytes`
/// partitions into `protected_bytes` (pinned, in-use, or pending
/// `Slots`) plus the evictable candidates. The effective need is
/// `need_bytes + headroom_bytes` (saturating); the load fits iff
/// the effective need is at most `allocatable_bytes -
/// protected_bytes` (everything evictable reclaimed), equivalently
/// iff evicting the listed prefix brings `used_bytes` low enough.
/// `shortfall_bytes` is `effective_need - (allocatable -
/// protected)`, saturating: `0` exactly when `fits` is true.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionPlan {
    /// Whether a new `Slot` for the `Recipe` would be admitted
    /// under the `Memory Budget` (launch-build and crash-loop
    /// gates are separate `ensure_loaded` refusals; see
    /// [`SlotScheduler::plan_load`]).
    pub fits: bool,
    /// Raw estimated unified-RAM bytes of the `Recipe` (before
    /// headroom).
    pub need_bytes: u64,
    /// Configured admission headroom added to `need_bytes`
    /// (saturating) for the fits/eviction arithmetic; default 0.
    pub headroom_bytes: u64,
    /// Effective allocatable ceiling: configured `Memory Budget`
    /// capped by the injected live host pool when known (S-02).
    pub allocatable_bytes: u64,
    /// Estimated bytes accounted to retained `Slots` (a dead but
    /// not-yet-pruned `Slot` still counts until the next mutating
    /// entry point prunes it).
    pub used_bytes: u64,
    /// Bytes that can never be evicted: pinned `Slots` plus
    /// in-use (`users > 0`) and pending `Slots`.
    pub protected_bytes: u64,
    /// Eviction victims in the exact order `ensure_loaded` would
    /// evict them over the same retained map ensure evaluates
    /// after its entry prune (dead-unpruned slots count until
    /// pruned): the minimal LRU prefix that makes room when
    /// `fits` is true, or *all* evictable `Slots` (the maximum
    /// reclaimable evidence) when it is false.
    pub evictable_lru: Vec<EvictionCandidate>,
    /// Bytes still missing after evicting every evictable `Slot`;
    /// `0` when `fits` is true.
    pub shortfall_bytes: u64,
}

/// Retained-map capacity figures after S-32 live reconciliation:
/// the allocatable ceiling capped by the live pool, used bytes
/// raised to live usage, and live excess over slot estimates
/// reported both inside `protected` and separately as
/// `unattributed` so eviction/restore can carry the pressure
/// across map mutations.
#[derive(Debug, Clone, Copy)]
struct LiveAdjustedCapacity {
    allocatable: u64,
    used: u64,
    protected: u64,
    unattributed: u64,
}

/// Internal snapshot of one admission evaluation (S-19): the single
/// computation behind both [`SlotScheduler::plan_load`] and the
/// `ensure_loaded` budget gate, so plan and gate can never drift.
/// `evictable_lru` here is the FULL ordered candidate list; the
/// public plan truncates it to the minimal victim prefix when the
/// load fits.
#[derive(Debug, Clone)]
struct AdmissionEvaluation {
    need_bytes: u64,
    headroom_bytes: u64,
    effective_need_bytes: u64,
    allocatable_bytes: u64,
    used_bytes: u64,
    protected_bytes: u64,
    /// Live footprint usage above the retained `Slot` estimates at
    /// evaluation time (S-32). Counted as protected and carried into
    /// eviction/deferred-restore capacity checks so live pressure is
    /// never silently dropped after the evaluation snapshot.
    unattributed_bytes: u64,
    evictable_bytes: u64,
    evictable_lru: Vec<EvictionCandidate>,
    fits: bool,
    shortfall_bytes: u64,
}

impl AdmissionEvaluation {
    /// The evidenced refusal for this evaluation (S-19): raw need,
    /// the S-02-capped ceiling, retained used bytes, and the
    /// protected/evictable/shortfall split at evaluation time.
    fn budget_exceeded(&self) -> RuntimeError {
        RuntimeError::BudgetExceeded {
            needed_bytes: self.need_bytes,
            allocatable_bytes: self.allocatable_bytes,
            used_bytes: self.used_bytes,
            protected_bytes: self.protected_bytes,
            evictable_bytes: self.evictable_bytes,
            shortfall_bytes: self.shortfall_bytes,
        }
    }

    /// Minimal LRU victim prefix `ensure_loaded` would evict to
    /// make the effective need fit (mirrors the eviction loop's
    /// stop condition against a shrinking used total); all
    /// candidates when the load cannot fit even after evicting
    /// every evictable `Slot`.
    fn victim_prefix(&self) -> Vec<EvictionCandidate> {
        if !self.fits {
            return self.evictable_lru.clone();
        }
        let mut remaining_used = self.used_bytes;
        let mut prefix = Vec::new();
        for candidate in &self.evictable_lru {
            if self.effective_need_bytes <= self.allocatable_bytes.saturating_sub(remaining_used) {
                break;
            }
            prefix.push(candidate.clone());
            remaining_used = remaining_used.saturating_sub(candidate.estimated_ram_bytes);
        }
        prefix
    }

    /// Public dry-run view of this evaluation.
    fn into_plan(self) -> AdmissionPlan {
        let evictable_lru = self.victim_prefix();
        AdmissionPlan {
            fits: self.fits,
            need_bytes: self.need_bytes,
            headroom_bytes: self.headroom_bytes,
            allocatable_bytes: self.allocatable_bytes,
            used_bytes: self.used_bytes,
            protected_bytes: self.protected_bytes,
            evictable_lru,
            shortfall_bytes: self.shortfall_bytes,
        }
    }
}

/// Enforces a [`MemoryBudget`] across concurrent `Slots` with LRU
/// eviction of idle unpinned `Slots` and pin protection.
/// Default eviction priority tier (S-31) for Assignments that
/// carry no explicit `Assignment.priority`.
pub const DEFAULT_SLOT_PRIORITY: i64 = 50;

/// Live GPU memory footprint from sysfs telemetry (S-32): the
/// reconciled used/total pair the admission gate tightens
/// against when slot estimates understate reality.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveFootprint {
    pub used_bytes: u64,
    pub total_bytes: u64,
}

/// Injected live-footprint probe (S-32): called once per
/// admission evaluation / fit assessment. `None` = counters
/// unavailable (unknown) — behaviour stays estimate-only and
/// the assessor reports `Unknown`, never `Fits`.
pub type LiveProbe = Arc<dyn Fn() -> Option<LiveFootprint> + Send + Sync>;

/// Injected live host-guard probe (MB-08): called on each admission,
/// fit assessment and memory-status evaluation so thresholds track
/// the host's current `MemFree - CmaFree` and order-9 buddy blocks
/// after other Slots load or free memory. Returning a snapshot with
/// unknown counters keeps the guard inert (unknown never refuses).
pub type HostGuardProbe = Arc<dyn Fn() -> HostGuardSnapshot + Send + Sync>;

/// Advisory fit verdict for one `Recipe` (S-32 picker surface).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitVerdict {
    Fits,
    Tight,
    Exceeds,
    Unknown,
}

impl FitVerdict {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fits => "fits",
            Self::Tight => "tight",
            Self::Exceeds => "exceeds",
            Self::Unknown => "unknown",
        }
    }
}

/// Read-only fit assessment for one `Recipe` (S-32): never
/// mutates scheduler state and never evicts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FitAssessment {
    pub recipe_id: String,
    pub verdict: FitVerdict,
    pub reason: String,
    pub need_bytes: u64,
    /// Bytes free for this recipe after protected usage (live-
    /// tightened when a probe is present); `None` when unknown.
    pub free_bytes: Option<u64>,
    pub allocatable_bytes: u64,
    /// Context/KV-envelope advisory (S-36) for the recipe's
    /// declared `context_assumption` (not any tune's context —
    /// the load path warns on the effective tune via
    /// `assess_context`, so the two can legitimately differ);
    /// `None` when no assumption is declared (the doctor/load
    /// warn paths carry the missing-assumption warning).
    pub context_advisory: Option<ContextEnvelope>,
    /// Provenance of the recipe's `estimated_ram_gib` (PB-02/MB-06):
    /// lets the UI distinguish measured footprints from estimates.
    pub memory_source: strixd_core::FootprintSource,
    /// ISO date the footprint was measured at, when declared.
    pub measured_on: Option<String>,
    /// Demand-mapped KV bytes derived from the declared
    /// `context_assumption` at the effective KV rate (recipe override
    /// else the coarse fallback), clamped to `need_bytes`; `None`
    /// without an assumption. Feeds `FitSessions` session accounting.
    pub demand_bytes: Option<u64>,
    /// Declared `memory.context_assumption` used for the KV budget.
    pub context_assumption: Option<u64>,
    /// Effective KV-cache rate (MiB per 1K tokens) used by the fit
    /// math: recipe override else the labelled fallback.
    pub kv_mib_per_1k_tokens: u64,
}

/// Result of [`SlotScheduler::schedule_pending_unload`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingUnloadSchedule {
    /// Stop queued; poll [`SlotScheduler::poll_pending_unloads`].
    Scheduled,
    /// Cleanup was already scheduled for this pending starter.
    AlreadyScheduled,
    /// The slot exists but is not pending (use the normal unload).
    NotPending,
    /// No slot with this id.
    NotLoaded,
}

/// One completion event from [`SlotScheduler::poll_pending_unloads`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingUnloadEvent {
    /// Termination confirmed and the reservation removed.
    Confirmed { slot_id: String },
    /// Stop could not be confirmed; the reservation is retained.
    Failed { slot_id: String, detail: String },
}

pub struct SlotScheduler {
    budget: MemoryBudget,
    factory: AdapterFactory,
    slots: Vec<ManagedSlot>,
    /// Live host pool in bytes for the S-02 capped ceiling:
    /// `Some(pool)` caps the configured allocatable ceiling at
    /// `min(configured, pool)`; `None` (unknown) leaves the
    /// configured ceiling unchanged.
    live_pool_bytes: Option<u64>,
    /// Host RAM in `GiB` for `min_host_ram_gib` enforcement:
    /// `Some(gib)` refuses loads whose recipe minimum exceeds
    /// it; `None` (unknown) skips enforcement.
    host_ram_gib: Option<u64>,
    /// Admission headroom in bytes (S-19): reserved on top of each
    /// new `Slot`'s estimated need for the fits/eviction
    /// arithmetic (saturating). Default 0; set at construction
    /// via [`SlotScheduler::with_headroom_bytes`] (the gateway
    /// does not wire it yet — a later settings seam).
    headroom_bytes: u64,
    /// Idle-slot TTL (S-31): unpinned, unused, non-pending
    /// `Running` Slots idle longer than this are evicted on the
    /// watchdog tick. `Duration::ZERO` (default) disables.
    idle_ttl: Duration,
    /// Injected live-footprint probe (S-32); `None` = no live
    /// reconciliation (estimate-only admission, assessor
    /// reports `Unknown`).
    live_probe: Option<LiveProbe>,
    /// Host memory guard snapshot (MB-08): `MemFree - CmaFree` and
    /// order-9 buddy blocks injected by the gateway from
    /// `strixd_sysfs::HostMemory`. `None` keeps estimate-only
    /// admission (unknown counters never refuse).
    host_guard: Option<HostGuardSnapshot>,
    /// Optional live probe (MB-08): when set, read on every guard
    /// evaluation instead of the static boot snapshot above.
    host_guard_probe: Option<HostGuardProbe>,
    /// Guard thresholds (default 4 GiB reserve, 512 MiB block margin).
    host_guard_policy: HostGuardPolicy,
    /// Crash-loop breaker state per slot id (S-03), in-memory only.
    /// Keyed by the same stable slot id `ensure_loaded` receives
    /// (the gateway derives it injectively from the route alias),
    /// so retries for one alias share one counter.
    crash_loops: HashMap<String, CrashLoopState>,
    /// Bounded tombstone ring (S-05), oldest first, in-memory only
    /// (v1 persistence seam: a restart starts with an empty ring).
    tombstones: VecDeque<SlotTombstone>,
    /// Consecutive recorded deaths per slot id (S-05 flap count):
    /// incremented per tombstoned death, reset only by operator
    /// `pin` (on success) / `unload` (a successful reload removes
    /// the tombstone record itself, not this count; the gateway's
    /// state-restoration pin does not reset it either).
    flap_counts: HashMap<String, u32>,
    /// Tombstones recorded since the consumer last acked a sweep
    /// (S-05 review M-3): incremented on EVERY recorded death,
    /// whichever path discovered it (tick or any entry-point
    /// prune), so the gateway worker can sweep persisted rows on
    /// its next tick for deaths discovered off-tick too.
    tombstones_unacked: u64,
    /// Deaths recorded since the last bus drain (S-41 review):
    /// every tombstone insertion queues here so deaths
    /// discovered outside the watchdog tick still publish.
    pending_tombstones: VecDeque<SlotTombstone>,
    /// Idle-TTL evictions since the consumer last acked a sweep
    /// (S-31 review): the gateway persistence sweep keys off
    /// this exactly like tombstones, so TTL removals do not
    /// leave stale `running` rows behind.
    evictions_unacked: u64,
    /// Watchdog health-probe client (S-05), bounded per request
    /// like the supervisor's health client.
    health_client: reqwest::Client,
    /// Watchdog probe timeout (S-05); sanitized nonzero.
    probe_timeout: Duration,
    /// Evicted LRU victims that could not be restored immediately
    /// after a retained-child load failure because the retained
    /// child still occupies the budget (MB-06 transactional load).
    /// Retried whenever capacity frees (slot removals/prunes) so
    /// victims are never silently lost while their slot ids remain
    /// unreclaimed.
    deferred_evicted_victims: Vec<LaunchSpec>,
    /// Shutdown latch (MB-06 review): set before draining/stopping
    /// slots so victim restoration/rollback never spawns a new Engine
    /// after shutdown captured its slot snapshot.
    shutting_down: bool,
    /// Successful restored/rollback starts not owned by a gateway
    /// waiter, drained by the gateway worker to persist fresh rows.
    restored_completions: Vec<Slot>,
    /// Optional completion wake (S-29): the detached starter
    /// thread best-effort `try_send`s on this channel after
    /// parking its outcome, so a caller looping on commands (the
    /// gateway worker) wakes immediately instead of waiting for
    /// its next tick to reconcile. Fire-and-forget: a full or
    /// closed channel drops the wake (reconcile on later entry
    /// points still applies the buffered outcome).
    completion_wake: Option<tokio::sync::mpsc::Sender<()>>,
    /// Resolved optional recipe component paths keyed by recipe id
    /// (drafter/vision/overlays). Populated by boot catalog wiring;
    /// empty means launches have no resolved components.
    component_paths: HashMap<String, LaunchComponents>,
}

/// Demand-mapped KV bytes for `FitSessions`: the declared
/// `context_assumption` at the effective KV rate for the recipe,
/// clamped to the slot estimate. `None` without a context assumption.
fn recipe_demand_bytes(recipe: &Recipe, need: u64) -> Option<u64> {
    recipe.memory.context_assumption.map(|assumption| {
        kv_bytes_for(assumption, effective_kv_mib_per_1k(&recipe.memory, 0)).min(need)
    })
}

impl SlotScheduler {
    /// Creates an empty scheduler accounting against `budget`, using
    /// `factory` to build one adapter (and supervisor) per new `Slot`.
    ///
    /// No host-memory snapshot is injected: the configured
    /// `Memory Budget` ceiling stands unchanged and
    /// `min_host_ram_gib` is not enforced (S-02 unknown-host
    /// semantics). Prefer [`SlotScheduler::with_host_memory`]
    /// when the caller can read the live host counters.
    #[must_use]
    pub fn new(budget: MemoryBudget, factory: AdapterFactory) -> Self {
        Self::with_host_memory(budget, factory, None, None)
    }

    /// Creates a scheduler with an injected host-memory snapshot
    /// (S-02), taken once at construction — host RAM does not
    /// change at runtime, and the `cgroup` limit is a boot-time
    /// property of the service.
    ///
    /// `live_pool_bytes` caps the effective ceiling via
    /// [`MemoryBudget::allocatable_capped`]; `host_ram_gib` is
    /// the host size `Recipe.memory.min_host_ram_gib` is checked
    /// against before any adapter build or eviction. Either may
    /// be `None` for unknown (ceiling unchanged / enforcement
    /// skipped — never treated as 0); `Some(0)` is sanitized to
    /// `None` for the same reason. Production callers derive
    /// both from one `strixd_sysfs::HostMemory` read
    /// (`live_pool_bytes()` / `host_ram_gib()`); the scheduler
    /// itself stays sysfs-free.
    #[must_use]
    pub fn with_host_memory(
        budget: MemoryBudget,
        factory: AdapterFactory,
        live_pool_bytes: Option<u64>,
        host_ram_gib: Option<u64>,
    ) -> Self {
        Self {
            budget,
            factory,
            slots: Vec::new(),
            live_pool_bytes: live_pool_bytes.filter(|value| *value > 0),
            host_ram_gib: host_ram_gib.filter(|value| *value > 0),
            headroom_bytes: 0,
            idle_ttl: Duration::ZERO,
            live_probe: None,
            host_guard: None,
            host_guard_probe: None,
            host_guard_policy: HostGuardPolicy::default(),
            crash_loops: HashMap::new(),
            tombstones: VecDeque::new(),
            flap_counts: HashMap::new(),
            tombstones_unacked: 0,
            pending_tombstones: VecDeque::new(),
            evictions_unacked: 0,
            health_client: reqwest::Client::builder()
                .timeout(WATCHDOG_PROBE_TIMEOUT)
                .connect_timeout(WATCHDOG_PROBE_TIMEOUT)
                .build()
                .expect("watchdog health client build (bounded timeouts are required)"),
            probe_timeout: WATCHDOG_PROBE_TIMEOUT,
            deferred_evicted_victims: Vec::new(),
            shutting_down: false,
            restored_completions: Vec::new(),
            completion_wake: None,
            component_paths: HashMap::new(),
        }
    }

    /// Installs resolved optional `Recipe` component paths keyed by
    /// recipe id (boot catalog wiring). Components are attached to
    /// every `LaunchRequest` built for that recipe.
    pub fn set_component_paths(&mut self, component_paths: HashMap<String, LaunchComponents>) {
        self.component_paths = component_paths;
    }

    /// Registers a best-effort wake fired by detached starter
    /// threads when a load outcome is parked (S-29). The gateway
    /// worker sets this once at construction and selects on the
    /// receiving end alongside its command channel; direct
    /// scheduler callers that simply await `ensure_loaded` never
    /// need it.
    pub fn set_completion_wake(&mut self, wake: tokio::sync::mpsc::Sender<()>) {
        self.completion_wake = Some(wake);
    }

    /// Latches shutdown before the gateway drains/stops slots: victim
    /// restoration and rollback spawns become no-ops so no new Engine
    /// can start after the shutdown snapshot.
    pub fn begin_shutdown(&mut self) {
        self.shutting_down = true;
    }

    /// Whether any detached starter is still in flight.
    #[must_use]
    pub fn has_pending_loads(&self) -> bool {
        self.slots.iter().any(|managed| managed.pending)
    }

    /// Requests cooperative cancellation of every in-flight starter
    /// (#239): each starter's `start()` kills/reaps its child and
    /// returns promptly instead of waiting out the health budget.
    /// Returns how many pending loads were signalled.
    pub fn cancel_pending_loads(&mut self) -> usize {
        let mut signalled = 0;
        for managed in &mut self.slots {
            if !managed.pending {
                continue;
            }
            if let Some(flag) = &managed.startup_cancel
                && !flag.swap(true, Ordering::Relaxed)
            {
                signalled += 1;
            }
        }
        signalled
    }

    /// Requests cooperative cancellation of one in-flight starter.
    pub fn cancel_pending_load(&mut self, slot_id: &str) -> bool {
        let Some(managed) = self
            .slots
            .iter_mut()
            .find(|managed| managed.slot.id == slot_id)
        else {
            return false;
        };
        if !managed.pending {
            return false;
        }
        managed
            .startup_cancel
            .as_ref()
            .is_some_and(|flag| !flag.swap(true, Ordering::Relaxed))
    }

    /// Drains completed restored/rollback slots so the gateway can
    /// persist their fresh PID/state rows.
    #[must_use]
    pub fn take_restored_completions(&mut self) -> Vec<Slot> {
        std::mem::take(&mut self.restored_completions)
    }

    /// Estimated unified-RAM bytes a `Recipe` with `ram_gib` needs.
    ///
    /// Equivalent to the free [`estimated_bytes`] helper.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidLaunch`] when `ram_gib` is not
    /// positive and finite, rounds to zero bytes, or overflows `u64`.
    pub fn estimated_bytes(ram_gib: f64) -> Result<u64, RuntimeError> {
        crate::scheduler::estimated_bytes(ram_gib)
    }

    /// Effective unified-RAM ceiling for active `Slots`: the
    /// configured `MemoryBudget::allocatable_bytes()` capped by
    /// the injected live host pool when known (S-02) —
    /// `min(config_allocatable, live_pool)`, unchanged when the
    /// pool is unknown.
    #[must_use]
    pub const fn allocatable(&self) -> u64 {
        self.budget.allocatable_capped(self.live_pool_bytes)
    }

    /// Injected live host pool in bytes, or `None` when unknown.
    #[must_use]
    pub const fn live_pool_bytes(&self) -> Option<u64> {
        self.live_pool_bytes
    }

    /// Configured unified-RAM budget (S-02 ceiling/reserve).
    #[must_use]
    pub const fn budget(&self) -> MemoryBudget {
        self.budget
    }

    /// Current live footprint snapshot from the injected probe
    /// (S-32), or `None` when counters are unavailable.
    #[must_use]
    pub fn current_footprint(&self) -> Option<LiveFootprint> {
        self.live_footprint()
    }

    /// Injected host RAM in `GiB` for `min_host_ram_gib`
    /// enforcement, or `None` when unknown (enforcement skipped).
    #[must_use]
    pub const fn host_ram_gib(&self) -> Option<u64> {
        self.host_ram_gib
    }

    /// Builder: sets the admission headroom in bytes (S-19) —
    /// reserved on top of each new `Slot`'s estimated need in
    /// both [`Self::plan_load`] and the `ensure_loaded` gate
    /// (saturating arithmetic). Default 0 (no headroom). The
    /// gateway does not wire this yet (later settings seam); the
    /// scheduler field is the seam.
    #[must_use]
    pub fn with_headroom_bytes(mut self, headroom_bytes: u64) -> Self {
        self.headroom_bytes = headroom_bytes;
        self
    }

    /// Sets the admission headroom in bytes (S-19); see
    /// [`Self::with_headroom_bytes`].
    pub fn set_headroom_bytes(&mut self, headroom_bytes: u64) {
        self.headroom_bytes = headroom_bytes;
    }

    /// Builder: sets the idle-slot TTL (S-31) — unpinned,
    /// unused, non-pending `Running` Slots idle longer than
    /// this are evicted on the watchdog tick. Default zero
    /// (disabled); the gateway wires `idle_ttl_secs` config.
    #[must_use]
    pub fn with_idle_ttl(mut self, idle_ttl: Duration) -> Self {
        self.idle_ttl = idle_ttl;
        self
    }

    /// Configured idle-slot TTL (S-31); zero = disabled.
    #[must_use]
    pub const fn idle_ttl(&self) -> Duration {
        self.idle_ttl
    }

    /// Builder: injects the live-footprint probe (S-32). The
    /// probe is consulted once per admission evaluation and
    /// per fit assessment; returning `None` leaves admission
    /// behaviour identical to estimate-only.
    #[must_use]
    pub fn with_live_probe(mut self, probe: LiveProbe) -> Self {
        self.live_probe = Some(probe);
        self
    }

    /// Current live footprint from the injected probe, if any
    /// (S-32). `None` = counters unavailable (unknown).
    fn live_footprint(&self) -> Option<LiveFootprint> {
        self.live_probe.as_ref().and_then(|probe| probe())
    }

    /// Builder: injects host memory guard counters (MB-08). A
    /// snapshot with unknown counters never refuses; a measured
    /// shortfall refuses admission with
    /// [`RuntimeError::HostMemoryGuard`].
    #[must_use]
    pub fn with_host_guard(mut self, snapshot: Option<HostGuardSnapshot>) -> Self {
        self.host_guard = snapshot;
        self
    }

    /// Builder: injects a live host-guard probe (MB-08). When set,
    /// it is read on every admission, fit and status evaluation
    /// instead of the static snapshot from [`Self::with_host_guard`]
    /// (the snapshot then only serves tests/callers without a probe).
    #[must_use]
    pub fn with_host_guard_probe(mut self, probe: Option<HostGuardProbe>) -> Self {
        self.host_guard_probe = probe;
        self
    }

    /// Builder: overrides host guard thresholds (default 4 GiB
    /// reserve and 512 MiB contiguous-block margin).
    #[must_use]
    pub fn with_host_guard_policy(mut self, policy: HostGuardPolicy) -> Self {
        self.host_guard_policy = policy;
        self
    }

    /// Configured host guard thresholds.
    #[must_use]
    pub const fn host_guard_policy(&self) -> HostGuardPolicy {
        self.host_guard_policy
    }

    /// Current host guard counters: the live probe's reading when
    /// one was injected, else the static snapshot. Re-read every
    /// call so admission follows host memory after loads/unloads.
    #[must_use]
    pub fn host_guard_snapshot(&self) -> Option<HostGuardSnapshot> {
        match &self.host_guard_probe {
            Some(probe) => Some(probe()),
            None => self.host_guard,
        }
    }

    /// Evaluate the host guard for a prospective load; `None` when
    /// no snapshot or probe was injected.
    #[must_use]
    pub fn assess_host_guard(&self, request_bytes: u64) -> Option<HostGuardAssessment> {
        self.host_guard_snapshot()
            .map(|snapshot| snapshot.assess(self.host_guard_policy, request_bytes))
    }

    /// Idle host guard status for status DTOs; `None` when no
    /// snapshot or probe was injected.
    #[must_use]
    pub fn host_guard_status(&self) -> Option<HostGuardStatus> {
        self.host_guard_snapshot()
            .map(|snapshot| snapshot.status(self.host_guard_policy))
    }

    /// Configured admission headroom in bytes (S-19); default 0.
    #[must_use]
    pub const fn headroom_bytes(&self) -> u64 {
        self.headroom_bytes
    }

    /// Estimated bytes accounted to live `Slots`.
    ///
    /// Dead `Slots` (child exited while `Running`/`Starting`) are
    /// pruned first, so this takes `&mut self`.
    pub fn used_bytes(&mut self) -> u64 {
        self.prune_dead();
        self.used_bytes_unpruned()
    }

    /// Pure dry-run of the `ensure_loaded` budget gate for a NEW
    /// `Slot` loading `recipe` (S-19): evaluates the exact
    /// predicate and LRU order the gate uses — over the one shared
    /// `evaluate_admission` core — and returns the [`AdmissionPlan`]
    /// (minimal victim prefix when it fits, all evictable
    /// candidates plus the exact shortfall when it does not).
    ///
    /// Purity contract: `&self`, zero mutation. No dead-`Slot`
    /// prune (unlike [`Self::used_bytes`]/[`Self::list_slots`], the
    /// retained map is read as-is, so a dead-but-unpruned `Slot`
    /// still occupies the plan's used/protected/evictable
    /// accounting until the next mutating entry point prunes it —
    /// death is not derivable from any clock and polling it would
    /// reap/mutate, so the retained-map view is the contract), no
    /// adapter factory call (zero builds), no eviction, spawn, or
    /// `last_used_at_unix_ms` touch.
    ///
    /// Scope divergences from `ensure_loaded`, by design: the
    /// error set is the factory-free preflight subset the gate
    /// runs before its launch build — [`RuntimeError::InsufficientHostRam`]
    /// (S-02) and estimate [`RuntimeError::InvalidLaunch`] (NaN /
    /// non-positive / overflowing `estimated_ram_gib`) — returned
    /// as `Err` exactly as the gate returns them; a budget
    /// overflow is NOT an error here but `Ok(plan { fits: false,
    /// shortfall_bytes > 0 })`. Adapter launch-build screening
    /// (`build_validated_launch`) and the crash-loop breaker gate
    /// are `ensure_loaded`-only refusals a later `fits: true` plan
    /// does not pre-clear. The signature carries no slot id, so
    /// the already-loaded idempotent path is not detected: the
    /// plan budgets a new `Slot` for `recipe` (a same-`Recipe`
    /// `Slot` already running participates normally, protected or
    /// evictable, exactly as a load under a different slot id
    /// would treat it).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InsufficientHostRam`] when an
    /// injected host RAM snapshot is exceeded, and
    /// [`RuntimeError::InvalidLaunch`] when the `Recipe` estimate
    /// is not positive and finite (see [`Self::estimated_bytes`]).
    pub fn plan_load(&self, recipe: &Recipe) -> Result<AdmissionPlan, RuntimeError> {
        Ok(self.evaluate_admission(recipe)?.into_plan())
    }

    /// Advisory fit assessment for one `Recipe` (S-32): read-only
    /// (no pruning, no eviction), combining slot estimates with
    /// the live footprint probe when available. Without live
    /// counters the verdict is `Unknown` — never `Fits` on
    /// estimates alone when reality is unmeasured. `Tight` when
    /// the load fits but leaves under 10% of the allocatable
    /// ceiling free.
    #[must_use]
    pub fn assess_recipe(&self, recipe: &Recipe) -> FitAssessment {
        let allocatable = self.allocatable();
        let need = match Self::estimated_bytes(recipe.memory.estimated_ram_gib) {
            Ok(need) => need,
            Err(error) => return Self::invalid_estimate_fit(recipe, &error, allocatable),
        };
        // Assumption-declared context only (not tune context):
        // the load path warns on the full tune context via
        // `assess_context`; this field answers "does the
        // declared budget assumption itself fit?".
        let context_advisory = recipe.memory.context_assumption.map(|assumption| {
            assess_context_envelope(&recipe.memory, assumption, allocatable, need, 0)
        });
        let kv_rate = effective_kv_mib_per_1k(&recipe.memory, 0);
        let demand_bytes = recipe_demand_bytes(recipe, need);
        let base = |verdict: FitVerdict, reason: String, free_bytes: Option<u64>| FitAssessment {
            recipe_id: recipe.id.clone(),
            verdict,
            reason,
            need_bytes: need,
            free_bytes,
            allocatable_bytes: allocatable,
            context_advisory: context_advisory.clone(),
            memory_source: recipe.memory.source,
            measured_on: recipe.memory.measured_on.clone(),
            context_assumption: recipe.memory.context_assumption,
            kv_mib_per_1k_tokens: kv_rate,
            demand_bytes,
        };
        if let Some(host_gib) = self.host_ram_gib
            && recipe.memory.min_host_ram_gib > host_gib
        {
            return base(
                FitVerdict::Exceeds,
                format!(
                    "insufficient host RAM: recipe requires {} GiB, host has {host_gib} GiB",
                    recipe.memory.min_host_ram_gib
                ),
                None,
            );
        }
        let guard_request = need.saturating_add(self.headroom_bytes);
        if let Some(assessment) = self.assess_host_guard(guard_request)
            && assessment.refuses()
        {
            return base(FitVerdict::Exceeds, assessment.reason(), None);
        }
        let Some(fp) = self.live_footprint().filter(|fp| fp.total_bytes > 0) else {
            return base(
                FitVerdict::Unknown,
                "live footprint unavailable; fit cannot be assessed from estimates alone"
                    .to_string(),
                None,
            );
        };
        let allocatable = allocatable.min(fp.total_bytes);
        let estimated_used = self.used_bytes_unpruned_excluding(None);
        let protected = self.protected_used_bytes_excluding(None);
        let unattributed = fp
            .used_bytes
            .min(allocatable)
            .saturating_sub(estimated_used);
        let protected_effective = protected.saturating_add(unattributed);
        let free = allocatable.saturating_sub(protected_effective);
        if need > free {
            base(
                FitVerdict::Exceeds,
                format!(
                    "need {need} bytes exceeds free {free} bytes \
                     (live-tightened allocatable {allocatable})"
                ),
                Some(free),
            )
        } else if free - need < allocatable / 10 {
            base(
                FitVerdict::Tight,
                format!(
                    "fits but leaves under 10% of allocatable free \
                     ({remaining} of {allocatable} bytes)",
                    remaining = free - need
                ),
                Some(free),
            )
        } else {
            base(
                FitVerdict::Fits,
                format!(
                    "fits with {remaining} bytes to spare",
                    remaining = free - need
                ),
                Some(free),
            )
        }
    }

    fn invalid_estimate_fit(
        recipe: &Recipe,
        error: &RuntimeError,
        allocatable: u64,
    ) -> FitAssessment {
        FitAssessment {
            recipe_id: recipe.id.clone(),
            verdict: FitVerdict::Unknown,
            reason: format!("invalid recipe estimate: {error}"),
            need_bytes: 0,
            free_bytes: None,
            allocatable_bytes: allocatable,
            context_advisory: None,
            memory_source: recipe.memory.source,
            measured_on: recipe.memory.measured_on.clone(),
            context_assumption: recipe.memory.context_assumption,
            kv_mib_per_1k_tokens: effective_kv_mib_per_1k(&recipe.memory, 0),
            demand_bytes: None,
        }
    }

    /// S-36 load-path advisory: warn (never refuse, never
    /// clamp) when the (Recipe, Tune) pair is over the
    /// context/KV envelope or declares no assumption.
    fn warn_context_envelope(&self, slot_id: &str, recipe: &Recipe, tune: &Tune) {
        match self.assess_context(recipe, tune) {
            ContextEnvelope::WithinEnvelope { .. } => {}
            advisory => {
                warn!(
                    slot_id,
                    recipe_id = recipe.id,
                    "context envelope advisory: {}",
                    advisory.reason()
                );
            }
        }
    }

    /// Advisory context-envelope assessment for a (Recipe,
    /// Tune) pair (S-36): pure read-only verdict against the
    /// allocatable ceiling — never refuses a load. A missing
    /// `context_assumption` yields [`ContextEnvelope::MissingAssumption`]
    /// so the caller can warn while still loading.
    #[must_use]
    pub fn assess_context(&self, recipe: &Recipe, tune: &Tune) -> ContextEnvelope {
        let weights = Self::estimated_bytes(recipe.memory.estimated_ram_gib).unwrap_or(u64::MAX);
        assess_context_envelope(
            &recipe.memory,
            tune.context_length,
            self.allocatable(),
            weights,
            0,
        )
    }

    /// Returns the live `Slot` for `slot_id`, loading it if needed.
    ///
    /// If `slot_id` is already loaded, its `last_used_at_unix_ms` is
    /// updated to `now_ms` and it is returned unchanged (no second
    /// spawn). Otherwise the needed bytes are derived from
    /// `recipe.memory.estimated_ram_gib`; when they (plus the
    /// configured headroom, S-19) do not fit, least-recently-used
    /// unpinned `Slots` are evicted (oldest
    /// `last_used_at_unix_ms` first, ties broken by slot id) until
    /// the new `Slot` fits — the same victims
    /// [`Self::plan_load`] lists, from the same evaluation core.
    /// Pinned (and in-use/pending) `Slots` are never evicted: when
    /// protected bytes plus the effective need exceed the
    /// allocatable budget, the evidenced
    /// [`RuntimeError::BudgetExceeded`] (protected/evictable/
    /// shortfall split) is returned and nothing is evicted. The launch command is built and validated before any
    /// eviction, so a PREFLIGHT [`RuntimeError::InvalidLaunch`]
    /// (bad slot id / ram estimate / launch-command build) evicts
    /// nothing. An `InvalidLaunch` returned AFTER the child starts
    /// (early exit before health) MAY occur after evictions.
    /// On health failure the supervisor has already killed
    /// and reaped the child; the failed `Slot` is not retained and
    /// the error is propagated.
    ///
    /// Crash-loop breaker (S-03): an actual spawn/health failure
    /// (spawn `Io`, early child exit, `HealthTimeout`, layered
    /// readiness/sentinel failure (S-04, post-spawn), unconfirmed
    /// termination) increments the slot id's consecutive-failure
    /// counter; later calls inside the exponential backoff — or at
    /// any time once parked after [`CRASH_LOOP_PARK_AFTER`]
    /// consecutive failures — return
    /// [`RuntimeError::CrashLooping`] with zero adapter builds and
    /// zero spawns. After a backoff expires exactly one half-open
    /// trial spawn is permitted (the `&mut self` scheduler and the
    /// single-threaded gateway worker serialize loads, and the
    /// pending reservation absorbs concurrent reattachers). A
    /// successful start clears the counter. The gate runs after
    /// `check_budget` (so `BudgetExceeded`/`InsufficientHostRam`/
    /// estimate-`InvalidLaunch` still surface their own errors and
    /// never count) but before any adapter build.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidLaunch`] for a blank `slot_id`,
    /// negative `now_ms`, a non-positive/non-finite/overflowing
    /// `estimated_ram_gib`, or an adapter launch failure;
    /// [`RuntimeError::BudgetExceeded`] when the need can never fit
    /// the effective (live-pool-capped) allocatable budget;
    /// [`RuntimeError::InsufficientHostRam`] — before any adapter
    /// build or eviction — when a host RAM snapshot was injected
    /// and `recipe.memory.min_host_ram_gib` exceeds it, naming
    /// both numbers; [`RuntimeError::CrashLooping`] when the
    /// breaker refuses the attempt before any build/spawn; and the
    /// supervisor's spawn/health errors
    /// (`Io`, `HealthTimeout`) unchanged.
    #[allow(clippy::too_many_arguments)] // Flat launch parameters mandated by the M6 API.
    pub async fn ensure_loaded(
        &mut self,
        slot_id: &str,
        recipe: &Recipe,
        tune: &Tune,
        model_path: PathBuf,
        host: String,
        port: u16,
        mode: ExecutionMode,
        image: Option<String>,
        now_ms: i64,
        health_timeout: Duration,
        health_interval: Duration,
    ) -> Result<&Slot, RuntimeError> {
        // S-29 split: `begin_load` runs every preflight/registration
        // step; this blocking caller then awaits the detached
        // starter exactly as before (new spawns via
        // `await_pending_outcome`, joiners via
        // `await_existing_pending`). Cancellation of this future
        // drops only the await — the starter + pending record
        // remain for later reconcile/join.
        match self
            .begin_load(
                slot_id,
                recipe,
                tune,
                model_path,
                host,
                port,
                mode,
                image,
                now_ms,
                health_timeout,
                health_interval,
                DEFAULT_SLOT_PRIORITY,
            )
            .await?
        {
            BeginLoad::Ready(slot) => {
                let _ = slot;
                let index = self
                    .slots
                    .iter()
                    .position(|managed| managed.slot.id == slot_id)
                    .ok_or_else(|| {
                        RuntimeError::InvalidLaunch(
                            "slot lost immediately after successful start".to_string(),
                        )
                    })?;
                Ok(&self.slots[index].slot)
            }
            BeginLoad::Pending => {
                let index = self
                    .slots
                    .iter()
                    .position(|managed| managed.slot.id == slot_id)
                    .ok_or_else(|| {
                        RuntimeError::InvalidLaunch(
                            "slot lost immediately after successful start".to_string(),
                        )
                    })?;
                self.await_pending_outcome(index, now_ms).await?;
                let index = self
                    .slots
                    .iter()
                    .position(|managed| managed.slot.id == slot_id)
                    .ok_or_else(|| {
                        RuntimeError::InvalidLaunch(
                            "slot lost immediately after successful start".to_string(),
                        )
                    })?;
                Ok(&self.slots[index].slot)
            }
            BeginLoad::JoinPending => {
                let index = self
                    .slots
                    .iter()
                    .position(|managed| managed.slot.id == slot_id)
                    .ok_or_else(|| {
                        RuntimeError::InvalidLaunch(
                            "slot lost immediately after successful start".to_string(),
                        )
                    })?;
                let index = self.await_existing_pending(index, slot_id, now_ms).await?;
                self.slots[index].slot.last_used_at_unix_ms = now_ms;
                Ok(&self.slots[index].slot)
            }
        }
    }

    /// Join-or-settle an existing pending slot (S-03/S-29 verdicts),
    /// refusing a restart-class different tune rather than handing
    /// the caller a process started under the wrong tune (S-27).
    fn resolve_pending_existing(
        &mut self,
        slot_id: &str,
        tune: &Tune,
        now_ms: i64,
    ) -> Result<BeginLoad, RuntimeError> {
        self.reconcile_pending();
        match self
            .slots
            .iter()
            .position(|managed| managed.slot.id == slot_id)
        {
            None => {
                self.crash_loop_gate(slot_id, now_ms)?;
                Err(RuntimeError::InvalidLaunch(format!(
                    "slot {slot_id} startup did not complete"
                )))
            }
            Some(index) if self.slots[index].pending => {
                if self.slots[index].deferred_unload.is_some() {
                    return Err(RuntimeError::InvalidLaunch(format!(
                        "slot {slot_id} is stopping after a lineup change; retry"
                    )));
                }
                let compatible = !tune.requires_restart_from(&self.slots[index].tune)
                    || self.slots[index]
                        .rejected_tune
                        .as_ref()
                        .is_some_and(|rejected| !tune.requires_restart_from(rejected));
                if !compatible {
                    return Err(RuntimeError::InvalidLaunch(format!(
                        "slot {slot_id} is starting under a different tune; retry after startup completes"
                    )));
                }
                Ok(BeginLoad::JoinPending)
            }
            Some(index) => {
                if self.slots[index].slot.state == SlotState::Failed {
                    self.crash_loop_gate(slot_id, now_ms)?;
                    return Err(RuntimeError::InvalidLaunch(format!(
                        "slot {slot_id} startup failed"
                    )));
                }
                let compatible = !tune.requires_restart_from(&self.slots[index].tune)
                    || self.slots[index]
                        .rejected_tune
                        .as_ref()
                        .is_some_and(|rejected| !tune.requires_restart_from(rejected));
                if !compatible {
                    return Err(RuntimeError::InvalidLaunch(format!(
                        "slot {slot_id} startup completed under a different tune; retry to restart it"
                    )));
                }
                self.slots[index].slot.last_used_at_unix_ms = now_ms;
                Ok(BeginLoad::Ready(self.slots[index].slot.clone()))
            }
        }
    }

    /// Budget preflight selector for a new vs replacement load
    /// (S-27: replacement excludes the old slot and floors capacity at
    /// max(replacement, rollback)).
    fn check_load_budget(
        &self,
        recipe: &Recipe,
        slot_id: &str,
        replacing: bool,
        rollback_bytes: u64,
    ) -> Result<AdmissionEvaluation, RuntimeError> {
        if replacing {
            self.check_budget_excluding_with_min_need(recipe, Some(slot_id), rollback_bytes)
        } else {
            self.check_budget(recipe)
        }
    }

    /// Non-blocking load entry (S-29): runs the synchronous
    /// preflight/registration portion of [`Self::ensure_loaded`]
    /// — slot-id/clock validation, entry prune, existing-slot
    /// handling, budget gate, crash-loop gate, launch build +
    /// validation, LRU eviction stops, and pending-reservation
    /// registration with detached-starter spawn — and returns
    /// WITHOUT awaiting spawn/health. [`Self::ensure_loaded`] is
    /// this entry plus the completion await, so direct callers
    /// keep identical semantics; command-loop callers (the
    /// gateway worker) instead record a waiter and observe
    /// completion later via [`Self::poll_pending_outcome`] (or
    /// any reconcile entry point) while serving other commands.
    ///
    /// Semantics per outcome mirror `ensure_loaded`'s branches:
    /// an already-pending id joins the in-flight starter
    /// ([`BeginLoad::JoinPending`], zero builds); a pending id
    /// whose outcome parked between entry points settles here to
    /// the same verdict `await_existing_pending` surfaces
    /// (breaker refusal, else `InvalidLaunch`); a retained
    /// `Failed` reservation keeps the legacy ready semantics
    /// (breaker gate, then the slot itself).
    ///
    /// # Errors
    ///
    /// The preflight subset of `ensure_loaded`'s errors:
    /// `InvalidLaunch` (validation/build/settled-pending),
    /// `BudgetExceeded`, `InsufficientHostRam`, `CrashLooping`,
    /// and eviction-stop `TerminationUnconfirmed`. Spawn/health
    /// failures are NOT returned here — they arrive via
    /// [`Self::poll_pending_outcome`].
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)] // Flat launch parameters mandated by the M6 API.
    pub async fn begin_load(
        &mut self,
        slot_id: &str,
        recipe: &Recipe,
        tune: &Tune,
        model_path: PathBuf,
        host: String,
        port: u16,
        mode: ExecutionMode,
        image: Option<String>,
        now_ms: i64,
        health_timeout: Duration,
        health_interval: Duration,
        priority: i64,
    ) -> Result<BeginLoad, RuntimeError> {
        validate_begin_load(slot_id, now_ms)?;

        let load_baseline = Instant::now();
        self.prune_dead();
        let existing = self
            .slots
            .iter()
            .position(|managed| managed.slot.id == slot_id);
        let mut replacing = false;
        let mut rollback_spec = None;
        let mut rollback_bytes = 0_u64;
        let mut old_pinned = false;
        if let Some(index) = existing {
            if self.slots[index].pending {
                return self.resolve_pending_existing(slot_id, tune, now_ms);
            }
            // S-27 restart semantics: a live slot launched under a
            // tune that differs in a restart-class key (`context_length`,
            // `launch`, `vision`, `speculation`, `engine`) is replaced
            // after the replacement's budget + launch build preflight
            // succeeds (never stop the working slot first); a change
            // limited to the reserved `enable_thinking` toggle reuses
            // it and records the new effective tune without restarting
            // (not yet consumed by engine argv).
            let rejected_compatible = self.slots[index]
                .rejected_tune
                .as_ref()
                .is_some_and(|rejected| !tune.requires_restart_from(rejected));
            if (tune.requires_restart_from(&self.slots[index].tune)
                || self.slots[index].slot.recipe_id != recipe.id)
                && !rejected_compatible
            {
                replacing = true;
                rollback_bytes = self.slots[index].slot.estimated_ram_bytes;
                old_pinned = self.slots[index].slot.pinned;
                let mut spec = self.slots[index].launch.clone();
                spec.pinned = old_pinned;
                rollback_spec = Some(spec);
            } else {
                // Retained-child `Failed` reservation (S-03 review
                // defect 2): never hand it out as `Ok` while the
                // breaker is tripped — surface `CrashLooping` so the
                // caller gets the same refusal (and `Retry-After`) as
                // the no-live-slot path. An expired/clear breaker
                // falls through to the pre-existing retained semantics
                // unchanged; confirmed-or-retained termination handling
                // elsewhere is untouched.
                if self.slots[index].slot.state == SlotState::Failed {
                    self.crash_loop_gate(slot_id, now_ms)?;
                }
                if !rejected_compatible {
                    self.slots[index].tune = tune.clone();
                    self.slots[index].launch.tune = tune.clone();
                }
                self.slots[index].slot.last_used_at_unix_ms = now_ms;
                return Ok(BeginLoad::Ready(self.slots[index].slot.clone()));
            }
        }

        // Budget preflight (S-19 shared core): the same evaluation
        // `plan_load` reports, so the planned victim prefix and
        // this gate's evictions cannot drift. The raw need still
        // stamps the provisional Slot; fits/eviction run on the
        // effective need (raw + configured headroom, saturating).
        // A replacement excludes the old slot it will stop, so its
        // bytes do not count against the new launch.
        let evaluation = self.check_load_budget(recipe, slot_id, replacing, rollback_bytes)?;
        self.warn_context_envelope(slot_id, recipe, tune);
        // Crash-loop gate (S-03): after the budget preflight (its
        // errors surface unchanged and never count) but before any
        // adapter build, so a refused retry costs zero builds and
        // zero spawns.
        self.crash_loop_gate(slot_id, now_ms)?;
        let new_need = Self::estimated_bytes(recipe.memory.estimated_ram_gib)?;
        let reserved_need_bytes = evaluation
            .effective_need_bytes
            .saturating_sub(evaluation.headroom_bytes);
        let held_reserve_bytes = if replacing {
            reserved_need_bytes.saturating_sub(new_need)
        } else {
            0
        };
        let components = self
            .component_paths
            .get(&recipe.id)
            .cloned()
            .unwrap_or_default();
        let launch_spec = make_launch_spec(
            slot_id,
            recipe,
            tune,
            &model_path,
            components.clone(),
            &host,
            port,
            mode,
            image.as_deref(),
            health_timeout,
            health_interval,
            priority,
        );

        // Build and validate the launch before evicting anything, so
        // an invalid request never destroys already-loaded Slots.
        let (health_url, readiness_url, command, mut provisional) = self.build_validated_launch(
            slot_id,
            recipe,
            tune,
            model_path,
            &components,
            host,
            port,
            mode,
            image,
            new_need,
            now_ms,
        )?;
        if replacing {
            provisional.pinned = old_pinned;
        }

        let evicted_victims = if replacing {
            self.evict_and_stop_replaced(&evaluation, slot_id).await?
        } else {
            self.evict_until_fits(&evaluation).await?
        };

        let index = self.register_and_spawn_pending(
            provisional,
            tune.clone(),
            command,
            health_url,
            readiness_url,
            tune.launch.sentinel,
            health_timeout,
            health_interval,
            recipe.engine,
            launch_spec,
            rollback_spec,
            None,
            held_reserve_bytes,
            load_baseline,
        );
        self.slots[index].evicted_victims = evicted_victims;
        Ok(BeginLoad::Pending)
    }

    /// Budget preflight gate (S-19): evaluates admission through
    /// the shared core and rejects with the evidenced
    /// [`RuntimeError::BudgetExceeded`] when the effective need
    /// (raw estimate + configured headroom, saturating) can never
    /// fit alongside protected bytes under the effective
    /// live-pool-capped ceiling. Returns the fitting evaluation
    /// (its raw need stamps the provisional `Slot`; its effective
    /// need drives eviction).
    ///
    /// The host-RAM and estimate checks run inside
    /// `evaluate_admission`, which `ensure_loaded` calls before
    /// `build_validated_launch`, so a refusal happens
    /// pre-launch-build: zero adapter builds and zero evictions.
    /// Unknown host RAM (`None`) skips the check entirely.
    fn check_budget(&self, recipe: &Recipe) -> Result<AdmissionEvaluation, RuntimeError> {
        self.check_budget_excluding(recipe, None)
    }

    /// Like [`Self::check_budget`], optionally excluding one retained
    /// slot id from the accounting (S-27 replacement preflight: the
    /// live slot a restart will stop must not count against its own
    /// replacement).
    fn check_budget_excluding(
        &self,
        recipe: &Recipe,
        exclude_slot_id: Option<&str>,
    ) -> Result<AdmissionEvaluation, RuntimeError> {
        self.check_budget_excluding_with_min_need(recipe, exclude_slot_id, 0)
    }

    /// [`Self::check_budget_excluding`] with a capacity floor
    /// (S-27 replacement: hold enough for whichever of replacement or
    /// rollback is larger until startup settles).
    fn check_budget_excluding_with_min_need(
        &self,
        recipe: &Recipe,
        exclude_slot_id: Option<&str>,
        min_need: u64,
    ) -> Result<AdmissionEvaluation, RuntimeError> {
        let evaluation =
            self.evaluate_admission_excluding_with_min_need(recipe, exclude_slot_id, min_need)?;
        if evaluation.fits {
            Ok(evaluation)
        } else {
            Err(evaluation.budget_exceeded())
        }
    }

    /// The one pure admission evaluation (S-19) behind both
    /// [`Self::plan_load`] and [`Self::check_budget`]: host-RAM
    /// preflight, raw estimate, then a retained-map snapshot.
    /// Reads the map as-is (no prune — see `admission_snapshot`),
    /// so a fits answer here is exactly the gate's answer over
    /// the same retained map `ensure_loaded` evaluates after its
    /// entry-point prune.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InsufficientHostRam`] first, then
    /// estimate [`RuntimeError::InvalidLaunch`]; budget overflow
    /// is data (`fits: false`), not an error, at this layer.
    fn evaluate_admission(&self, recipe: &Recipe) -> Result<AdmissionEvaluation, RuntimeError> {
        self.evaluate_admission_excluding(recipe, None)
    }

    /// [`Self::evaluate_admission`] over the retained map excluding
    /// one slot id (replacement preflight, S-27).
    fn evaluate_admission_excluding(
        &self,
        recipe: &Recipe,
        exclude_slot_id: Option<&str>,
    ) -> Result<AdmissionEvaluation, RuntimeError> {
        self.evaluate_admission_excluding_with_min_need(recipe, exclude_slot_id, 0)
    }

    /// [`Self::evaluate_admission_excluding`] with a minimum capacity
    /// floor (S-27 replacement reserves max(replacement, rollback)).
    fn evaluate_admission_excluding_with_min_need(
        &self,
        recipe: &Recipe,
        exclude_slot_id: Option<&str>,
        min_need: u64,
    ) -> Result<AdmissionEvaluation, RuntimeError> {
        if let Some(host_gib) = self.host_ram_gib
            && recipe.memory.min_host_ram_gib > host_gib
        {
            return Err(RuntimeError::InsufficientHostRam {
                recipe_id: recipe.id.clone(),
                min_host_ram_gib: recipe.memory.min_host_ram_gib,
                host_ram_gib: host_gib,
            });
        }
        let raw_need = Self::estimated_bytes(recipe.memory.estimated_ram_gib)?;
        let reserved_need = raw_need.max(min_need);
        let guard_request = reserved_need.saturating_add(self.headroom_bytes);
        if let Some(assessment) = self.assess_host_guard(guard_request)
            && assessment.refuses()
        {
            return Err(RuntimeError::HostMemoryGuard {
                recipe_id: recipe.id.clone(),
                detail: assessment.reason(),
                needed_bytes: guard_request,
                gpu_usable_free_bytes: assessment.gpu_usable_free_bytes,
                reserve_bytes: assessment.reserve_bytes,
                order9_free_bytes: assessment.order9_free_bytes,
                buddy_margin_bytes: assessment.buddy_margin_bytes,
            });
        }
        Ok(self.admission_snapshot_excluding(
            raw_need,
            reserved_need,
            self.allocatable(),
            exclude_slot_id,
        ))
    }

    /// Retained-map accounting for one admission (S-19), optionally
    /// excluding one slot id (S-27 replacement preflight). Used and
    /// protected bytes and the full LRU-ordered evictable candidate
    /// list over the current map, WITHOUT pruning. Fits iff the
    /// effective need (`need + headroom`, saturating) is at most
    /// `allocatable - protected` (saturating) — i.e. evicting
    /// every evictable `Slot` would make room; shortfall is the
    /// saturating remainder. Used also to re-evidence the
    /// defensive `evict_until_fits` exhaustion refusal over the
    /// post-eviction map.
    fn admission_snapshot_excluding(
        &self,
        need_bytes: u64,
        reserved_need_bytes: u64,
        allocatable_bytes: u64,
        exclude_slot_id: Option<&str>,
    ) -> AdmissionEvaluation {
        let estimate_used_bytes = self.used_bytes_unpruned_excluding(exclude_slot_id);
        let estimate_protected_bytes = self.protected_used_bytes_excluding(exclude_slot_id);
        let evictable_lru = self.evictable_candidates_excluding(exclude_slot_id);
        let evictable_bytes = evictable_lru.iter().fold(0_u64, |total, candidate| {
            total.saturating_add(candidate.estimated_ram_bytes)
        });
        // S-32 live reconciliation: when counters are available,
        // cap the ceiling at the live total and count live
        // usage beyond slot estimates as protected (unattributed
        // pressure cannot be evicted). Probe absent/empty-total
        // leaves every figure estimate-only (parity).
        let live = self.live_adjusted_capacity(
            allocatable_bytes,
            estimate_used_bytes,
            estimate_protected_bytes,
        );
        let effective_need_bytes = reserved_need_bytes.saturating_add(self.headroom_bytes);
        let available_after_all_eviction = live.allocatable.saturating_sub(live.protected);
        AdmissionEvaluation {
            need_bytes,
            headroom_bytes: self.headroom_bytes,
            effective_need_bytes,
            allocatable_bytes: live.allocatable,
            used_bytes: live.used,
            protected_bytes: live.protected,
            unattributed_bytes: live.unattributed,
            evictable_bytes,
            evictable_lru,
            fits: effective_need_bytes <= available_after_all_eviction,
            shortfall_bytes: effective_need_bytes.saturating_sub(available_after_all_eviction),
        }
    }

    /// Live-adjusted capacity accounting shared by admission
    /// evaluation, eviction and deferred-victim restore (S-32):
    /// caps the allocatable ceiling at the live total, raises used
    /// bytes to live usage when it exceeds slot estimates, and
    /// reports that excess as protected/unattributed pressure that
    /// eviction can never reclaim.
    fn live_adjusted_capacity(
        &self,
        allocatable_bytes: u64,
        estimate_used_bytes: u64,
        estimate_protected_bytes: u64,
    ) -> LiveAdjustedCapacity {
        match self.live_footprint().filter(|fp| fp.total_bytes > 0) {
            Some(fp) => {
                let allocatable = allocatable_bytes.min(fp.total_bytes);
                let capped_live_used = fp.used_bytes.min(allocatable);
                if capped_live_used > estimate_used_bytes {
                    warn!(
                        live_used_bytes = fp.used_bytes,
                        estimated_used_bytes = estimate_used_bytes,
                        allocatable_bytes = allocatable,
                        "live footprint exceeds slot estimates; admission budget tightened"
                    );
                    let unattributed = capped_live_used - estimate_used_bytes;
                    LiveAdjustedCapacity {
                        allocatable,
                        used: capped_live_used,
                        protected: estimate_protected_bytes.saturating_add(unattributed),
                        unattributed,
                    }
                } else {
                    LiveAdjustedCapacity {
                        allocatable,
                        used: estimate_used_bytes,
                        protected: estimate_protected_bytes,
                        unattributed: 0,
                    }
                }
            }
            None => LiveAdjustedCapacity {
                allocatable: allocatable_bytes,
                used: estimate_used_bytes,
                protected: estimate_protected_bytes,
                unattributed: 0,
            },
        }
    }

    /// Crash-loop gate (S-03): refuses `slot_id` while its breaker
    /// is in backoff (or parked), permitting exactly one half-open
    /// trial once a backoff has expired. `now_ms` is the caller's
    /// clock, so tests advance time deterministically instead of
    /// sleeping.
    fn crash_loop_gate(&self, slot_id: &str, now_ms: i64) -> Result<(), RuntimeError> {
        let Some(state) = self.crash_loops.get(slot_id) else {
            return Ok(());
        };
        if state.failures >= CRASH_LOOP_PARK_AFTER {
            return Err(RuntimeError::CrashLooping {
                slot_id: slot_id.to_string(),
                retry_after_secs: CRASH_LOOP_PARKED_RETRY_AFTER_SECS,
            });
        }
        let retry_at_ms = state
            .last_failure_ms
            .saturating_add(crash_loop_backoff_ms(state.failures));
        let remaining_ms = retry_at_ms.saturating_sub(now_ms);
        if remaining_ms <= 0 {
            // Half-open: this ONE attempt proceeds. Loads are
            // serialized (`&mut self`; the gateway worker processes
            // commands one at a time on its own thread), and the
            // pending reservation it registers absorbs any
            // reattacher — a concurrent caller cannot slip in a
            // second trial.
            return Ok(());
        }
        Err(RuntimeError::CrashLooping {
            slot_id: slot_id.to_string(),
            retry_after_secs: crash_loop_retry_after_secs(remaining_ms),
        })
    }

    /// Records one spawn/health load failure for `slot_id` (S-03),
    /// stamped with the failure COMPLETION time supplied by the
    /// caller (`started_at_ms + elapsed`, see
    /// `crash_loop_completion_ms`).
    fn record_crash_loop_failure(&mut self, slot_id: &str, failure_ms: i64) {
        let state = self
            .crash_loops
            .entry(slot_id.to_string())
            .or_insert(CrashLoopState {
                failures: 0,
                last_failure_ms: failure_ms,
            });
        state.failures = state.failures.saturating_add(1);
        state.last_failure_ms = failure_ms;
    }

    /// Builds + validates the launch command and provisional Slot
    /// BEFORE any eviction (preflight atomicity).
    #[allow(clippy::too_many_arguments)]
    fn build_validated_launch(
        &self,
        slot_id: &str,
        recipe: &Recipe,
        tune: &Tune,
        model_path: PathBuf,
        components: &LaunchComponents,
        host: String,
        port: u16,
        mode: ExecutionMode,
        image: Option<String>,
        need: u64,
        now_ms: i64,
    ) -> Result<(String, Option<String>, crate::LaunchCommand, Slot), RuntimeError> {
        let adapter = (self.factory)(recipe.engine);
        let health_url = adapter.health_url(&host, port);
        // Layered readiness (S-04): the adapter's verified probe
        // kind decides the post-health URL (`None` = health-only).
        let readiness_url = adapter.readiness_url(&host, port);
        let mut request = LaunchRequest::new(recipe.clone(), tune.clone(), model_path, host, port);
        request.mode = mode;
        request.container_image = image;
        request.slot_name = sanitize_slot_name(slot_id);
        request
            .runner_configuration
            .clone_from(&tune.launch.runner_configuration);
        request.components = components.clone();
        let command = adapter.build_command(&request)?;
        let provisional = Slot {
            id: slot_id.to_string(),
            recipe_id: recipe.id.clone(),
            engine: recipe.engine,
            state: SlotState::Pending,
            pinned: false,
            estimated_ram_bytes: need,
            pid: None,
            last_used_at_unix_ms: now_ms,
            stalled: false,
            requests_served: 0,
            requests_failed: 0,
            last_ttft_ms: None,
            failure_reason: None,
        };
        provisional.validate().map_err(|error| {
            RuntimeError::InvalidLaunch(format!("invalid slot {slot_id}: {error}"))
        })?;
        Ok((health_url, readiness_url, command, provisional))
    }

    /// Evicts LRU victims (confirming exit before each removal)
    /// until the evaluation's effective need fits the allocatable
    /// budget, returning the evicted victims' launch specs so a failed
    /// new load can restore them. Victim choice comes from the same
    /// ordered candidate list the admission evaluation built (via
    /// `lru_victim_index` → `evictable_candidates`), so the evicted
    /// sequence is the planned prefix, in order.
    async fn evict_until_fits(
        &mut self,
        evaluation: &AdmissionEvaluation,
    ) -> Result<Vec<LaunchSpec>, RuntimeError> {
        self.evict_until_fits_excluding(evaluation, None).await
    }

    /// [`Self::evict_until_fits`] excluding one slot id from the
    /// accounting and victim candidates (S-27 replacement: evict
    /// victims before stopping the old slot; a victim failure leaves
    /// the old process running). Victims evicted before a failure are
    /// respawned before returning the error.
    async fn evict_until_fits_excluding(
        &mut self,
        evaluation: &AdmissionEvaluation,
        exclude_slot_id: Option<&str>,
    ) -> Result<Vec<LaunchSpec>, RuntimeError> {
        let mut evicted: Vec<LaunchSpec> = Vec::new();
        loop {
            // Mirror the admission evaluation's live-adjusted used
            // accounting (S-32): current slot estimates plus the
            // evaluation's unattributed live pressure. Victim
            // releases count down the estimate component while the
            // excess above estimates stays protected, so the loop
            // stops at the same planned prefix `plan_load` reports.
            let live_adjusted_used = self
                .used_bytes_unpruned_excluding(exclude_slot_id)
                .saturating_add(evaluation.unattributed_bytes);
            if evaluation.effective_need_bytes
                <= evaluation
                    .allocatable_bytes
                    .saturating_sub(live_adjusted_used)
            {
                break;
            }
            let Some(index) = self.lru_victim_index_excluding(exclude_slot_id) else {
                // Defensive exhaustion (unreachable when the
                // preflight evaluation passed over the same map):
                // re-evidence the refusal over the current map
                // through the shared snapshot instead of a stale
                // pre-eviction one. Restore anything evicted so far.
                let error = self
                    .admission_snapshot_excluding(
                        evaluation.need_bytes,
                        evaluation
                            .effective_need_bytes
                            .saturating_sub(evaluation.headroom_bytes),
                        evaluation.allocatable_bytes,
                        exclude_slot_id,
                    )
                    .budget_exceeded();
                self.restore_evicted_victims(evicted);
                return Err(error);
            };
            let victim_spec = self.victim_launch_spec(index);
            // Confirm exit BEFORE removal: stop() errors with
            // TerminationUnconfirmed while retaining the child, and
            // any earlier victims are restored before returning.
            if let Err(error) = self.stop_managed(index).await {
                self.restore_evicted_victims(evicted);
                return Err(error);
            }
            // Capacity eviction is a deliberate stop, not a death
            // (S-05): no tombstone. (A victim discovered dead by
            // the entry-point prune is tombstoned there instead.)
            self.slots.remove(index);
            evicted.push(victim_spec);
        }
        Ok(evicted)
    }

    /// Victim evictions run first (with the old slot excluded from
    /// accounting): a victim `TerminationUnconfirmed` then leaves the
    /// old process running. Only after eviction succeeds is the old
    /// slot stopped and removed (S-27 replacement ordering). Returns
    /// the evicted victims for transactional restoration on failure.
    async fn evict_and_stop_replaced(
        &mut self,
        evaluation: &AdmissionEvaluation,
        slot_id: &str,
    ) -> Result<Vec<LaunchSpec>, RuntimeError> {
        let evicted = self
            .evict_until_fits_excluding(evaluation, Some(slot_id))
            .await?;
        let Some(index) = self
            .slots
            .iter()
            .position(|managed| managed.slot.id == slot_id)
        else {
            self.restore_evicted_victims(evicted);
            return Err(RuntimeError::InvalidLaunch(format!(
                "slot {slot_id} disappeared during replacement"
            )));
        };
        if let Err(error) = self.stop_managed(index).await {
            self.restore_evicted_victims(evicted);
            return Err(error);
        }
        let removed = self.slots.remove(index);
        if !removed.evicted_victims.is_empty() {
            self.deferred_evicted_victims
                .extend(removed.evicted_victims);
        }
        Ok(evicted)
    }

    /// Captures a victim's launch spec before eviction (pin state kept
    /// with the slot, not the original launch snapshot).
    fn victim_launch_spec(&self, index: usize) -> LaunchSpec {
        let mut spec = self.slots[index].launch.clone();
        spec.pinned = self.slots[index].slot.pinned;
        spec
    }

    /// Transactional restore of evicted victims after a failed,
    /// refused, cancelled or unloaded load: victims are queued and
    /// restored in order while capacity allows and their slot id is
    /// still unreclaimed; otherwise they remain deferred for retry.
    fn restore_evicted_victims(&mut self, victims: Vec<LaunchSpec>) {
        if self.shutting_down {
            return;
        }
        self.deferred_evicted_victims.extend(victims);
        self.try_restore_deferred_victims();
    }

    /// Retries victims deferred by a retained-child failure once
    /// capacity frees. Restores only victims that fit the current
    /// allocatable budget and whose slot id has not been reclaimed by
    /// a newer load; non-fitting victims stay queued.
    fn try_restore_deferred_victims(&mut self) {
        if self.shutting_down || self.deferred_evicted_victims.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.deferred_evicted_victims);
        // Live-adjusted capacity baseline (S-32): the deferred
        // victim must fit under the live-tightened ceiling with
        // unattributed live pressure still occupying budget. The
        // unattributed excess is held fixed while victims spawn so
        // sequential restores cannot erase pressure that the probe
        // has not yet re-measured.
        let estimate_used = self.used_bytes_unpruned_excluding(None);
        let estimate_protected = self.protected_used_bytes_excluding(None);
        let live =
            self.live_adjusted_capacity(self.allocatable(), estimate_used, estimate_protected);
        let mut remaining = Vec::new();
        for victim in pending {
            if self
                .slots
                .iter()
                .any(|managed| managed.slot.id == victim.slot_id)
            {
                warn!(
                    slot_id = %victim.slot_id,
                    "dropping deferred evicted victim: slot id has been reclaimed by a newer load"
                );
                continue;
            }
            let Ok(need) = Self::estimated_bytes(victim.recipe.memory.estimated_ram_gib) else {
                warn!(
                    slot_id = %victim.slot_id,
                    "dropping deferred evicted victim: launch estimate failed"
                );
                continue;
            };
            let live_adjusted_used = self
                .used_bytes_unpruned_excluding(None)
                .saturating_add(live.unattributed);
            if live_adjusted_used.saturating_add(need) <= live.allocatable {
                self.spawn_launch(victim, None);
            } else {
                remaining.push(victim);
            }
        }
        self.deferred_evicted_victims.extend(remaining);
    }

    /// Registers the Pending reservation and spawns the detached
    /// starter thread owning the real supervisor. Returns the
    /// reservation index.
    #[allow(clippy::too_many_arguments)]
    fn register_and_spawn_pending(
        &mut self,
        provisional: Slot,
        tune: Tune,
        command: crate::LaunchCommand,
        health_url: String,
        readiness_url: Option<String>,
        sentinel: bool,
        health_timeout: Duration,
        health_interval: Duration,
        engine: Engine,
        launch_spec: LaunchSpec,
        rollback: Option<LaunchSpec>,
        rejected_tune: Option<Tune>,
        held_reserve_bytes: u64,
        load_baseline: Instant,
    ) -> usize {
        let fallback = provisional.clone();
        // Retained for watchdog re-probes (S-05) after the launch
        // consumes its copy below.
        let probe_health_url = health_url.clone();
        let (state_tx, state_rx) = std::sync::mpsc::channel::<Slot>();
        let startup_cancel = Arc::new(AtomicBool::new(false));
        let launch = SlotLaunch::new(provisional, command, health_url)
            .with_health(health_timeout, health_interval)
            .with_readiness(readiness_url)
            .with_sentinel(sentinel)
            .with_state_tx(state_tx)
            .with_cancel(Arc::clone(&startup_cancel));
        // The adapter (and thus the supervisor built from it) is
        // constructed INSIDE the starter thread below: trait objects
        // without Send/Sync bounds cannot cross threads at all. The
        // factory is `Send + Sync` by type, so it can be cloned in.
        let starter_factory = Arc::clone(&self.factory);
        let starter_engine = engine;
        let completion_wake = self.completion_wake.clone();
        // Register the reservation BEFORE starting: the provisional
        // Slot (Pending, full estimate) owns budget accounting from
        // this moment, so the child is never unaccounted.
        let index = self.slots.len();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<StartOutcome>();
        let (control_tx, control_rx) = std::sync::mpsc::channel::<SlotControl>();
        self.slots.push(ManagedSlot {
            slot: fallback.clone(),
            tune,
            priority: launch_spec.priority,
            supervisor: None,
            pending: true,
            deferred_unload: None,
            completion: Some(done_rx),
            startup_cancel: Some(startup_cancel),
            control: Some(control_tx),
            users: 0,
            // The provisional Slot's `last_used_at_unix_ms` is the
            // spawning call's `now_ms` (set in `build_validated_launch`).
            started_at_ms: fallback.last_used_at_unix_ms,
            ready_at_ms: fallback.last_used_at_unix_ms,
            load_baseline_instant: load_baseline,
            idle_since_ms: fallback.last_used_at_unix_ms,
            started_instant: Instant::now(),
            state_rx: Some(state_rx),
            health_url: Some(probe_health_url),
            probe_failures: 0,
            launch: launch_spec,
            rollback,
            rejected_tune,
            held_reserve_bytes,
            evicted_victims: Vec::new(),
            restored: false,
        });
        // Detached starter owns the real supervisor on a dedicated
        // current-thread runtime thread (the supervisor is `!Send`:
        // its adapter trait object has no Send/Sync bounds, the same
        // confinement `SchedulerBackend` uses in the gateway). If
        // the caller future is cancelled mid-start, the thread still
        // completes start() (or confirmed cleanup) and parks the
        // outcome in `done_tx`; the pending record keeps the
        // reservation and `reconcile_pending` (later scheduler calls)
        // finalizes it — ownership survives cancellation.
        // The starter thread is detached (handle dropped): it exits
        // after sending, since supervisor futures are bounded by the
        // health deadline + bounded kill/reap waits.
        std::thread::Builder::new()
            .name("strixd-slot-starter".to_string())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("slot starter runtime");
                let mut supervisor = SlotSupervisor::new(starter_factory(starter_engine));
                runtime.block_on(async move {
                    let result = supervisor.start(launch).await;
                    let result_is_ok = result.is_ok();
                    let slot_snapshot = supervisor
                        .slot()
                        .cloned()
                        .unwrap_or_else(|| fallback.clone());
                    let failed_retained = result.is_err() && supervisor.child_retained();
                    let _ = done_tx.send(StartOutcome {
                        result,
                        slot: slot_snapshot,
                    });
                    // S-29: wake the command loop promptly; the
                    // outcome above is buffered regardless, so a
                    // dropped wake (full/closed channel) only costs
                    // latency until the next reconcile entry point.
                    if let Some(wake) = &completion_wake {
                        let _ = wake.try_send(());
                    }
                    if failed_retained || result_is_ok {
                        // Ownership stays with this thread's supervisor
                        // until a Stop control confirms exit; the
                        // scheduler keeps the reservation and routes
                        // unload() here. Loop until Stop acked.
                        serve_slot_controls(&mut supervisor, control_rx, completion_wake.as_ref())
                            .await;
                    }
                    // Confirmed-cleanup failure: supervisor dropped
                    // here (child already stopped/reaped).
                });
            })
            .expect("spawn slot starter thread");
        index
    }

    /// Waits for a detached starter (from a cancelled earlier call)
    /// to finalize this record, then returns the live index.
    /// Bounded by the starter's own health timeouts.
    async fn await_existing_pending(
        &mut self,
        mut index: usize,
        slot_id: &str,
        now_ms: i64,
    ) -> Result<usize, RuntimeError> {
        while self.slots[index].pending {
            self.reconcile_pending();
            if !self.slots[index].pending {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            self.prune_dead();
            if let Some(pos) = self.slots.iter().position(|m| m.slot.id == slot_id) {
                index = pos;
            } else {
                // The joined attempt settled as a confirmed-cleanup
                // failure and `reconcile_pending` recorded it.
                // Surface the breaker's verdict (S-03 review defect
                // 3): a joiner gets the same `CrashLooping` +
                // remaining-seconds refusal a fresh caller would,
                // not a bare `InvalidLaunch`. Falls back to the
                // historical message only if the breaker is not
                // tripped (cannot happen for a recorded failure,
                // kept for defense in depth).
                self.crash_loop_gate(slot_id, now_ms)?;
                return Err(RuntimeError::InvalidLaunch(format!(
                    "slot {slot_id} startup did not complete"
                )));
            }
        }
        if self.slots[index].slot.state == SlotState::Failed {
            // Retained-child failure settled by `reconcile_pending`:
            // same breaker verdict for the joiner (defect 3).
            self.crash_loop_gate(slot_id, now_ms)?;
            return Err(RuntimeError::InvalidLaunch(format!(
                "slot {slot_id} startup failed"
            )));
        }
        Ok(index)
    }

    /// Awaits the pending starter outcome for `slots[index]` and
    /// applies it (Running keeps snapshot+control; retained-child
    /// failure keeps a Failed reservation; confirmed cleanup drops
    /// the reservation). Cancellation of THIS future leaves the
    /// pending record for `reconcile_pending`.
    async fn await_pending_outcome(
        &mut self,
        index: usize,
        now_ms: i64,
    ) -> Result<(), RuntimeError> {
        let outcome = self.slots[index]
            .completion
            .as_mut()
            .expect("pending completion present")
            .await;
        match outcome {
            Ok(outcome) => {
                self.apply_start_outcome(index, outcome, Some(now_ms))?;
                Ok(())
            }
            Err(_) => Err(self.apply_starter_gone(index)),
        }
    }

    /// Applies a parked starter outcome to `slots[index]` (S-29:
    /// the one application shared by the awaited, reconciled, and
    /// polled completion paths). `stamp_ms` is the awaiting
    /// caller's clock (historical await-path behavior: success
    /// stamps `last_used` and clears `pinned`; retained failure
    /// stamps `last_used`); reconcile passes `None` and keeps the
    /// outcome snapshot as parked. Returns the installed `Slot`
    /// on success, the starter's own error on failure (after
    /// breaker/tombstone/reservation bookkeeping).
    fn apply_start_outcome(
        &mut self,
        index: usize,
        outcome: StartOutcome,
        stamp_ms: Option<i64>,
    ) -> Result<Slot, RuntimeError> {
        self.slots[index].completion = None;
        self.slots[index].pending = false;
        self.slots[index].startup_cancel = None;
        let failed_tune = self.slots[index].tune.clone();
        let current_pinned = self.slots[index].slot.pinned;
        let mut rollback = self.slots[index].rollback.take();
        if let Some(spec) = rollback.as_mut() {
            spec.pinned = current_pinned;
        }
        let evicted_victims = std::mem::take(&mut self.slots[index].evicted_victims);
        self.slots[index].held_reserve_bytes = 0;
        match outcome.result {
            Ok(()) => {
                // Success clears the breaker (S-03).
                self.crash_loops.remove(&outcome.slot.id);
                let mut slot = outcome.slot;
                // Live wins (S-05): a successful (re)load removes
                // any tombstone for this id (flap count persists).
                self.clear_tombstone_for(&slot.id);
                transition_slot_state(
                    &mut slot,
                    SlotState::Running,
                    "starter outcome sync refused",
                );
                if let Some(now_ms) = stamp_ms {
                    slot.last_used_at_unix_ms = now_ms;
                }
                // S-31 idle age measures from load COMPLETION,
                // not load start (kept separate from last_used/
                // LRU caller-clock semantics above): a slow
                // startup must not make a just-ready slot
                // instantly idle.
                let completion_ms = crash_loop_completion_ms(
                    self.slots[index].started_at_ms,
                    self.slots[index].load_baseline_instant,
                );
                self.slots[index].ready_at_ms =
                    stamp_ms.map_or(completion_ms, |now_ms| now_ms.max(completion_ms));
                slot.pinned = self.slots[index].slot.pinned;
                self.slots[index].slot = slot.clone();
                self.slots[index].supervisor = None;
                if self.slots[index].restored {
                    self.slots[index].restored = false;
                    self.restored_completions.push(slot.clone());
                }
                self.try_restore_deferred_victims();
                Ok(slot)
            }
            Err(error) => {
                // Post-spawn failure (spawn/health/readiness/
                // sentinel/early-exit): feed the breaker (S-03,
                // S-04). Preflight errors never
                // reach this path — they return before spawn.
                let failed_slot_id = outcome.slot.id.clone();
                let failure_ms = crash_loop_completion_ms(
                    self.slots[index].started_at_ms,
                    self.slots[index].started_instant,
                );
                self.record_crash_loop_failure(&failed_slot_id, failure_ms);
                // Retained-child failures keep the Failed reservation
                // (starter thread owns the child; unload() routes a
                // Stop control there). Confirmed-cleanup failures
                // (no retained child) drop the reservation: detect
                // via TerminationUnconfirmed error kind.
                let retained = matches!(error, RuntimeError::TerminationUnconfirmed { .. });
                if retained {
                    let mut failed = outcome.slot;
                    transition_slot_state(
                        &mut failed,
                        SlotState::Failed,
                        "retained-failure sync refused",
                    );
                    if let Some(now_ms) = stamp_ms {
                        failed.last_used_at_unix_ms = now_ms;
                    }
                    self.slots[index].slot = failed;
                    self.slots[index].supervisor = None;
                    // Keep the rollback spec for a later manual unload;
                    // a retained child still holds the port, so an
                    // immediate rollback respawn is not safe. Restore
                    // evicted victims when their memory fits alongside
                    // the retained child; otherwise defer them until a
                    // later removal/prune frees capacity (never silently
                    // pretend restored).
                    self.slots[index].rollback = rollback;
                    self.restore_evicted_victims(evicted_victims);
                } else {
                    self.slots[index].control = None;
                    self.slots.remove(index);
                    if let Some(old_launch) = rollback {
                        self.spawn_rollback(old_launch, failed_tune);
                    }
                    self.restore_evicted_victims(evicted_victims);
                    self.try_restore_deferred_victims();
                }
                Err(error)
            }
        }
    }

    /// Drops the reservation for a starter that died without
    /// parking an outcome (panic): no child handle survived. This
    /// is a post-spawn failure, so it feeds the breaker (S-03).
    /// Returns the error to surface.
    fn apply_starter_gone(&mut self, index: usize) -> RuntimeError {
        let failed_slot_id = self.slots[index].slot.id.clone();
        let failed_tune = self.slots[index].tune.clone();
        let current_pinned = self.slots[index].slot.pinned;
        let mut rollback = self.slots[index].rollback.take();
        if let Some(spec) = rollback.as_mut() {
            spec.pinned = current_pinned;
        }
        let failure_ms = crash_loop_completion_ms(
            self.slots[index].started_at_ms,
            self.slots[index].started_instant,
        );
        let evicted_victims = std::mem::take(&mut self.slots[index].evicted_victims);
        self.record_crash_loop_failure(&failed_slot_id, failure_ms);
        self.slots.remove(index);
        if let Some(old_launch) = rollback {
            self.spawn_rollback(old_launch, failed_tune);
        }
        self.restore_evicted_victims(evicted_victims);
        self.try_restore_deferred_victims();
        RuntimeError::InvalidLaunch("slot start task terminated without outcome".to_string())
    }

    /// Respawns the previous working launch after a replacement
    /// startup failure and marks the restored record with the failed
    /// replacement tune so repeat requests reuse it instead of
    /// immediately reapplying the failing tune (S-27 rollback).
    fn spawn_rollback(&mut self, old: LaunchSpec, failed_tune: Tune) {
        self.spawn_launch(old, Some(failed_tune));
    }

    /// Shared rollback/eviction-restore launcher: rebuilds the launch
    /// from its previous spec and registers a pending slot (no budget
    /// gate — the caller already holds/restores existing reservations).
    fn spawn_launch(&mut self, old: LaunchSpec, rejected_tune: Option<Tune>) {
        if self.shutting_down {
            warn!(
                slot_id = %old.slot_id,
                "shutdown latched; suppressing rollback/victim respawn"
            );
            return;
        }
        let slot_id = old.slot_id.clone();
        let need = match Self::estimated_bytes(old.recipe.memory.estimated_ram_gib) {
            Ok(need) => need,
            Err(error) => {
                warn!(
                    slot_id = %slot_id,
                    error = %error,
                    "rollback launch estimate failed; slot remains stopped"
                );
                return;
            }
        };
        let load_baseline = Instant::now();
        let now_ms = now_unix_ms();
        match self.build_validated_launch(
            &slot_id,
            &old.recipe,
            &old.tune,
            old.model_path.clone(),
            &old.components,
            old.host.clone(),
            old.port,
            old.mode,
            old.image.clone(),
            need,
            now_ms,
        ) {
            Ok((health_url, readiness_url, command, mut provisional)) => {
                provisional.pinned = old.pinned;
                let tune = old.tune.clone();
                let sentinel = tune.launch.sentinel;
                let engine = old.recipe.engine;
                let health_timeout = old.health_timeout;
                let health_interval = old.health_interval;
                let index = self.register_and_spawn_pending(
                    provisional,
                    tune,
                    command,
                    health_url,
                    readiness_url,
                    sentinel,
                    health_timeout,
                    health_interval,
                    engine,
                    old,
                    None,
                    rejected_tune,
                    0,
                    load_baseline,
                );
                self.slots[index].restored = true;
            }
            Err(error) => warn!(
                slot_id = %slot_id,
                error = %error,
                "rollback launch build failed; slot remains stopped"
            ),
        }
    }

    /// Polls one pending load for a parked starter outcome
    /// without awaiting (S-29): `Some` once the starter finished
    /// (the outcome is applied exactly as the awaited path
    /// applies it, stamped at `stamp_ms`; the starter's own
    /// error is preserved on failure), `None` while still
    /// pending (or when no such pending load exists — callers
    /// distinguish via [`Self::load_pending`]). Live supervisor
    /// snapshots drain first, like reconcile.
    pub fn poll_pending_outcome(
        &mut self,
        slot_id: &str,
        stamp_ms: i64,
    ) -> Option<Result<Slot, RuntimeError>> {
        let index = self
            .slots
            .iter()
            .position(|managed| managed.slot.id == slot_id)?;
        if !self.slots[index].pending {
            return None;
        }
        if self.slots[index].deferred_unload.is_some() {
            return None;
        }
        self.drain_state_snapshots(index);
        match self.slots[index].completion.as_mut() {
            Some(receiver) => match receiver.try_recv() {
                Ok(outcome) => Some(self.apply_start_outcome(index, outcome, Some(stamp_ms))),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => None,
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    Some(Err(self.apply_starter_gone(index)))
                }
            },
            None => None,
        }
    }

    /// Whether a detached starter is still in flight for
    /// `slot_id` (S-29 waiter bookkeeping).
    #[must_use]
    pub fn load_pending(&self, slot_id: &str) -> bool {
        self.slots
            .iter()
            .find(|managed| managed.slot.id == slot_id)
            .is_some_and(|managed| managed.pending)
    }

    /// Schedules cleanup of a pending starter without awaiting its
    /// stop acknowledgement: queues a `Stop` control to the starter
    /// (processed once its startup finishes; the control channel is
    /// unbounded so this never blocks) and remembers the ack for
    /// non-blocking polling via [`Self::poll_pending_unloads`]. The
    /// reservation stays owned until termination is confirmed.
    pub fn schedule_pending_unload(&mut self, slot_id: &str) -> PendingUnloadSchedule {
        let Some(managed) = self
            .slots
            .iter_mut()
            .find(|managed| managed.slot.id == slot_id)
        else {
            return PendingUnloadSchedule::NotLoaded;
        };
        if !managed.pending {
            return PendingUnloadSchedule::NotPending;
        }
        if managed.deferred_unload.is_some() {
            return PendingUnloadSchedule::AlreadyScheduled;
        }
        let (ack_tx, ack_rx) = std::sync::mpsc::channel::<bool>();
        if let Some(control) = &managed.control {
            // If the starter thread already exited, the failed Send
            // drops `ack_tx`, so the receiver below is disconnected
            // and poll_pending_unloads finalizes it immediately.
            let _ = control.send(SlotControl::Stop { ack: ack_tx });
        }
        managed.deferred_unload = Some(ack_rx);
        PendingUnloadSchedule::Scheduled
    }

    /// Non-blocking poll of deferred pending-starter cleanups:
    /// removes records whose stop was confirmed (or whose starter
    /// already confirmed cleanup) and reports failures, keeping
    /// unconfirmed reservations owned.
    pub fn poll_pending_unloads(&mut self) -> Vec<PendingUnloadEvent> {
        let mut events = Vec::new();
        let mut index = 0;
        while index < self.slots.len() {
            if self.slots[index].deferred_unload.is_none() {
                index += 1;
                continue;
            }
            let ack = self.slots[index]
                .deferred_unload
                .as_ref()
                .map(std::sync::mpsc::Receiver::try_recv);
            match ack {
                Some(Ok(true)) => {
                    let removed = self.slots.remove(index);
                    let slot_id = removed.slot.id.clone();
                    self.crash_loops.remove(&slot_id);
                    self.flap_counts.remove(&slot_id);
                    // Pending load was cancelled before it could settle;
                    // restore any LRU victims it had evicted.
                    self.restore_evicted_victims(removed.evicted_victims);
                    events.push(PendingUnloadEvent::Confirmed { slot_id });
                }
                Some(Ok(false)) => {
                    let slot_id = self.slots[index].slot.id.clone();
                    self.slots[index].deferred_unload = None;
                    events.push(PendingUnloadEvent::Failed {
                        slot_id,
                        detail: "starter-thread stop did not confirm exit".to_string(),
                    });
                    index += 1;
                }
                Some(Err(std::sync::mpsc::TryRecvError::Empty)) => {
                    index += 1;
                }
                Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) | None => {
                    // Starter exited without acking Stop. If its
                    // parked outcome already confirmed cleanup (an
                    // error other than retained-child
                    // TerminationUnconfirmed), the record is safe to
                    // drop; otherwise keep the reservation and
                    // report the failure.
                    let completion = self.slots[index]
                        .completion
                        .as_mut()
                        .map(tokio::sync::oneshot::Receiver::try_recv);
                    let completion = match completion {
                        Some(Ok(outcome)) => outcome,
                        Some(Err(tokio::sync::oneshot::error::TryRecvError::Closed)) => {
                            // Starter gone without an outcome: no child
                            // handle survived.
                            let removed = self.slots.remove(index);
                            let slot_id = removed.slot.id.clone();
                            self.crash_loops.remove(&slot_id);
                            self.flap_counts.remove(&slot_id);
                            self.restore_evicted_victims(removed.evicted_victims);
                            events.push(PendingUnloadEvent::Confirmed { slot_id });
                            continue;
                        }
                        Some(Err(tokio::sync::oneshot::error::TryRecvError::Empty)) => {
                            // Outcome not parked yet: wait for the
                            // completion wake; reservation stays owned.
                            index += 1;
                            continue;
                        }
                        None => {
                            if self.slots[index].control.is_none() {
                                // Synthetic ownerless record: nothing to
                                // terminate.
                                let removed = self.slots.remove(index);
                                let slot_id = removed.slot.id.clone();
                                self.crash_loops.remove(&slot_id);
                                self.flap_counts.remove(&slot_id);
                                self.restore_evicted_victims(removed.evicted_victims);
                                events.push(PendingUnloadEvent::Confirmed { slot_id });
                                continue;
                            }
                            let slot_id = self.slots[index].slot.id.clone();
                            self.slots[index].deferred_unload = None;
                            events.push(PendingUnloadEvent::Failed {
                                slot_id,
                                detail: "slot starter control channel closed without completion"
                                    .to_string(),
                            });
                            index += 1;
                            continue;
                        }
                    };
                    if matches!(
                        &completion.result,
                        Err(error) if !matches!(error, RuntimeError::TerminationUnconfirmed { .. })
                    ) {
                        // Confirmed-cleanup failure: the starter already
                        // stopped/reaped its child. Drop the reservation
                        // without a rollback respawn (the converged lineup
                        // no longer wants this binding), but restore the
                        // LRU victims the cancelled load evicted.
                        let removed = self.slots.remove(index);
                        let slot_id = removed.slot.id.clone();
                        self.crash_loops.remove(&slot_id);
                        self.flap_counts.remove(&slot_id);
                        self.restore_evicted_victims(removed.evicted_victims);
                        events.push(PendingUnloadEvent::Confirmed { slot_id });
                    } else {
                        // Starter exited without acking Stop while its
                        // outcome still claims a retained/live child.
                        // Apply the parked outcome normally (no rollback
                        // for a retained failure is added here beyond the
                        // existing outcome semantics) and retain the
                        // reservation; report the cleanup failure.
                        let slot_id = self.slots[index].slot.id.clone();
                        self.slots[index].deferred_unload = None;
                        let _ = self.apply_start_outcome(index, completion, None);
                        events.push(PendingUnloadEvent::Failed {
                            slot_id,
                            detail: "slot starter control channel closed without stop confirmation"
                                .to_string(),
                        });
                        index += 1;
                    }
                }
            }
        }
        self.try_restore_deferred_victims();
        events
    }

    /// Non-mutating snapshot of one retained `Slot` (S-29 waiter
    /// fallback: a load settled by an entry-point reconcile
    /// between waiter registration and poll). No prune — the
    /// retained map is read as-is, like `plan_load`.
    #[must_use]
    pub fn slot_snapshot(&self, slot_id: &str) -> Option<Slot> {
        let managed = self
            .slots
            .iter()
            .find(|managed| managed.slot.id == slot_id)?;
        let mut slot = managed.slot.clone();
        slot.stalled = managed.probe_failures >= STALL_PROBE_FAILURE_THRESHOLD;
        Some(slot)
    }

    /// The crash-loop refusal for `slot_id` at `now_ms`, if the
    /// breaker is currently tripped (S-29 waiter fallback for a
    /// load that settled off the poll path).
    #[must_use]
    pub fn crash_loop_refusal(&self, slot_id: &str, now_ms: i64) -> Option<RuntimeError> {
        self.crash_loop_gate(slot_id, now_ms).err()
    }

    /// Read-only breaker snapshot for every slot id with recorded
    /// consecutive load failures (S-77), sorted by slot id so the
    /// wire shape is deterministic. `retry_after_secs` mirrors
    /// what [`Self::crash_loop_gate`] would refuse right now: the
    /// parked cap while parked, the remaining backoff (ceil
    /// seconds) during backoff, and `None` once the backoff has
    /// expired (half-open — the next attempt proceeds). Ids with
    /// no entry have no recorded failures; callers distinguish
    /// "no record" from these states themselves.
    #[must_use]
    pub fn crash_loop_states(&self, now_ms: i64) -> Vec<SlotBreakerState> {
        let mut states: Vec<SlotBreakerState> = self
            .crash_loops
            .iter()
            .filter(|(_, state)| state.failures > 0)
            .map(|(slot_id, state)| {
                let parked = state.failures >= CRASH_LOOP_PARK_AFTER;
                let retry_after_secs = if parked {
                    Some(CRASH_LOOP_PARKED_RETRY_AFTER_SECS)
                } else {
                    let retry_at_ms = state
                        .last_failure_ms
                        .saturating_add(crash_loop_backoff_ms(state.failures));
                    let remaining_ms = retry_at_ms.saturating_sub(now_ms);
                    if remaining_ms <= 0 {
                        None
                    } else {
                        Some(crash_loop_retry_after_secs(remaining_ms))
                    }
                };
                SlotBreakerState {
                    slot_id: slot_id.clone(),
                    failures: state.failures,
                    parked,
                    retry_after_secs,
                    last_failure_ms: state.last_failure_ms,
                }
            })
            .collect();
        states.sort_by(|left, right| left.slot_id.cmp(&right.slot_id));
        states
    }

    /// Drains the starter's live `Slot` snapshots for
    /// `slots[index]` into the retained record (S-04): only
    /// state+pid cross over (the scheduler copy stays
    /// authoritative for pin/`last_used`); a `Running` snapshot
    /// is capped back to the pre-outcome state while still
    /// pending — the completion outcome is what flips the
    /// record to `Running`.
    fn drain_state_snapshots(&mut self, index: usize) {
        let snapshots: Vec<Slot> = match self.slots[index].state_rx.as_ref() {
            Some(receiver) => {
                let mut drained = Vec::new();
                while let Ok(snapshot) = receiver.try_recv() {
                    drained.push(snapshot);
                }
                drained
            }
            None => Vec::new(),
        };
        for snapshot in snapshots {
            let managed = &mut self.slots[index];
            if snapshot.state != SlotState::Running {
                // Guarded (S-06): snapshots are applied
                // through the legal table (with catch-up for
                // the un-emitted initial `Starting` — see
                // `sync_snapshot_state`); an illegal snapshot
                // is refused (warn-logged) rather than
                // free-assigned over the record.
                sync_snapshot_state(&mut managed.slot, snapshot.state);
            }
            managed.slot.pid = snapshot.pid;
        }
    }

    /// Marks `slot_id` pinned (never evicted) or unpinned.
    ///
    /// Operator reset (S-03): pinning (either value) also clears the
    /// slot id's crash-loop breaker — the operator presumably fixed
    /// the cause, so the next load runs unthrottled. A parked or
    /// backing-off id has no live `Slot`, so a pin that clears a
    /// breaker record succeeds (`Ok`) even with no live `Slot`.
    /// Pinning likewise resets the S-05 flap count for the id —
    /// but ONLY on success (live `Slot`, or a breaker record this
    /// call cleared): a `SlotNotFound` pin changes nothing,
    /// flap count included (the tombstone record itself is
    /// history and is kept either way).
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::SlotNotFound`] when no live `Slot`
    /// has that id and no breaker record exists for it.
    pub fn pin(&mut self, slot_id: &str, pinned: bool) -> Result<(), RuntimeError> {
        self.pin_inner(slot_id, pinned, true)
    }

    /// State-restoration pin (S-05 review M-2): the gateway calls
    /// this when a freshly (re)loaded `Slot` inherits a pin stored
    /// before a restart/death. Restoration is NOT operator intent,
    /// so — unlike [`Self::pin`] — it does NOT reset the flap
    /// count: a slot that died (flap 1), reloads with its stored
    /// pin restored, and dies again must read flap 2. The breaker
    /// reset is kept (it is already cleared by the successful load
    /// that precedes restoration, so it is a no-op in practice).
    ///
    /// # Errors
    ///
    /// Same `SlotNotFound` contract as [`Self::pin`].
    pub fn pin_for_state_restore(
        &mut self,
        slot_id: &str,
        pinned: bool,
    ) -> Result<(), RuntimeError> {
        self.pin_inner(slot_id, pinned, false)
    }

    /// Shared pin implementation: `operator_reset` gates the flap
    /// reset (see `pin` vs `pin_for_state_restore`); the flap is
    /// removed only on a success path, never on `SlotNotFound`.
    fn pin_inner(
        &mut self,
        slot_id: &str,
        pinned: bool,
        operator_reset: bool,
    ) -> Result<(), RuntimeError> {
        self.prune_dead();
        let reset_breaker = self.crash_loops.remove(slot_id).is_some();
        let Some(managed) = self
            .slots
            .iter_mut()
            .find(|managed| managed.slot.id == slot_id)
        else {
            if reset_breaker {
                if operator_reset {
                    self.flap_counts.remove(slot_id);
                }
                return Ok(());
            }
            return Err(RuntimeError::SlotNotFound {
                slot_id: slot_id.to_string(),
            });
        };
        managed.slot.pinned = pinned;
        if operator_reset {
            self.flap_counts.remove(slot_id);
        }
        Ok(())
    }

    /// Updates `last_used_at_unix_ms` for `slot_id` to `now_ms`.
    ///
    /// Returns `false` (changing nothing) for an unknown or dead
    /// `Slot`, or when `now_ms` is negative.
    pub fn touch(&mut self, slot_id: &str, now_ms: i64) -> bool {
        if now_ms < 0 {
            return false;
        }
        self.prune_dead();
        match self
            .slots
            .iter_mut()
            .find(|managed| managed.slot.id == slot_id)
        {
            Some(managed) => {
                managed.slot.last_used_at_unix_ms = now_ms;
                true
            }
            None => false,
        }
    }

    /// Stops the slot at `index` through its owning supervisor
    /// (starter-thread control channel when present, else the local
    /// supervisor). Returns `Ok(())` only when exit is confirmed;
    /// `TerminationUnconfirmed` retains the record for retry.
    async fn stop_managed(&mut self, index: usize) -> Result<(), RuntimeError> {
        let slot_id = self.slots[index].slot.id.clone();
        if let Some(control) = self.slots[index].control.clone() {
            let (ack_tx, ack_rx) = std::sync::mpsc::channel::<bool>();
            if control.send(SlotControl::Stop { ack: ack_tx }).is_err() {
                // Starter thread gone: fall through to local check —
                // a dead starter with a retained record is treated
                // as unconfirmed (never silently dropped).
                return Err(RuntimeError::TerminationUnconfirmed {
                    slot_id,
                    detail: "slot starter thread is gone; exit unconfirmed".to_string(),
                });
            }
            // Bounded wait derived from the lifecycle budgets
            // (S-06): one unload worst case (terminate calls +
            // stop grace + reap) — the starter's own stop() is
            // bounded by exactly those phases.
            return match tokio::time::timeout(
                Duration::from_secs(lifecycle_timeout_s(0, 1)),
                async move { ack_rx.recv().unwrap_or(false) },
            )
            .await
            {
                Ok(true) => Ok(()),
                _ => Err(RuntimeError::TerminationUnconfirmed {
                    slot_id,
                    detail: "starter-thread stop did not confirm exit".to_string(),
                }),
            };
        }
        match &mut self.slots[index].supervisor {
            Some(supervisor) => supervisor.stop().await,
            None => Err(RuntimeError::TerminationUnconfirmed {
                slot_id,
                detail: "slot has no owning supervisor".to_string(),
            }),
        }
    }

    /// Liveness poll for the slot at `index`, via its owner (S-05:
    /// carries exit info for the tombstone). Pending starts count
    /// as live (the starter owns them; their outcomes are load
    /// results, not deaths).
    fn managed_poll(&mut self, index: usize) -> SlotPoll {
        if self.slots[index].pending {
            return SlotPoll::assume_running();
        }
        if let Some(control) = &self.slots[index].control {
            let (ack_tx, ack_rx) = std::sync::mpsc::channel::<SlotPoll>();
            if control.send(SlotControl::Poll { ack: ack_tx }).is_ok() {
                // Poll is synchronous-ish on the starter thread; a
                // short bounded wait avoids stalling prune in sync
                // contexts. Timeout => assume running (fail-safe:
                // never prune a maybe-live slot).
                return ack_rx
                    .recv_timeout(std::time::Duration::from_millis(200))
                    .unwrap_or_else(|_| SlotPoll::assume_running());
            }
            // Channel closed: starter gone => dead, exit unconfirmed.
            return SlotPoll {
                running: false,
                exit_code: None,
                exit_signal: None,
                exit_status: None,
                starter_gone: true,
            };
        }
        match &mut self.slots[index].supervisor {
            Some(supervisor) => {
                let running = supervisor.is_running();
                let (exit_code, exit_signal, exit_status) = supervisor
                    .last_exit_info()
                    .map_or((None, None, None), |(code, signal, status)| {
                        (code, signal, Some(status))
                    });
                SlotPoll {
                    running,
                    exit_code,
                    exit_signal,
                    exit_status,
                    starter_gone: false,
                }
            }
            None => SlotPoll {
                running: false,
                exit_code: None,
                exit_signal: None,
                exit_status: None,
                starter_gone: true,
            },
        }
    }

    /// Stops and removes `slot_id` if loaded.
    ///
    /// Returns `Ok(false)` when no live `Slot` has that id.
    ///
    /// # Errors
    ///
    /// Propagates the supervisor stop error.
    /// Records the start of an in-flight request on `slot_id`.
    /// In-use Slots are eviction-protected until [`Self::unmark_in_use`].
    /// Returns `false` for unknown/dead slots.
    pub fn mark_in_use(&mut self, slot_id: &str) -> bool {
        self.prune_dead();
        match self
            .slots
            .iter_mut()
            .find(|managed| managed.slot.id == slot_id)
        {
            Some(managed) => {
                managed.users = managed.users.saturating_add(1);
                true
            }
            None => false,
        }
    }

    /// Records one completed inference request's outcome on the
    /// live `Slot` (S-37 live counters): success increments
    /// `requests_served`, failure `requests_failed`; `ttft_ms`
    /// (when measured) becomes the last-TTFT stamp. Returns
    /// `false` for unknown slots (already evicted/unloaded).
    pub fn record_request_outcome(
        &mut self,
        slot_id: &str,
        success: bool,
        ttft_ms: Option<f64>,
    ) -> bool {
        match self
            .slots
            .iter_mut()
            .find(|managed| managed.slot.id == slot_id)
        {
            Some(managed) => {
                if success {
                    managed.slot.requests_served = managed.slot.requests_served.saturating_add(1);
                } else {
                    managed.slot.requests_failed = managed.slot.requests_failed.saturating_add(1);
                }
                if let Some(ttft) = ttft_ms
                    && ttft.is_finite()
                    && ttft >= 0.0
                {
                    managed.slot.last_ttft_ms = Some(ttft);
                }
                true
            }
            None => false,
        }
    }

    /// Releases one in-flight request previously recorded with
    /// [`Self::mark_in_use`]. Returns `false` for unknown slots.
    pub fn unmark_in_use(&mut self, slot_id: &str) -> bool {
        match self
            .slots
            .iter_mut()
            .find(|managed| managed.slot.id == slot_id)
        {
            Some(managed) => {
                managed.users = managed.users.saturating_sub(1);
                if managed.users == 0 {
                    managed.idle_since_ms = now_unix_ms();
                }
                true
            }
            None => false,
        }
    }

    /// Whether `slot_id` currently serves in-flight requests.
    #[must_use]
    pub fn in_use_count(&mut self, slot_id: &str) -> u32 {
        self.prune_dead();
        self.slots
            .iter()
            .find(|managed| managed.slot.id == slot_id)
            .map_or(0, |managed| managed.users)
    }

    /// Stops and removes `slot_id` if loaded.
    ///
    /// Returns `Ok(true)` when this call removed a live `Slot` or
    /// cleared operator-resettable state for the id (crash-loop
    /// breaker record, and/or S-05 tombstone record — an unload of
    /// a tombstone-only id is the operator explicitly clearing the
    /// dead-`Slot` record, so it removes the tombstone and resets
    /// the flap count, symmetric with the breaker reset); `Ok(false)`
    /// only for a truly unknown id. The entry-point prune above may
    /// first tombstone a `Slot` that died on its own; the
    /// tombstone-only branch then clears that just-recorded record
    /// as part of this same operator action.
    ///
    /// # Errors
    ///
    /// Propagates the supervisor stop error (record retained).
    pub async fn unload(&mut self, slot_id: &str) -> Result<bool, RuntimeError> {
        self.prune_dead();
        let Some(index) = self
            .slots
            .iter()
            .position(|managed| managed.slot.id == slot_id)
        else {
            // No live `Slot`: clearing a breaker record (S-03) or
            // a tombstone record (S-05 operator cleanup, M-1) is
            // an operator reset — flap included — and reports
            // `Ok(true)`; a truly unknown id stays `Ok(false)`.
            let reset_breaker = self.crash_loops.remove(slot_id).is_some();
            let cleared_tombstone = self.remove_tombstones_for(slot_id);
            let cleared = reset_breaker || cleared_tombstone;
            if cleared {
                self.flap_counts.remove(slot_id);
            }
            return Ok(cleared);
        };
        if self.slots[index].deferred_unload.is_some() {
            return Err(RuntimeError::TerminationUnconfirmed {
                slot_id: slot_id.to_string(),
                detail: "pending-start cleanup already in progress".to_string(),
            });
        }
        self.stop_managed(index).await?;
        let removed = self.slots.remove(index);
        // Confirmed stop: clear the breaker (S-03). A failed stop
        // propagates above and keeps both record and breaker.
        // Explicit unload of a live `Slot` is an operator action,
        // NOT a death (S-05): no tombstone is recorded here. (Had
        // the child died on its own before this call, the
        // entry-point prune above would have tombstoned and
        // removed it, taking the tombstone-only branch instead —
        // reaching here means the child was alive at prune time
        // and this stop is the deliberate cause of exit.)
        self.crash_loops.remove(slot_id);
        self.flap_counts.remove(slot_id);
        // Unload can cancel a pending load or clear a retained-failure
        // reservation before its evicted LRU victims were restored;
        // restore them now that capacity is freed.
        self.restore_evicted_victims(removed.evicted_victims);
        self.try_restore_deferred_victims();
        Ok(true)
    }

    /// THE dispatch-readiness predicate (S-04): the single
    /// definition of whether a `Slot` may receive gateway
    /// dispatch. Adapted from Hal0's ready-set seam
    /// (`slots/state.py` `is_ready_for_dispatch`): only a `Slot`
    /// whose layered readiness completed (`Running`) is
    /// dispatchable — `Pending`/`Starting`/`Warming` (health ok,
    /// readiness or sentinel still running), `Stopping`,
    /// `Stopped`, and `Failed` are all refused. The gateway
    /// consumes this predicate (scheduler worker pre/post-load
    /// checks) and maps a refusal to its structured not-ready
    /// error; no other crate re-derives the rule. This is the
    /// only definition in the workspace (grep-provable — see
    /// `docs/NOTES.md`, S-04).
    #[must_use]
    pub fn is_ready_for_dispatch(slot: &Slot) -> bool {
        slot.state == SlotState::Running
    }

    /// Snapshots of live `Slots`, sorted by
    /// `last_used_at_unix_ms` ascending (LRU first, ties broken by
    /// slot id). Dead `Slots` are pruned first.
    #[must_use]
    pub fn list_slots(&mut self) -> Vec<Slot> {
        self.prune_dead();
        let mut slots: Vec<Slot> = self
            .slots
            .iter()
            .map(|managed| {
                let mut slot = managed.slot.clone();
                // `stalled` is the scheduler's probe-derived view
                // (S-05), never whatever a stale snapshot carried.
                slot.stalled = managed.probe_failures >= STALL_PROBE_FAILURE_THRESHOLD;
                slot
            })
            .collect();
        slots.sort_by(|left, right| {
            left.last_used_at_unix_ms
                .cmp(&right.last_used_at_unix_ms)
                .then_with(|| left.id.cmp(&right.id))
        });
        slots
    }

    /// Snapshot of log lines retained for `slot_id`, oldest first.
    ///
    /// Locally-owned supervisors answer from their ring buffer.
    /// Starter-owned Slots (the normal post-start shape: the
    /// starter thread owns the supervisor for the Slot's whole
    /// life) are queried over the `SlotControl::Logs` channel and
    /// the reply is awaited with a bounded `recv_timeout` — the
    /// same blocking-receive shape `managed_poll` uses for
    /// `Poll`, confined to the scheduler worker thread. Still-
    /// starting Slots have no serving control loop yet and yield
    /// an empty list. Returns `None` when no Slot has that id.
    #[must_use]
    pub fn logs_for(&self, slot_id: &str) -> Option<Vec<String>> {
        self.log_snapshot_for(slot_id)
            .map(|snapshot| snapshot.lines)
    }

    /// Monotonic log snapshot for `slot_id`, oldest first with the
    /// ring's sequence head. Same ownership/channel rules as
    /// [`Self::logs_for`]; still-starting slots yield an empty snapshot.
    #[must_use]
    pub fn log_snapshot_for(&self, slot_id: &str) -> Option<SlotLogSnapshot> {
        let managed = self
            .slots
            .iter()
            .find(|managed| managed.slot.id == slot_id)?;
        if managed.pending {
            return Some(SlotLogSnapshot::default());
        }
        if let Some(supervisor) = &managed.supervisor {
            return Some(supervisor.log_snapshot());
        }
        if let Some(control) = &managed.control {
            let (ack_tx, ack_rx) = std::sync::mpsc::channel::<SlotLogSnapshot>();
            if control.send(SlotControl::Logs { ack: ack_tx }).is_ok() {
                let snapshot = ack_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap_or_default();
                return Some(snapshot);
            }
        }
        Some(SlotLogSnapshot::default())
    }

    /// Finalizes any pending starts whose detached starter task has
    /// finished (including after the original caller cancelled).
    /// Completed outcomes install their retained supervisor; failed
    /// starts with retained children stay as Failed reservations
    /// for unload()/retry; confirmed-cleanup failures are removed.
    /// Still-pending records are left untouched (and protected from
    /// eviction). Runs at scheduler entry points; sync via `try_recv`.
    pub fn reconcile_pending(&mut self) {
        for index in (0..self.slots.len()).rev() {
            if !self.slots[index].pending || self.slots[index].deferred_unload.is_some() {
                continue;
            }
            // Drain live supervisor snapshots (S-04) so `Starting`/
            // `Warming` are observable on the pending record.
            self.drain_state_snapshots(index);
            let outcome = match self.slots[index].completion.as_mut() {
                Some(receiver) => match receiver.try_recv() {
                    Ok(outcome) => Some(outcome),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => None,
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        // Starter thread died without sending: drop
                        // reservation (no supervisor handle survived).
                        self.apply_starter_gone(index);
                        continue;
                    }
                },
                None => None,
            };
            let Some(outcome) = outcome else { continue };
            // No caller stamp on this path (S-29 shared applicator):
            // the outcome snapshot installs as parked.
            let _ = self.apply_start_outcome(index, outcome, None);
        }
    }

    /// Removes `Slots` whose child exited while `Running` or
    /// `Starting`. Polled supervisors reap exited children through
    /// `try_wait`, so a pruned crash leaves no zombie behind.
    /// Every pruned death records a [`SlotTombstone`] (S-05) —
    /// see [`Self::prune_dead_at`].
    pub fn prune_dead(&mut self) {
        let _ = self.prune_dead_at(now_unix_ms());
    }

    /// `prune_dead` stamped with `now_ms`, returning the tombstones
    /// recorded by THIS prune (S-05). This is the single
    /// death-discovery site for live `Slot`s: entry-point prunes
    /// (every public method) and the watchdog tick all funnel here,
    /// and the record is removed from the live map in the same
    /// pass, so a death is tombstoned exactly once (a defensive
    /// slot-id+pid dedupe in `record_tombstone` covers any future
    /// re-presentation). Pending starts are never tombstoned here:
    /// `managed_poll` reports them live, and their failures are load
    /// failures (breaker business, `reconcile_pending`), including
    /// a `Warming` child that dies mid-readiness — the supervisor
    /// converts that to a readiness load failure. Retained
    /// `Failed` reservations likewise stay untombstoned.
    fn prune_dead_at(&mut self, now_ms: i64) -> Vec<SlotTombstone> {
        self.reconcile_pending();
        let mut recorded = Vec::new();
        let mut index = self.slots.len();
        while index > 0 {
            index -= 1;
            if !matches!(
                self.slots[index].slot.state,
                SlotState::Running | SlotState::Starting | SlotState::Warming
            ) {
                continue;
            }
            let poll = self.managed_poll(index);
            if poll.running {
                continue;
            }
            let pruned_slot = self.slots[index].slot.clone();
            if let Some(tombstone) = self.record_tombstone(
                &pruned_slot.id,
                Some(pruned_slot.recipe_id.clone()),
                pruned_slot.pid,
                pruned_slot.state,
                &poll,
                now_ms,
            ) {
                recorded.push(tombstone);
            }
            self.slots.remove(index);
        }
        self.try_restore_deferred_victims();
        recorded
    }

    /// Records one death in the tombstone ring (S-05): increments
    /// the per-id flap count, logs a `warn!` lifecycle event
    /// (every death logs — never silent suppression), and evicts
    /// FIFO beyond [`SLOT_TOMBSTONE_RING_CAPACITY`]. Returns
    /// `None` when the same slot-id+pid death is already recorded
    /// (dedupe: counted and logged once per actual death).
    fn record_tombstone(
        &mut self,
        slot_id: &str,
        recipe_id: Option<String>,
        pid: Option<u32>,
        state_at_death: SlotState,
        poll: &SlotPoll,
        now_ms: i64,
    ) -> Option<SlotTombstone> {
        if pid.is_some()
            && self
                .tombstones
                .iter()
                .any(|existing| existing.slot_id == slot_id && existing.pid == pid)
        {
            return None;
        }
        let flap_count = {
            let count = self.flap_counts.entry(slot_id.to_string()).or_insert(0);
            *count = count.saturating_add(1);
            *count
        };
        let last_error = if poll.starter_gone {
            "slot starter thread gone; child exit unconfirmed".to_string()
        } else if let Some(status) = &poll.exit_status {
            format!("child exited: {status}")
        } else {
            format!("child exited while {state_at_death:?}")
        };
        warn!(
            slot_id,
            recipe_id = recipe_id.as_deref().unwrap_or(""),
            pid = ?pid,
            state_at_death = ?state_at_death,
            exit_code = ?poll.exit_code,
            exit_signal = ?poll.exit_signal,
            exit_status = poll.exit_status.as_deref().unwrap_or(""),
            flap_count,
            last_error = %last_error,
            "slot died and was pruned; tombstone recorded"
        );
        let tombstone = SlotTombstone {
            slot_id: slot_id.to_string(),
            recipe_id,
            pid,
            last_error,
            died_at_ms: now_ms,
            exit_code: poll.exit_code,
            exit_signal: poll.exit_signal,
            exit_status: poll.exit_status.clone(),
            flap_count,
        };
        self.tombstones.push_back(tombstone.clone());
        while self.tombstones.len() > SLOT_TOMBSTONE_RING_CAPACITY {
            self.tombstones.pop_front();
        }
        // M-3: counted here so EVERY discovery path (entry-point
        // prunes included) is visible to the next tick's sweep.
        self.tombstones_unacked = self.tombstones_unacked.saturating_add(1);
        self.pending_tombstones.push_back(tombstone.clone());
        Some(tombstone)
    }

    /// Removes tombstones for `slot_id` (S-05): a successful
    /// (re)load means live wins over the death record. The flap
    /// count is NOT reset here (see `flap_counts`).
    fn clear_tombstone_for(&mut self, slot_id: &str) {
        if self.remove_tombstones_for(slot_id) {
            info!(slot_id, "slot reloaded; tombstone cleared (live wins)");
        }
    }

    /// Drops every tombstone for `slot_id`; returns whether any
    /// existed (S-05 review M-1: the operator-cleanup half of
    /// `unload` on a tombstone-only id).
    fn remove_tombstones_for(&mut self, slot_id: &str) -> bool {
        let before = self.tombstones.len();
        self.tombstones.retain(|t| t.slot_id != slot_id);
        self.tombstones.len() != before
    }

    /// Retained tombstones, oldest first (S-05). Dead `Slot`s are
    /// pruned first (wall-clock stamped, like every entry point),
    /// so a death discovered by this call is included. In-memory
    /// only (v1): the ring does not survive a restart.
    #[must_use]
    pub fn tombstones(&mut self) -> Vec<SlotTombstone> {
        self.prune_dead();
        self.tombstones.iter().cloned().collect()
    }

    /// Tombstones recorded since the sweep consumer last acked
    /// (S-05 review M-3): > 0 means deaths were discovered (by the
    /// tick OR any entry-point prune) whose persisted-row sweep
    /// has not run yet. The gateway worker checks this on every
    /// tick, sweeps when nonzero, then acks the count it saw.
    #[must_use]
    pub const fn unacked_tombstone_count(&self) -> u64 {
        self.tombstones_unacked
    }

    /// Acks `count` swept tombstones (saturating): callers pass the
    /// [`Self::unacked_tombstone_count`] they observed before
    /// sweeping, so deaths recorded during the sweep (possible
    /// for non-serialized callers) stay unacked for the next tick.
    pub fn ack_tombstones(&mut self, count: u64) {
        self.tombstones_unacked = self.tombstones_unacked.saturating_sub(count);
    }

    /// Drains deaths recorded since the last drain (S-41
    /// review): the gateway worker publishes these on the bus
    /// regardless of which entry point discovered the death.
    pub fn drain_pending_tombstones(&mut self) -> Vec<SlotTombstone> {
        self.pending_tombstones.drain(..).collect()
    }

    /// Idle-TTL evictions since the consumer last acked a sweep
    /// (S-31 review), mirroring [`Self::unacked_tombstone_count`].
    #[must_use]
    pub fn unacked_eviction_count(&self) -> u64 {
        self.evictions_unacked
    }

    /// Acks `n` swept idle-TTL evictions (S-31 review).
    pub fn ack_evictions(&mut self, n: u64) {
        self.evictions_unacked = self.evictions_unacked.saturating_sub(n);
    }

    /// Overrides the watchdog probe timeout (S-05; tests use short
    /// values against hanging fakes). Zero is ignored (the default
    /// stands) — a zero timeout would flag every `Slot` stalled.
    pub fn set_watchdog_probe_timeout(&mut self, timeout: Duration) {
        if !timeout.is_zero() {
            self.probe_timeout = timeout;
        }
    }

    /// One watchdog tick (S-05): reconcile + prune (recording
    /// tombstones via `prune_dead_at(now_ms)`), then re-probe the
    /// health URL of every live `Running`, non-pending, idle
    /// `Slot` (sequentially; the live set is a handful of `Slot`s).
    ///
    /// Probe scope, deliberately narrow (Hal0 watchdog pattern):
    /// pending/`Starting`/`Warming` `Slot`s are judged on child
    /// liveness only (the prune above), never probed — a `Warming`
    /// `Slot` is legitimately not answering yet; `Slot`s serving
    /// in-flight requests (`users > 0`) are skipped because a long
    /// run holds health down by itself. A failed probe increments
    /// the streak; at [`STALL_PROBE_FAILURE_THRESHOLD`] consecutive
    /// failures the `Slot` reports `stalled` (warn-logged once on
    /// entry, info-logged on recovery) — it is NOT killed and NOT
    /// dispatch-gated on this flag. A child that dies during its
    /// probe is pruned on the next tick.
    ///
    /// Returns the tombstones recorded by this tick. (The gateway
    /// worker's persisted-row sweep keys off
    /// [`Self::unacked_tombstone_count`] instead, so deaths
    /// discovered by entry-point prunes between ticks are swept
    /// by the next tick too — review M-3.)
    ///
    /// Worst-case duration (sequential by design — the live `Slot`
    /// set is a handful; parallelizing probes is deliberately not
    /// done): prune polls are bounded at 200ms per `Slot` only
    /// when a starter thread wedges without acking (normal polls
    /// reply promptly), and probes cost at most `probe_timeout`
    /// (2s default) per Running-idle `Slot`. So a worst-wedged
    /// tick approaches `N_slots × 200ms + N_running_idle × 2s`;
    /// a healthy tick is milliseconds plus fast local probes.
    pub async fn watchdog_tick(&mut self, now_ms: i64) -> Vec<SlotTombstone> {
        let mut recorded = self.prune_dead_at(now_ms);
        // Probe candidates by index: no `Slot` is added/removed
        // during probes (only this `&mut` scheduler mutates the
        // vec), so indices stay valid across the awaits.
        let candidates: Vec<usize> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, managed)| {
                !managed.pending
                    && managed.slot.state == SlotState::Running
                    && managed.users == 0
                    && managed.health_url.is_some()
            })
            .map(|(index, _)| index)
            .collect();
        for index in candidates {
            let (slot_id, url) = match &self.slots[index].health_url {
                Some(url) => (self.slots[index].slot.id.clone(), url.clone()),
                None => continue,
            };
            if self.probe_health_ok(&url).await {
                let managed = &mut self.slots[index];
                if managed.slot.stalled {
                    info!(
                        slot_id = %slot_id,
                        "slot health probe recovered; stalled flag cleared"
                    );
                }
                managed.probe_failures = 0;
                managed.slot.stalled = false;
            } else {
                let managed = &mut self.slots[index];
                managed.probe_failures = managed.probe_failures.saturating_add(1);
                let newly_stalled = managed.probe_failures >= STALL_PROBE_FAILURE_THRESHOLD
                    && !managed.slot.stalled;
                managed.slot.stalled = managed.probe_failures >= STALL_PROBE_FAILURE_THRESHOLD;
                if newly_stalled {
                    warn!(
                        slot_id = %slot_id,
                        consecutive_failures = managed.probe_failures,
                        health_url = %url,
                        "slot health probe failing repeatedly; flagged stalled (not killed)"
                    );
                }
            }
        }
        // S-31 idle-TTL sweep: evict unpinned, unused,
        // non-pending Running slots idle past the TTL. Pinned,
        // in-use, and pending slots are never touched; the
        // warn line is the lifecycle event for the eviction
        // (a deliberate stop, not a death — no tombstone).
        if !self.idle_ttl.is_zero() {
            let ttl_ms = i64::try_from(self.idle_ttl.as_millis()).unwrap_or(i64::MAX);
            let expired: Vec<String> = self
                .slots
                .iter()
                .filter(|managed| {
                    !managed.pending
                        && managed.users == 0
                        && !managed.slot.pinned
                        && managed.slot.state == SlotState::Running
                        && now_ms.saturating_sub(
                            managed
                                .ready_at_ms
                                .max(managed.slot.last_used_at_unix_ms)
                                .max(managed.idle_since_ms),
                        ) > ttl_ms
                })
                .map(|managed| managed.slot.id.clone())
                .collect();
            // A slot that died during the probes above must be
            // classified as a death (tombstone + flap), not a
            // deliberate eviction: re-prune before any stop.
            let deaths = self.prune_dead_at(now_ms);
            recorded.extend(deaths);
            for slot_id in expired {
                warn!(
                    slot_id = %slot_id,
                    idle_ttl_secs = self.idle_ttl.as_secs(),
                    "slot idle beyond TTL; evicting"
                );
                // Automatic eviction, NOT operator unload: stop
                // and remove like capacity eviction, preserving
                // flap/breaker history (operator-only reset).
                let Some(index) = self
                    .slots
                    .iter()
                    .position(|managed| managed.slot.id == slot_id)
                else {
                    continue;
                };
                match self.stop_managed(index).await {
                    Ok(()) => {
                        self.slots.remove(index);
                        self.evictions_unacked = self.evictions_unacked.saturating_add(1);
                    }
                    Err(error) => {
                        warn!(
                            slot_id = %slot_id,
                            error = %error,
                            "idle-TTL eviction stop failed (slot retained)"
                        );
                    }
                }
            }
        }
        recorded
    }

    /// One bounded health probe: success status within the probe
    /// timeout counts healthy; transport error, timeout (hung
    /// peer), and non-success status all count as failures.
    async fn probe_health_ok(&self, url: &str) -> bool {
        let poll = async {
            self.health_client
                .get(url)
                .send()
                .await
                .is_ok_and(|response| response.status().is_success())
        };
        tokio::time::timeout(self.probe_timeout, poll)
            .await
            .unwrap_or(false)
    }

    fn used_bytes_unpruned(&self) -> u64 {
        self.used_bytes_unpruned_excluding(None)
    }

    fn used_bytes_unpruned_excluding(&self, exclude_slot_id: Option<&str>) -> u64 {
        self.slots
            .iter()
            .filter(|managed| Some(managed.slot.id.as_str()) != exclude_slot_id)
            .fold(0_u64, |total, managed| {
                total
                    .saturating_add(managed.slot.estimated_ram_bytes)
                    .saturating_add(managed.held_reserve_bytes)
            })
    }

    /// Bytes that can never be evicted right now: pinned Slots plus
    /// Slots with in-flight requests and pending starts.
    fn protected_used_bytes_excluding(&self, exclude_slot_id: Option<&str>) -> u64 {
        self.slots
            .iter()
            .filter(|managed| Some(managed.slot.id.as_str()) != exclude_slot_id)
            .filter(|managed| managed.slot.pinned || managed.users > 0 || managed.pending)
            .fold(0_u64, |total, managed| {
                total
                    .saturating_add(managed.slot.estimated_ram_bytes)
                    .saturating_add(managed.held_reserve_bytes)
            })
    }

    /// All evictable `Slots` (idle: unpinned, `users == 0`,
    /// non-pending) in LRU eviction order — oldest
    /// `last_used_at_unix_ms` first, ties broken by slot id
    /// (S-19: the single ordering both the admission evaluation
    /// and the eviction loop consume), optionally excluding one
    /// slot id (S-27 replacement preflight).
    fn evictable_candidates_excluding(
        &self,
        exclude_slot_id: Option<&str>,
    ) -> Vec<EvictionCandidate> {
        let mut candidates: Vec<EvictionCandidate> = self
            .slots
            .iter()
            .filter(|managed| Some(managed.slot.id.as_str()) != exclude_slot_id)
            .filter(|managed| !managed.slot.pinned && managed.users == 0 && !managed.pending)
            .map(|managed| EvictionCandidate {
                slot_id: managed.slot.id.clone(),
                estimated_ram_bytes: managed.slot.estimated_ram_bytes,
                last_used_at_unix_ms: managed.slot.last_used_at_unix_ms,
                priority: managed.priority,
            })
            .collect();
        candidates.sort_by(|left, right| {
            left.priority
                .cmp(&right.priority)
                .then_with(|| left.last_used_at_unix_ms.cmp(&right.last_used_at_unix_ms))
                .then_with(|| left.slot_id.cmp(&right.slot_id))
        });
        candidates
    }

    fn lru_victim_index_excluding(&self, exclude_slot_id: Option<&str>) -> Option<usize> {
        let first = self
            .evictable_candidates_excluding(exclude_slot_id)
            .into_iter()
            .next()?;
        self.slots
            .iter()
            .position(|managed| managed.slot.id == first.slot_id)
    }
}

/// Guarded `Slot` state move for scheduler-side sync sites
/// (S-06): snapshots/outcomes are supervisor-authoritative, so
/// the target is applied through [`Slot::transition`] — a no-op
/// when the record already carries it, warn-logged and refused
/// when illegal. Never forced: forcing is reserved for the
/// supervisor's confirmed-cleanup completion.
fn transition_slot_state(slot: &mut Slot, to: SlotState, context: &str) {
    if slot.state == to {
        return;
    }
    if let Err(error) = slot.transition(to, false) {
        warn!(
            slot_id = %slot.id,
            from = %slot.state.as_str(),
            to = %to.as_str(),
            "{context}: {error}"
        );
    }
}

/// Snapshot catch-up for pending records (S-06 companion): the
/// supervisor assigns the initial `Starting` directly (no sink
/// emission), so the first emitted snapshot a `Pending` record
/// sees may already be `Warming` (or `Failed`) — phases ahead of
/// it. Replay the missed legal step (`Pending -> Starting`) on
/// the way, so the record only ever moves along legal edges;
/// anything else is refused warn-logged via
/// [`transition_slot_state`].
fn sync_snapshot_state(slot: &mut Slot, snapshot_state: SlotState) {
    if slot.state == SlotState::Pending
        && matches!(snapshot_state, SlotState::Warming | SlotState::Failed)
    {
        transition_slot_state(
            slot,
            SlotState::Starting,
            "pending snapshot catch-up refused",
        );
    }
    transition_slot_state(slot, snapshot_state, "pending snapshot sync refused");
}

/// Wall-clock Unix epoch milliseconds for entry-point prune
/// stamps (S-05 tombstones discovered outside `watchdog_tick`'s
/// caller-supplied clock). Saturating like the other stamps.
fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Whole seconds until retry for a backoff with `remaining_ms`
/// left (S-03): ceil to seconds, never 0 while backing off.
/// Overflow-safe at the `i64` boundary (review defect 4): the
/// saturating add keeps `remaining_ms + 999` from wrapping.
fn crash_loop_retry_after_secs(remaining_ms: i64) -> u64 {
    u64::try_from(remaining_ms.saturating_add(999) / 1_000)
        .unwrap_or(1)
        .max(1)
}

/// Failure-completion stamp (S-03, review defect 1): the spawning
/// call's synthetic `started_at_ms` plus the attempt's real elapsed
/// time. In production the caller's `now_ms` is wall-clock sampled
/// at attempt start, so this lands on the wall-clock completion
/// instant; a 300s health-timeout attempt therefore starts its
/// backoff at completion instead of having the backoff window
/// already consumed by the attempt itself. Saturating throughout.
/// `begin_load` argument validation, extracted to keep the
/// load path itself under the line limit.
fn validate_begin_load(slot_id: &str, now_ms: i64) -> Result<(), RuntimeError> {
    if slot_id.is_empty() || slot_id.chars().any(char::is_whitespace) {
        return Err(RuntimeError::InvalidLaunch(format!(
            "invalid slot id: {slot_id:?}"
        )));
    }
    if now_ms < 0 {
        return Err(RuntimeError::InvalidLaunch(format!(
            "slot {slot_id} last_used must not be negative: {now_ms}"
        )));
    }
    Ok(())
}

fn crash_loop_completion_ms(started_at_ms: i64, started_instant: Instant) -> i64 {
    let elapsed_ms = i64::try_from(started_instant.elapsed().as_millis()).unwrap_or(i64::MAX);
    started_at_ms.saturating_add(elapsed_ms)
}

/// Exponential crash-loop backoff (S-03) in milliseconds after
/// `failures` consecutive failures:
/// `min(BASE * 2^(failures-1), MAX)`. Zero failures back off by 0.
/// Parked ids (`failures >= CRASH_LOOP_PARK_AFTER`) return the cap
/// for completeness; the gate refuses them outright regardless.
fn crash_loop_backoff_ms(failures: u32) -> i64 {
    if failures == 0 {
        return 0;
    }
    let mut backoff = CRASH_LOOP_BASE_BACKOFF_MS;
    for _ in 1..failures {
        backoff = backoff.saturating_mul(2).min(CRASH_LOOP_MAX_BACKOFF_MS);
        if backoff >= CRASH_LOOP_MAX_BACKOFF_MS {
            break;
        }
    }
    backoff.min(CRASH_LOOP_MAX_BACKOFF_MS)
}

/// Converts an estimated-RAM figure in `GiB` (`1024^3` bytes) to
/// bytes, rounding up so any positive estimate accounts for at
/// least one byte.
///
/// # Errors
///
/// Returns [`RuntimeError::InvalidLaunch`] when `ram_gib` is not
/// positive and finite, rounds to zero bytes, or overflows `u64`.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn estimated_bytes(ram_gib: f64) -> Result<u64, RuntimeError> {
    if !ram_gib.is_finite() || ram_gib <= 0.0 {
        return Err(RuntimeError::InvalidLaunch(format!(
            "estimated_ram_gib must be positive and finite: {ram_gib}"
        )));
    }
    let ceil_bytes = (ram_gib * 1_073_741_824.0).ceil();
    // 2^64 as `f64`: any larger finite ceiling overflows `u64`.
    if ceil_bytes >= 18_446_744_073_709_551_616.0 {
        return Err(RuntimeError::InvalidLaunch(format!(
            "estimated_ram_gib overflows u64 bytes: {ram_gib}"
        )));
    }
    // Checked above: finite, `> 0`, ceiling already applied, and
    // `< 2^64`, so the cast cannot truncate or lose a sign.
    let bytes = ceil_bytes as u64;
    if bytes == 0 {
        return Err(RuntimeError::InvalidLaunch(format!(
            "estimated_ram_gib rounds to zero bytes: {ram_gib}"
        )));
    }
    Ok(bytes)
}

/// Serves starter-thread controls until a Stop confirms exit or the
/// channel closes. Runs on the starter's current-thread runtime.
///
/// The channel receive is bridged through `spawn_blocking`: a plain
/// blocking `recv()` here would starve the current-thread runtime,
/// so the supervisor's log pumps (tokio tasks on THIS runtime)
/// could never run and post-start output would never be collected.
/// With the blocking recv offloaded, pumps run between controls.
async fn serve_slot_controls(
    supervisor: &mut SlotSupervisor,
    control_rx: std::sync::mpsc::Receiver<SlotControl>,
    wake: Option<&tokio::sync::mpsc::Sender<()>>,
) {
    let shared = Arc::new(std::sync::Mutex::new(control_rx));
    loop {
        let shared_recv = Arc::clone(&shared);
        let received = tokio::task::spawn_blocking(move || {
            shared_recv.lock().expect("control receiver lock").recv()
        })
        .await;
        let Ok(control) = received else { break };
        let Ok(control) = control else { break };
        match control {
            SlotControl::Stop { ack } => {
                let stopped = supervisor.stop().await.is_ok() && supervisor.exit_confirmed();
                let _ = ack.send(stopped);
                // Wake the scheduler worker so a deferred pending
                // unload is polled promptly without blocking it.
                if let Some(wake) = wake {
                    let _ = wake.try_send(());
                }
                if stopped {
                    break;
                }
            }
            SlotControl::Poll { ack } => {
                let running = supervisor.is_running();
                let (exit_code, exit_signal, exit_status) = supervisor
                    .last_exit_info()
                    .map_or((None, None, None), |(code, signal, status)| {
                        (code, signal, Some(status))
                    });
                let _ = ack.send(SlotPoll {
                    running,
                    exit_code,
                    exit_signal,
                    exit_status,
                    starter_gone: false,
                });
            }
            SlotControl::Logs { ack } => {
                let _ = ack.send(supervisor.log_snapshot());
            }
        }
    }
}

fn sanitize_slot_name(slot_id: &str) -> String {
    // Injective container-name encoding (see adapters): distinct
    // Slot IDs such as `a/b` and `a-b` must never share a container
    // `--name`. Non-port-safe bytes are percent-escaped.
    use std::fmt::Write as _;
    let mut out = String::with_capacity(slot_id.len());
    for byte in slot_id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    if out.is_empty() {
        out.push_str("strixd-slot");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    use strixd_core::{
        ArtifactTier, FootprintSource, RecipeArtifact, RecipeMemory, Tune, TuneLaunch,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const GIB: u64 = 1024 * 1024 * 1024;

    /// Test double whose launch command is always `sleep 30` by argv,
    /// regardless of `Engine`, host, or port. Health is still polled
    /// at the requested `host:port`, so tests point it at a loopback
    /// health server (or a closed port for the timeout case).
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

        fn readiness_probe_kind(&self) -> crate::ReadinessProbeKind {
            // Test recipes run the verified LlamaCpp engine, so the
            // fake declares its (S-04) models probe too; the fake
            // health servers serve a nonempty `/v1/models`.
            crate::ReadinessProbeKind::ModelsNonEmpty
        }

        fn build_command(&self, req: &LaunchRequest) -> Result<crate::LaunchCommand, RuntimeError> {
            Ok(crate::LaunchCommand {
                program: "sleep".to_string(),
                args: vec!["30".to_string()],
                env: Vec::new(),
                mode: req.mode,
                container_image: req.container_image.clone(),
                container_name: None,
            })
        }
    }

    fn fake_factory() -> AdapterFactory {
        Arc::new(|engine| Box::new(FakeAdapter { engine }) as Box<dyn EngineAdapter>)
    }

    /// Factory counting every adapter construction, so tests can
    /// prove a refusal happened before any adapter was built.
    fn counting_factory(builds: Arc<AtomicU64>) -> AdapterFactory {
        Arc::new(move |engine| {
            builds.fetch_add(1, Ordering::SeqCst);
            Box::new(FakeAdapter { engine }) as Box<dyn EngineAdapter>
        })
    }

    type RecordedBuilds = Arc<std::sync::Mutex<Vec<(u64, Vec<String>)>>>;

    /// Adapter recording `(context_length, extra_args)` per launch
    /// build, proving S-27 restart semantics observe the effective
    /// tune handed to the adapter.
    struct RecordingAdapter {
        engine: Engine,
        builds: RecordedBuilds,
        fail_context_length: Option<u64>,
    }

    impl EngineAdapter for RecordingAdapter {
        fn engine(&self) -> Engine {
            self.engine
        }

        fn binary_name(&self) -> &'static str {
            "sleep"
        }

        fn health_url(&self, host: &str, port: u16) -> String {
            format!("http://{host}:{port}/health")
        }

        fn build_command(&self, req: &LaunchRequest) -> Result<crate::LaunchCommand, RuntimeError> {
            if req.mode == ExecutionMode::Container && req.container_image.is_none() {
                return Err(RuntimeError::InvalidLaunch(
                    "container mode requires a container image".to_string(),
                ));
            }
            if self.fail_context_length == Some(req.tune.context_length) {
                return Ok(crate::LaunchCommand {
                    program: "/nonexistent/strixd-no-such-engine".to_string(),
                    args: Vec::new(),
                    env: Vec::new(),
                    mode: req.mode,
                    container_image: req.container_image.clone(),
                    container_name: None,
                });
            }
            self.builds
                .lock()
                .expect("recorded builds lock")
                .push((req.tune.context_length, req.tune.launch.extra_args.clone()));
            Ok(crate::LaunchCommand {
                program: "sleep".to_string(),
                args: vec!["30".to_string()],
                env: Vec::new(),
                mode: req.mode,
                container_image: req.container_image.clone(),
                container_name: None,
            })
        }
    }

    fn recording_factory() -> (AdapterFactory, RecordedBuilds) {
        let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&builds);
        let factory: AdapterFactory = Arc::new(move |engine| {
            Box::new(RecordingAdapter {
                engine,
                builds: Arc::clone(&recorded),
                fail_context_length: None,
            }) as Box<dyn EngineAdapter>
        });
        (factory, builds)
    }

    fn flaky_recording_factory(fail_context_length: u64) -> (AdapterFactory, RecordedBuilds) {
        let builds = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&builds);
        let factory: AdapterFactory = Arc::new(move |engine| {
            Box::new(RecordingAdapter {
                engine,
                builds: Arc::clone(&recorded),
                fail_context_length: Some(fail_context_length),
            }) as Box<dyn EngineAdapter>
        });
        (factory, builds)
    }

    /// Adapter whose `build_command` always fails preflight
    /// (`InvalidLaunch` before any spawn — S-03 must not count it).
    struct FailBuildAdapter {
        engine: Engine,
    }

    impl EngineAdapter for FailBuildAdapter {
        fn engine(&self) -> Engine {
            self.engine
        }

        fn binary_name(&self) -> &'static str {
            "sleep"
        }

        fn health_url(&self, host: &str, port: u16) -> String {
            format!("http://{host}:{port}/health")
        }

        fn build_command(
            &self,
            _req: &LaunchRequest,
        ) -> Result<crate::LaunchCommand, RuntimeError> {
            Err(RuntimeError::InvalidLaunch(
                "injected preflight build failure".to_string(),
            ))
        }
    }

    /// Adapter whose command names a nonexistent program, so the
    /// supervisor's spawn fails (`Io`) before any health wait.
    struct NoSpawnAdapter {
        engine: Engine,
    }

    impl EngineAdapter for NoSpawnAdapter {
        fn engine(&self) -> Engine {
            self.engine
        }

        fn binary_name(&self) -> &'static str {
            "sleep"
        }

        fn health_url(&self, host: &str, port: u16) -> String {
            format!("http://{host}:{port}/health")
        }

        fn build_command(&self, req: &LaunchRequest) -> Result<crate::LaunchCommand, RuntimeError> {
            Ok(crate::LaunchCommand {
                program: "/nonexistent/strixd-no-such-engine".to_string(),
                args: Vec::new(),
                env: Vec::new(),
                mode: req.mode,
                container_image: req.container_image.clone(),
                container_name: None,
            })
        }
    }

    /// Asserts `error` is `CrashLooping` for `slot_id` and returns
    /// its `retry_after_secs`.
    fn crash_looping_retry_after(error: &RuntimeError, slot_id: &str) -> u64 {
        match error {
            RuntimeError::CrashLooping {
                slot_id: got,
                retry_after_secs,
            } => {
                assert_eq!(got, slot_id, "CrashLooping must name the slot");
                *retry_after_secs
            }
            other => panic!("expected CrashLooping for {slot_id}, got {other:?}"),
        }
    }

    /// Drives a slot to parked (5 consecutive health failures,
    /// advancing the synthetic clock past each backoff). Failure
    /// stamps are completion times (attempt start + real elapsed,
    /// review defect 1), so each step adds 5s of slack over the
    /// nominal expiry (30s/60s/120s/240s): offsets
    /// +0s/+35s/+100s/+225s/+470s ≫ the ~200ms health timeout +
    /// kill/reap elapsed. Returns the last attempt's start `now_ms`.
    /// Every attempt uses the closed port 1 (no health server) with
    /// a short health timeout.
    async fn drive_to_parked(scheduler: &mut SlotScheduler, slot_id: &str, t0: i64) -> i64 {
        let mut last = t0;
        for offset_ms in [0_i64, 35_000, 100_000, 225_000, 470_000] {
            last = t0 + offset_ms;
            let error = load_result(
                scheduler,
                slot_id,
                10.0,
                last,
                1,
                Duration::from_millis(200),
            )
            .await
            .expect_err("closed health port must fail the load");
            assert!(
                matches!(error, RuntimeError::HealthTimeout { .. }),
                "attempt at {last} got {error:?}"
            );
        }
        last
    }

    fn recipe_with_min(slot_id: &str, estimated_ram_gib: f64, min_host_ram_gib: u64) -> Recipe {
        let mut recipe = recipe(slot_id, estimated_ram_gib);
        recipe.memory.min_host_ram_gib = min_host_ram_gib;
        recipe
    }

    fn recipe(slot_id: &str, estimated_ram_gib: f64) -> Recipe {
        Recipe {
            schema: strixd_core::RECIPE_SCHEMA.to_string(),
            id: format!("test/{slot_id}"),
            name: "Test Model".to_string(),
            engine: Engine::LlamaCpp,
            task: strixd_core::RecipeTask::Llm,
            revision: None,
            sha256: None,
            memory: RecipeMemory {
                estimated_ram_gib,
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

    fn tune() -> Tune {
        Tune {
            schema: strixd_core::TUNE_SCHEMA.to_string(),
            id: "test-tune".to_string(),
            name: "Test Tune".to_string(),
            engine: None,
            context_length: 32_768,
            launch: TuneLaunch::default(),
            vision: false,
            speculation: false,
            speculation_mode: None,
            kv_cache_quant: None,
            enable_thinking: false,
        }
    }

    #[test]
    fn assess_context_missing_assumption_and_over_envelope() {
        // Default scheduler allocatable is large; shrink the
        // budget so the envelope verdict is exercised: budget
        // 9 GiB, weights 8 GiB -> 1 GiB KV headroom.
        let scheduler = SlotScheduler::new(budget(9 * 1024 * 1024 * 1024), fake_factory());
        let mut with_assumption = recipe("ctx", 8.0);
        with_assumption.memory.context_assumption = Some(131_072);
        let mut big_ctx = tune();
        big_ctx.context_length = 262_144;
        match scheduler.assess_context(&with_assumption, &big_ctx) {
            ContextEnvelope::OverEnvelope { affordable, .. } => {
                assert_eq!(affordable, 259_072);
            }
            other => panic!("expected OverEnvelope, got {other:?}"),
        }
        // No assumption declared -> MissingAssumption (warn).
        let no_assumption = recipe("ctx2", 8.0);
        assert!(matches!(
            scheduler.assess_context(&no_assumption, &big_ctx),
            ContextEnvelope::MissingAssumption {
                context_length: 262_144
            }
        ));
        // Fit assessment carries the advisory when declared; the
        // declared assumption now fits its own budget when the
        // envelope covers the footprint.
        let assessment = scheduler.assess_recipe(&with_assumption);
        assert!(matches!(
            assessment.context_advisory,
            Some(ContextEnvelope::WithinEnvelope {
                affordable: 259_072
            })
        ));
        assert_eq!(assessment.context_assumption, Some(131_072));
        assert_eq!(assessment.kv_mib_per_1k_tokens, 8);
        let bare = scheduler.assess_recipe(&no_assumption);
        assert!(bare.context_advisory.is_none());
    }

    fn budget(allocatable_bytes: u64) -> MemoryBudget {
        MemoryBudget {
            max_bytes: allocatable_bytes,
            reserve_bytes: 0,
        }
    }

    /// Canned nonempty OpenAI-shaped model list for `/v1/models`
    /// (S-04): the `FakeAdapter` declares the models probe, so
    /// fake servers must serve this for the readiness phase.
    const MODELS_OK_BODY: &str =
        r#"{"object":"list","data":[{"id":"fixture-model","object":"model"}]}"#;

    fn fake_response(request: &[u8]) -> Vec<u8> {
        let text = String::from_utf8_lossy(request);
        let is_models = text
            .split_whitespace()
            .nth(1)
            .is_some_and(|path| path.starts_with("/v1/models"));
        let body: &[u8] = if is_models {
            MODELS_OK_BODY.as_bytes()
        } else {
            b"ok"
        };
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response
    }

    async fn spawn_health_server() -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind health");
        let port = listener.local_addr().expect("health addr").port();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut request = [0_u8; 1024];
                    let _ = socket.read(&mut request).await;
                    let _ = socket.write_all(&fake_response(&request)).await;
                    let _ = socket.flush().await;
                });
            }
        });
        (port, handle)
    }

    /// Health server that refuses (closes without responding) until
    /// `release` fires, then answers 200 — used to hold a startup in
    /// its health-wait so the caller future can be cancelled first.
    /// Permit-storing one-shot latch for gated fake upstreams:
    /// `release` is remembered even when it races ahead of the
    /// waiter's registration (a bare `Notify::notify_waiters`
    /// permit is lost in that race under parallel test load,
    /// which flaked `cancelled_ensure_keeps_pending_*`).
    #[derive(Debug, Default)]
    struct GateLatch {
        released: std::sync::atomic::AtomicBool,
        notify: tokio::sync::Notify,
    }

    impl GateLatch {
        fn release(&self) {
            self.released
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.notify.notify_waiters();
        }

        async fn wait(&self) {
            loop {
                if self.released.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                // Register the waiter BEFORE rechecking so a
                // concurrent release cannot slip between the
                // check above and the await (lost-wakeup race).
                let notified = self.notify.notified();
                tokio::pin!(notified);
                let _ = notified.as_mut().enable();
                if self.released.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                notified.await;
            }
        }
    }

    async fn spawn_gated_health_server() -> (u16, Arc<GateLatch>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind gated health");
        let port = listener.local_addr().expect("health addr").port();
        let gate = Arc::new(GateLatch::default());
        let gate_conn = Arc::clone(&gate);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let gate = Arc::clone(&gate_conn);
                tokio::spawn(async move {
                    let mut request = [0_u8; 1024];
                    let _ = socket.read(&mut request).await;
                    // Only the health poll is gated (the S-04
                    // readiness probe that follows must not hang
                    // on the one-shot gate).
                    let text = String::from_utf8_lossy(&request);
                    let is_models = text
                        .split_whitespace()
                        .nth(1)
                        .is_some_and(|path| path.starts_with("/v1/models"));
                    if !is_models {
                        gate.wait().await;
                    }
                    let _ = socket.write_all(&fake_response(&request)).await;
                    let _ = socket.flush().await;
                });
            }
        });
        (port, gate, handle)
    }

    /// Routing fake upstream for S-04 tests: `/health` 200,
    /// `/v1/models` serves `models_body` (optionally gated on
    /// `models_gate`), chat completions serve `chat_body`.
    async fn spawn_fake_upstream(
        models_body: String,
        chat_body: String,
        models_gate: Option<Arc<GateLatch>>,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake upstream");
        let port = listener.local_addr().expect("addr").port();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let models_body = models_body.clone();
                let chat_body = chat_body.clone();
                let models_gate = models_gate.clone();
                tokio::spawn(async move {
                    let request = read_fake_request(&mut socket).await;
                    let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                    let body = if path.starts_with("/v1/models") {
                        if let Some(gate) = &models_gate {
                            gate.wait().await;
                        }
                        models_body
                    } else if path.starts_with("/v1/chat/completions") {
                        chat_body
                    } else {
                        "ok".to_string()
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });
        (port, handle)
    }

    async fn read_fake_request(socket: &mut tokio::net::TcpStream) -> String {
        let mut buffer: Vec<u8> = Vec::new();
        let read_more = async {
            let mut chunk = [0_u8; 1024];
            loop {
                match socket.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        buffer.extend_from_slice(&chunk[..count]);
                        let text = String::from_utf8_lossy(&buffer);
                        if let Some(header_end) = text.find("\r\n\r\n") {
                            let content_length: usize = text[..header_end]
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            if buffer.len() >= header_end + 4 + content_length {
                                break;
                            }
                        }
                    }
                }
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(2), read_more).await;
        String::from_utf8_lossy(&buffer).to_string()
    }

    #[test]
    fn dispatch_predicate_only_running_is_ready() {
        // S-04: the single scheduler predicate refuses every
        // non-Running state, Warming included.
        for state in [
            SlotState::Pending,
            SlotState::Starting,
            SlotState::Warming,
            SlotState::Stopping,
            SlotState::Stopped,
            SlotState::Failed,
        ] {
            let slot = Slot {
                id: "x".to_string(),
                recipe_id: "test/x".to_string(),
                engine: Engine::LlamaCpp,
                state,
                pinned: false,
                estimated_ram_bytes: 1,
                pid: None,
                last_used_at_unix_ms: 0,
                stalled: false,
                requests_served: 0,
                requests_failed: 0,
                last_ttft_ms: None,
                failure_reason: None,
            };
            assert!(
                !SlotScheduler::is_ready_for_dispatch(&slot),
                "{state:?} must not be dispatch-ready"
            );
        }
        let running = Slot {
            state: SlotState::Running,
            ..Slot {
                id: "x".to_string(),
                recipe_id: "test/x".to_string(),
                engine: Engine::LlamaCpp,
                state: SlotState::Pending,
                pinned: false,
                estimated_ram_bytes: 1,
                pid: None,
                last_used_at_unix_ms: 0,
                stalled: false,
                requests_served: 0,
                requests_failed: 0,
                last_ttft_ms: None,
                failure_reason: None,
            }
        };
        assert!(SlotScheduler::is_ready_for_dispatch(&running));
        // S-05 decision: `stalled` is reported only — it never
        // gates dispatch on its own (the predicate stays the
        // single state-only definition).
        let mut stalled_running = running;
        stalled_running.stalled = true;
        assert!(SlotScheduler::is_ready_for_dispatch(&stalled_running));
    }

    #[tokio::test]
    async fn readiness_failure_never_running_and_feeds_breaker_once() {
        // S-04 acceptance: 200-health + empty `/v1/models` =>
        // Failed+reaped (no live slot, never Running), and the
        // post-spawn failure feeds the breaker exactly once.
        let builds = Arc::new(AtomicU64::new(0));
        let mut scheduler =
            SlotScheduler::new(budget(30 * GIB), counting_factory(Arc::clone(&builds)));
        let (port, server) = spawn_fake_upstream(
            r#"{"object":"list","data":[]}"#.to_string(),
            MODELS_OK_BODY.to_string(),
            None,
        )
        .await;
        let t0 = 1_700_000_000_000_i64;
        let error = load_result(
            &mut scheduler,
            "a",
            10.0,
            t0,
            port,
            Duration::from_millis(700),
        )
        .await
        .expect_err("empty models must fail readiness");
        assert!(
            matches!(&error, RuntimeError::ReadinessFailed { url, .. }
                if url.ends_with("/v1/models")),
            "got {error:?}"
        );
        assert!(
            scheduler.list_slots().is_empty(),
            "readiness failure must leave no live (Running) slot"
        );
        assert!(
            scheduler.tombstones().is_empty(),
            "S-05: load failures never inserted a live Slot -> no tombstone \
             (the breaker above already reports them)"
        );
        let builds_after_failure = builds.load(Ordering::SeqCst);
        let retry = load_result(
            &mut scheduler,
            "a",
            10.0,
            t0,
            port,
            Duration::from_millis(700),
        )
        .await
        .expect_err("immediate retry must hit the breaker");
        assert!(
            crash_looping_retry_after(&retry, "a") > 0,
            "retry must be CrashLooping, got {retry:?}"
        );
        assert_eq!(
            builds.load(Ordering::SeqCst),
            builds_after_failure,
            "breaker refusal must build zero adapters"
        );
        server.abort();
    }

    #[tokio::test]
    async fn warming_observable_during_readiness_and_not_dispatchable() {
        // S-04 acceptance: with `/v1/models` gated, the pending
        // slot is observable in `Warming` via `list_slots` and
        // the dispatch predicate refuses it; after release it
        // finalizes to `Running`.
        let gate = Arc::new(GateLatch::default());
        let (port, server) = spawn_fake_upstream(
            MODELS_OK_BODY.to_string(),
            MODELS_OK_BODY.to_string(),
            Some(Arc::clone(&gate)),
        )
        .await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let recipe = recipe("slow", 10.0);
        let cancelled = tokio::time::timeout(
            Duration::from_millis(200),
            scheduler.ensure_loaded(
                "slow",
                &recipe,
                &tune(),
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                2000,
                Duration::from_secs(10),
                Duration::from_millis(25),
            ),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "caller must time out during gated models"
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_warming = None;
        while tokio::time::Instant::now() < deadline {
            if let Some(slot) = scheduler
                .list_slots()
                .into_iter()
                .find(|slot| slot.id == "slow")
                && slot.state == SlotState::Warming
            {
                saw_warming = Some(slot);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let warming = saw_warming.expect("Warming must be observable during readiness");
        assert!(
            !SlotScheduler::is_ready_for_dispatch(&warming),
            "Warming slot must refuse dispatch via the predicate"
        );
        gate.release();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut running = false;
        while tokio::time::Instant::now() < deadline {
            if scheduler
                .list_slots()
                .iter()
                .any(|slot| slot.id == "slow" && slot.state == SlotState::Running)
            {
                running = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(running, "released readiness must finalize to Running");
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn sentinel_recipe_garbage_completion_fails_and_counts() {
        // S-04/S-26: `tune.launch.sentinel = true` plumbs to
        // the supervisor; a garbage completion fails distinct
        // (`SentinelFailed`) and feeds the breaker (post-spawn).
        let builds = Arc::new(AtomicU64::new(0));
        let mut scheduler =
            SlotScheduler::new(budget(30 * GIB), counting_factory(Arc::clone(&builds)));
        let (port, server) = spawn_fake_upstream(
            MODELS_OK_BODY.to_string(),
            r#"{"choices":[{"message":{"content":""}}]}"#.to_string(),
            None,
        )
        .await;
        let sentinel_recipe = recipe("sent", 10.0);
        let sentinel_tune = Tune {
            launch: TuneLaunch {
                extra_args: Vec::new(),
                sentinel: true,
                runner_configuration: None,
            },
            ..tune()
        };
        let t0 = 1_700_000_000_000_i64;
        let error = load_recipe_result_with_tune(
            &mut scheduler,
            "sent",
            &sentinel_recipe,
            &sentinel_tune,
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("garbage sentinel completion must fail the load");
        assert!(
            matches!(&error, RuntimeError::SentinelFailed { .. }),
            "got {error:?}"
        );
        assert_eq!(
            scheduler.list_slots(),
            Vec::<Slot>::new(),
            "sentinel failure must leave no live slot"
        );
        let builds_after_failure = builds.load(Ordering::SeqCst);
        let retry = load_recipe_result_with_tune(
            &mut scheduler,
            "sent",
            &sentinel_recipe,
            &sentinel_tune,
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("immediate retry must hit the breaker");
        assert!(
            matches!(&retry, RuntimeError::CrashLooping { .. }),
            "got {retry:?}"
        );
        assert_eq!(builds.load(Ordering::SeqCst), builds_after_failure);
        server.abort();
    }

    async fn load_result(
        scheduler: &mut SlotScheduler,
        slot_id: &str,
        gib: f64,
        now_ms: i64,
        port: u16,
        health_timeout: Duration,
    ) -> Result<Slot, RuntimeError> {
        let recipe = recipe(slot_id, gib);
        match scheduler
            .ensure_loaded(
                slot_id,
                &recipe,
                &tune(),
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                now_ms,
                health_timeout,
                Duration::from_millis(25),
            )
            .await
        {
            Ok(slot) => Ok(slot.clone()),
            Err(error) => Err(error),
        }
    }

    async fn load_recipe_result(
        scheduler: &mut SlotScheduler,
        slot_id: &str,
        recipe: &Recipe,
        now_ms: i64,
        port: u16,
        health_timeout: Duration,
    ) -> Result<Slot, RuntimeError> {
        load_recipe_result_with_tune(
            scheduler,
            slot_id,
            recipe,
            &tune(),
            now_ms,
            port,
            health_timeout,
        )
        .await
    }

    async fn load_recipe_result_with_tune(
        scheduler: &mut SlotScheduler,
        slot_id: &str,
        recipe: &Recipe,
        tune: &Tune,
        now_ms: i64,
        port: u16,
        health_timeout: Duration,
    ) -> Result<Slot, RuntimeError> {
        match scheduler
            .ensure_loaded(
                slot_id,
                recipe,
                tune,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                now_ms,
                health_timeout,
                Duration::from_millis(25),
            )
            .await
        {
            Ok(slot) => Ok(slot.clone()),
            Err(error) => Err(error),
        }
    }

    async fn load_ok(
        scheduler: &mut SlotScheduler,
        slot_id: &str,
        gib: f64,
        now_ms: i64,
        port: u16,
    ) -> Slot {
        load_result(
            scheduler,
            slot_id,
            gib,
            now_ms,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("load slot")
    }

    async fn unload_all(scheduler: &mut SlotScheduler) {
        let ids: Vec<String> = scheduler
            .list_slots()
            .iter()
            .map(|slot| slot.id.clone())
            .collect();
        for id in ids {
            scheduler.unload(&id).await.expect("unload all");
        }
    }

    fn slot_ids(scheduler: &mut SlotScheduler) -> Vec<String> {
        scheduler
            .list_slots()
            .iter()
            .map(|slot| slot.id.clone())
            .collect()
    }

    /// Retained-map snapshot for S-19 purity assertions:
    /// (id, `pid`, `last_used`, `pending`, `users`, `pinned`) per
    /// retained record — deliberately NOT `list_slots()`, which prunes
    /// dead slots itself and would mask a mutating plan.
    fn retained_snapshot(
        scheduler: &SlotScheduler,
    ) -> Vec<(String, Option<u32>, i64, bool, u32, bool)> {
        scheduler
            .slots
            .iter()
            .map(|managed| {
                (
                    managed.slot.id.clone(),
                    managed.slot.pid,
                    managed.slot.last_used_at_unix_ms,
                    managed.pending,
                    managed.users,
                    managed.slot.pinned,
                )
            })
            .collect()
    }

    fn candidate_ids(plan: &AdmissionPlan) -> Vec<&str> {
        plan.evictable_lru
            .iter()
            .map(|candidate| candidate.slot_id.as_str())
            .collect()
    }

    async fn pid_gone(pid: u32) -> bool {
        for _ in 0..50 {
            if std::fs::metadata(format!("/proc/{pid}")).is_err() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn concurrent_small_slots_coexist_and_used_sums() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(100 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        load_ok(&mut scheduler, "c", 10.0, 3000, port).await;

        assert_eq!(scheduler.used_bytes(), 30 * GIB);
        let slots = scheduler.list_slots();
        assert_eq!(
            slots
                .iter()
                .map(|slot| slot.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        assert_eq!(
            slots
                .iter()
                .map(|slot| slot.last_used_at_unix_ms)
                .collect::<Vec<_>>(),
            [1000, 2000, 3000]
        );
        assert!(slots.iter().all(|slot| slot.pid.is_some()));
        assert!(slots.iter().all(|slot| slot.state == SlotState::Running));

        unload_all(&mut scheduler).await;
        assert_eq!(scheduler.used_bytes(), 0);
        assert_eq!(scheduler.list_slots().len(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn lru_eviction_evicts_oldest_unpinned_only() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let b = load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        load_ok(&mut scheduler, "c", 10.0, 3000, port).await;
        let pid_b = b.pid.expect("b pid");
        // Touching `a` makes `b` the least recently used.
        assert!(scheduler.touch("a", 4000));

        load_ok(&mut scheduler, "d", 10.0, 5000, port).await;

        assert_eq!(slot_ids(&mut scheduler), ["c", "a", "d"]);
        assert!(pid_gone(pid_b).await, "evicted pid {pid_b} must be reaped");

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn pinned_oldest_is_skipped_by_eviction() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        load_ok(&mut scheduler, "c", 10.0, 3000, port).await;
        scheduler.pin("a", true).expect("pin a");

        load_ok(&mut scheduler, "d", 10.0, 5000, port).await;

        let slots = scheduler.list_slots();
        assert_eq!(
            slots
                .iter()
                .map(|slot| slot.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "c", "d"]
        );
        assert!(slots.iter().find(|slot| slot.id == "a").expect("a").pinned);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn pinned_slots_block_allocation_without_eviction() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        scheduler.pin("a", true).expect("pin a");
        scheduler.pin("b", true).expect("pin b");

        let error = load_result(
            &mut scheduler,
            "c",
            20.0,
            3000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("pinned slots must block allocation");
        let RuntimeError::BudgetExceeded {
            needed_bytes,
            allocatable_bytes,
            used_bytes,
            protected_bytes,
            evictable_bytes,
            shortfall_bytes,
        } = error
        else {
            panic!("expected BudgetExceeded, got {error:?}");
        };
        assert_eq!(needed_bytes, 20 * GIB);
        assert_eq!(allocatable_bytes, 30 * GIB);
        assert_eq!(used_bytes, 20 * GIB);
        // S-19 evidence: both slots pinned (nothing evictable),
        // shortfall = need - (allocatable - protected) = 20 - 10.
        assert_eq!(protected_bytes, 20 * GIB);
        assert_eq!(evictable_bytes, 0);
        assert_eq!(shortfall_bytes, 10 * GIB);
        assert_eq!(slot_ids(&mut scheduler), ["a", "b"]);
        assert_eq!(scheduler.used_bytes(), 20 * GIB);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn pinned_block_is_atomic_no_partial_eviction() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        scheduler.pin("a", true).expect("pin a");

        // Evicting `b` still cannot fit 25 GiB next to pinned `a`
        // (10 + 25 > 30), so nothing may be evicted.
        let error = load_result(
            &mut scheduler,
            "c",
            25.0,
            3000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("pinned spike must block allocation");
        assert!(
            matches!(error, RuntimeError::BudgetExceeded { .. }),
            "got {error:?}"
        );
        assert_eq!(slot_ids(&mut scheduler), ["a", "b"]);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn plan_victim_sequence_matches_ensure_and_mutates_nothing() {
        // S-19 acceptance: the plan's minimal LRU prefix is
        // exactly what the subsequent `ensure_loaded` evicts (in
        // order a sequential `&mut` scheduler can observe: the
        // prefix set is gone, the retained slot's child lives),
        // and planning itself changes nothing — retained records
        // identical, zero adapter builds.
        let (port, server) = spawn_health_server().await;
        let builds = Arc::new(AtomicU64::new(0));
        let mut scheduler =
            SlotScheduler::new(budget(30 * GIB), counting_factory(Arc::clone(&builds)));
        let a = load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let b = load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        let c = load_ok(&mut scheduler, "c", 10.0, 3000, port).await;
        let (pid_a, pid_b, pid_c) = (
            a.pid.expect("a pid"),
            b.pid.expect("b pid"),
            c.pid.expect("c pid"),
        );
        // Touching `a` makes LRU order b(2000), c(3000), a(4000).
        assert!(scheduler.touch("a", 4000));
        builds.store(0, Ordering::SeqCst);
        let before = retained_snapshot(&scheduler);

        let plan = scheduler.plan_load(&recipe("d", 20.0)).expect("plan for d");
        assert!(plan.fits, "20 GiB fits a 30 GiB budget");
        assert_eq!(plan.need_bytes, 20 * GIB);
        assert_eq!(plan.headroom_bytes, 0);
        assert_eq!(plan.allocatable_bytes, 30 * GIB);
        assert_eq!(plan.used_bytes, 30 * GIB);
        assert_eq!(plan.protected_bytes, 0);
        assert_eq!(plan.shortfall_bytes, 0);
        // Minimal prefix: evicting b alone frees only 10 GiB
        // (20 > 30 - 20), so the victim sequence is [b, c] — a
        // would survive with 20 GiB free.
        assert_eq!(candidate_ids(&plan), ["b", "c"]);
        assert_eq!(plan.evictable_lru[0].estimated_ram_bytes, 10 * GIB);
        assert_eq!(plan.evictable_lru[0].last_used_at_unix_ms, 2000);
        assert_eq!(plan.evictable_lru[1].estimated_ram_bytes, 10 * GIB);
        assert_eq!(plan.evictable_lru[1].last_used_at_unix_ms, 3000);
        assert_eq!(
            retained_snapshot(&scheduler),
            before,
            "plan must mutate nothing in the retained map"
        );
        assert_eq!(
            builds.load(Ordering::SeqCst),
            0,
            "plan must not invoke the adapter factory"
        );

        load_ok(&mut scheduler, "d", 20.0, 5000, port).await;
        assert_eq!(slot_ids(&mut scheduler), ["a", "d"]);
        assert!(pid_gone(pid_b).await, "planned victim b must be evicted");
        assert!(pid_gone(pid_c).await, "planned victim c must be evicted");
        assert!(
            std::fs::metadata(format!("/proc/{pid_a}")).is_ok(),
            "non-victim a must still be alive"
        );

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn plan_shortfall_arithmetic_and_ensure_refusal_evidence_match() {
        // S-19 acceptance: fits=false arithmetic is exact —
        // shortfall = (need + headroom) - (allocatable -
        // protected) = 25 - (30 - 10) = 5 GiB — the plan lists
        // ALL evictable slots as max-reclaimable evidence, and
        // the following `ensure_loaded` refusal carries the same
        // numbers with zero evictions (atomicity extended).
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        scheduler.pin("a", true).expect("pin a");
        let before = retained_snapshot(&scheduler);

        let plan = scheduler.plan_load(&recipe("c", 25.0)).expect("plan for c");
        assert!(!plan.fits, "25 GiB cannot fit next to pinned 10 GiB");
        assert_eq!(plan.need_bytes, 25 * GIB);
        assert_eq!(plan.headroom_bytes, 0);
        assert_eq!(plan.allocatable_bytes, 30 * GIB);
        assert_eq!(plan.used_bytes, 20 * GIB);
        assert_eq!(plan.protected_bytes, 10 * GIB);
        assert_eq!(plan.shortfall_bytes, 5 * GIB);
        assert_eq!(candidate_ids(&plan), ["b"], "all evictable listed");
        assert_eq!(plan.evictable_lru[0].estimated_ram_bytes, 10 * GIB);
        assert_eq!(
            retained_snapshot(&scheduler),
            before,
            "a refused plan still mutates nothing"
        );

        let error = load_result(
            &mut scheduler,
            "c",
            25.0,
            3000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("pinned spike must block allocation");
        let RuntimeError::BudgetExceeded {
            needed_bytes,
            allocatable_bytes,
            used_bytes,
            protected_bytes,
            evictable_bytes,
            shortfall_bytes,
        } = error
        else {
            panic!("expected BudgetExceeded, got {error:?}");
        };
        assert_eq!(needed_bytes, plan.need_bytes);
        assert_eq!(allocatable_bytes, plan.allocatable_bytes);
        assert_eq!(used_bytes, plan.used_bytes);
        assert_eq!(protected_bytes, plan.protected_bytes);
        assert_eq!(evictable_bytes, 10 * GIB);
        assert_eq!(shortfall_bytes, plan.shortfall_bytes);
        let message = error.to_string();
        assert!(
            message.contains("protected 10737418240 bytes")
                && message.contains("evictable 10737418240 bytes")
                && message.contains("shortfall 5368709120 bytes"),
            "refusal must evidence protected/evictable/shortfall: {message}"
        );
        assert_eq!(
            slot_ids(&mut scheduler),
            ["a", "b"],
            "refusal must evict nothing"
        );

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn headroom_flips_a_fitting_boundary_and_saturates() {
        // S-19: headroom (default 0) joins the effective need in
        // both plan and gate. Pinned a=10, idle b=10, allocatable
        // 30: a 10 GiB load fits exactly at headroom 0; +11 GiB
        // headroom makes the effective 21 exceed the 20 GiB
        // available after evicting everything evictable.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        assert_eq!(scheduler.headroom_bytes(), 0, "headroom defaults to 0");
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        scheduler.pin("a", true).expect("pin a");

        let plan = scheduler
            .plan_load(&recipe("c", 10.0))
            .expect("plan at headroom 0");
        assert!(plan.fits, "10 GiB fits the 20 GiB available");
        assert_eq!(plan.shortfall_bytes, 0);
        assert!(plan.evictable_lru.is_empty(), "exact fit needs no eviction");

        scheduler.set_headroom_bytes(11 * GIB);
        assert_eq!(scheduler.headroom_bytes(), 11 * GIB);
        let plan = scheduler
            .plan_load(&recipe("c", 10.0))
            .expect("plan at 11 GiB headroom");
        assert!(!plan.fits, "21 GiB effective exceeds 20 GiB available");
        assert_eq!(plan.need_bytes, 10 * GIB);
        assert_eq!(plan.headroom_bytes, 11 * GIB);
        assert_eq!(plan.protected_bytes, 10 * GIB);
        assert_eq!(plan.shortfall_bytes, GIB);
        assert_eq!(candidate_ids(&plan), ["b"], "all evictable listed");

        // The gate uses the same effective need; `needed_bytes`
        // stays the raw estimate (headroom is plan evidence).
        let error = load_result(
            &mut scheduler,
            "c",
            10.0,
            3000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("headroom must refuse the gate too");
        let RuntimeError::BudgetExceeded {
            needed_bytes,
            shortfall_bytes,
            ..
        } = error
        else {
            panic!("expected BudgetExceeded, got {error:?}");
        };
        assert_eq!(needed_bytes, 10 * GIB);
        assert_eq!(shortfall_bytes, GIB);
        assert_eq!(slot_ids(&mut scheduler), ["a", "b"]);

        // Saturating arithmetic: max headroom cannot wrap the
        // effective need around into a spurious fit.
        scheduler.set_headroom_bytes(u64::MAX);
        let plan = scheduler
            .plan_load(&recipe("c", 10.0))
            .expect("plan at max headroom");
        assert!(!plan.fits);
        assert_eq!(plan.shortfall_bytes, u64::MAX - 20 * GIB);

        scheduler.set_headroom_bytes(0);
        load_ok(&mut scheduler, "c", 10.0, 3000, port).await;
        assert_eq!(slot_ids(&mut scheduler), ["a", "b", "c"]);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn plan_protected_covers_pinned_in_use_and_pending() {
        // S-19: protected_bytes is exactly pinned + in-use
        // (`users > 0`) + pending bytes, and none of them ever
        // appear as eviction candidates.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(50 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        load_ok(&mut scheduler, "c", 10.0, 3000, port).await;
        scheduler.pin("a", true).expect("pin a");
        assert!(scheduler.mark_in_use("b"), "b serves an in-flight request");
        // A pending reservation (fabricated retained record: plan
        // reads the map as-is, so no starter thread is needed to
        // pin the accounting).
        scheduler.slots.push(ManagedSlot {
            slot: Slot {
                id: "p".to_string(),
                recipe_id: "test/p".to_string(),
                engine: Engine::LlamaCpp,
                state: SlotState::Pending,
                pinned: false,
                estimated_ram_bytes: 10 * GIB,
                pid: None,
                last_used_at_unix_ms: 500,
                stalled: false,
                requests_served: 0,
                requests_failed: 0,
                last_ttft_ms: None,
                failure_reason: None,
            },
            tune: tune(),
            priority: DEFAULT_SLOT_PRIORITY,
            supervisor: None,
            pending: true,
            deferred_unload: None,
            completion: None,
            startup_cancel: None,
            control: None,
            users: 0,
            started_at_ms: 0,
            ready_at_ms: 500,
            load_baseline_instant: Instant::now(),
            idle_since_ms: 500,
            started_instant: Instant::now(),
            state_rx: None,
            health_url: None,
            probe_failures: 0,
            launch: LaunchSpec {
                slot_id: "p".to_string(),
                recipe: recipe("p", 10.0),
                tune: tune(),
                model_path: PathBuf::new(),
                components: LaunchComponents::default(),
                host: "127.0.0.1".to_string(),
                port: 0,
                mode: ExecutionMode::Native,
                image: None,
                health_timeout: Duration::from_secs(1),
                health_interval: Duration::from_millis(10),
                pinned: false,
                priority: DEFAULT_SLOT_PRIORITY,
            },
            rollback: None,
            rejected_tune: None,
            held_reserve_bytes: 0,
            evicted_victims: Vec::new(),
            restored: false,
        });
        let before = retained_snapshot(&scheduler);

        let plan = scheduler.plan_load(&recipe("d", 35.0)).expect("plan for d");
        assert_eq!(plan.used_bytes, 40 * GIB);
        assert_eq!(
            plan.protected_bytes,
            30 * GIB,
            "pinned a + in-use b + pending p"
        );
        assert!(!plan.fits, "35 GiB exceeds 50 - 30 = 20 GiB available");
        assert_eq!(plan.shortfall_bytes, 15 * GIB);
        assert_eq!(
            candidate_ids(&plan),
            ["c"],
            "only the idle unpinned slot is evictable"
        );
        assert_eq!(retained_snapshot(&scheduler), before);

        scheduler.slots.retain(|managed| managed.slot.id != "p");
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn plan_surfaces_preflight_errors_with_zero_builds() {
        // S-19 divergences pinned: host-RAM refusal and estimate
        // validation are `Err` from plan (same classes as the
        // gate), budget overflow is `fits: false` data, and no
        // path invokes the adapter factory.
        let builds = Arc::new(AtomicU64::new(0));
        let scheduler = SlotScheduler::with_host_memory(
            budget(100 * GIB),
            counting_factory(Arc::clone(&builds)),
            Some(64 * GIB),
            Some(64),
        );

        let big = recipe_with_min("big", 10.0, 128);
        let error = scheduler
            .plan_load(&big)
            .expect_err("128 GiB minimum cannot plan on a 64 GiB host");
        let RuntimeError::InsufficientHostRam {
            recipe_id,
            min_host_ram_gib,
            host_ram_gib,
        } = &error
        else {
            panic!("expected InsufficientHostRam, got {error:?}");
        };
        assert_eq!(recipe_id, &big.id);
        assert_eq!(*min_host_ram_gib, 128);
        assert_eq!(*host_ram_gib, 64);

        let error = scheduler
            .plan_load(&recipe("nan", f64::NAN))
            .expect_err("NaN estimate must be InvalidLaunch");
        assert!(
            matches!(error, RuntimeError::InvalidLaunch(_)),
            "got {error:?}"
        );

        let plan = scheduler
            .plan_load(&recipe("ok", 10.0))
            .expect("plan on empty scheduler");
        assert!(plan.fits);
        assert_eq!(plan.need_bytes, 10 * GIB);
        assert_eq!(plan.used_bytes, 0);
        assert_eq!(
            plan.evictable_lru.len(),
            0,
            "empty scheduler has no candidates"
        );

        assert_eq!(builds.load(Ordering::SeqCst), 0, "plan never builds");
        assert!(scheduler.slots.is_empty(), "plan never registers");
    }

    #[tokio::test]
    async fn plan_budgets_a_new_load_even_for_a_running_recipe() {
        // S-19 already-loaded decision (documented on
        // `plan_load`): no slot id in the signature, so plan
        // budgets a NEW Slot for the recipe — need is the raw
        // estimate (never 0), and a same-recipe running Slot
        // participates normally (here: as the eviction victim a
        // differently-keyed load would take).
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let plan = scheduler
            .plan_load(&recipe("a", 10.0))
            .expect("plan for running recipe");
        assert!(plan.fits);
        assert_eq!(plan.need_bytes, 10 * GIB);
        assert_eq!(plan.used_bytes, 10 * GIB);
        assert!(plan.evictable_lru.is_empty(), "10 fits beside 10 used");
        unload_all(&mut scheduler).await;

        let mut tight = SlotScheduler::new(budget(20 * GIB), fake_factory());
        load_ok(&mut tight, "a", 10.0, 1000, port).await;
        let plan = tight
            .plan_load(&recipe("a", 15.0))
            .expect("plan for running recipe under tight budget");
        assert!(plan.fits);
        assert_eq!(candidate_ids(&plan), ["a"]);
        assert_eq!(plan.evictable_lru[0].last_used_at_unix_ms, 1000);
        unload_all(&mut tight).await;

        server.abort();
    }

    #[tokio::test]
    async fn plan_counts_dead_but_unpruned_slots_until_next_prune() {
        // S-19 retained-map contract: killing the child does not
        // change the plan until a mutating entry point prunes —
        // plan still accounts the dead slot (and lists it as the
        // victim a load would need), and the map still retains it
        // afterwards. The next prune (`used_bytes`) removes it.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let a = load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let pid_a = a.pid.expect("a pid");
        sigkill_pid(pid_a).await;
        // The killed child is a zombie until a prune polls
        // (reaps) it — `/proc` still exists, so `pid_gone` alone
        // cannot prove death without mutating the scheduler.
        // Detect the zombie state directly instead.
        let mut dead = false;
        for _ in 0..50 {
            match std::fs::read_to_string(format!("/proc/{pid_a}/stat")) {
                Err(_) => {
                    dead = true;
                    break;
                }
                Ok(stat) => {
                    let is_zombie = stat
                        .rsplit(')')
                        .next()
                        .is_some_and(|rest| rest.trim_start().starts_with('Z'));
                    if is_zombie {
                        dead = true;
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(dead, "child must be dead (zombie or reaped)");

        let plan = scheduler
            .plan_load(&recipe("b", 25.0))
            .expect("plan over dead-but-retained slot");
        assert_eq!(plan.used_bytes, 10 * GIB, "dead slot still accounted");
        assert!(plan.fits, "25 GiB fits after evicting the dead slot");
        assert_eq!(candidate_ids(&plan), ["a"]);
        assert_eq!(
            retained_snapshot(&scheduler).len(),
            1,
            "plan must not prune the dead slot"
        );

        assert_eq!(scheduler.used_bytes(), 0, "next prune removes it");
        assert_eq!(
            retained_snapshot(&scheduler).len(),
            0,
            "prune must remove the dead record"
        );
        server.abort();
    }

    #[tokio::test]
    async fn need_exceeding_allocatable_is_rejected_immediately() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());

        let error = load_result(
            &mut scheduler,
            "huge",
            31.0,
            1000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("31 GiB cannot fit a 30 GiB budget");
        let RuntimeError::BudgetExceeded {
            needed_bytes,
            allocatable_bytes,
            used_bytes,
            protected_bytes,
            evictable_bytes,
            shortfall_bytes,
        } = error
        else {
            panic!("expected BudgetExceeded, got {error:?}");
        };
        assert_eq!(needed_bytes, 31 * GIB);
        assert_eq!(allocatable_bytes, 30 * GIB);
        assert_eq!(used_bytes, 0);
        // S-19 evidence on an empty scheduler: nothing protected
        // or evictable; shortfall is the whole overshoot.
        assert_eq!(protected_bytes, 0);
        assert_eq!(evictable_bytes, 0);
        assert_eq!(shortfall_bytes, GIB);
        assert_eq!(scheduler.list_slots().len(), 0);

        server.abort();
    }

    #[tokio::test]
    async fn insufficient_host_ram_refused_pre_launch_build_with_both_numbers() {
        // S-02 acceptance: a 128 GiB-minimum recipe on a 64 GiB
        // fixture host is refused before adapter build / eviction,
        // naming both numbers.
        let (port, server) = spawn_health_server().await;
        let builds = Arc::new(AtomicU64::new(0));
        let mut scheduler = SlotScheduler::with_host_memory(
            budget(100 * GIB),
            counting_factory(Arc::clone(&builds)),
            Some(64 * GIB),
            Some(64),
        );
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        builds.store(0, Ordering::SeqCst);

        let big = recipe_with_min("big", 10.0, 128);
        let error = load_recipe_result(
            &mut scheduler,
            "big",
            &big,
            2000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("128 GiB minimum cannot load on a 64 GiB host");
        let RuntimeError::InsufficientHostRam {
            recipe_id,
            min_host_ram_gib,
            host_ram_gib,
        } = &error
        else {
            panic!("expected InsufficientHostRam, got {error:?}");
        };
        assert_eq!(recipe_id, &big.id);
        assert_eq!(*min_host_ram_gib, 128);
        assert_eq!(*host_ram_gib, 64);
        let message = error.to_string();
        assert!(
            message.contains("128") && message.contains("64"),
            "error must name both numbers: {message}"
        );
        assert_eq!(
            builds.load(Ordering::SeqCst),
            0,
            "refusal must precede any adapter build"
        );
        assert_eq!(slot_ids(&mut scheduler), ["a"], "zero evictions on refusal");
        assert_eq!(scheduler.used_bytes(), 10 * GIB);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn host_ram_one_gib_below_minimum_refuses_equal_admits() {
        // Regression (S-02 fix round, MAJOR) at the enforcement
        // layer: an injected 63 GiB host refuses a 64-minimum
        // recipe but admits a 63-minimum one. (The sysfs
        // conversion tests pin how MemTotal bytes become this
        // integer: a true 63 GiB host's colonized MemTotal floors
        // to 61, also a refusal.)
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::with_host_memory(
            budget(100 * GIB),
            fake_factory(),
            Some(63 * GIB),
            Some(63),
        );
        let too_big = recipe_with_min("a", 10.0, 64);
        let error = load_recipe_result(
            &mut scheduler,
            "a",
            &too_big,
            1000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("64 GiB minimum must be refused on a 63 GiB host");
        let RuntimeError::InsufficientHostRam {
            min_host_ram_gib,
            host_ram_gib,
            ..
        } = error
        else {
            panic!("expected InsufficientHostRam, got {error:?}");
        };
        assert_eq!(min_host_ram_gib, 64);
        assert_eq!(host_ram_gib, 63);
        assert_eq!(scheduler.list_slots().len(), 0);

        let just_fits = recipe_with_min("b", 10.0, 63);
        load_recipe_result(
            &mut scheduler,
            "b",
            &just_fits,
            2000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("63 GiB minimum must be admitted on a 63 GiB host");
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn capped_ceiling_tracks_fixture_hosts_32_64_128() {
        // S-02 acceptance: effective ceiling = min(config, live
        // pool). Configured allocatable is the static default
        // shape 110 - 8 = 102 GiB.
        let configured = MemoryBudget {
            max_bytes: 110 * GIB,
            reserve_bytes: 8 * GIB,
        };
        for (pool_gib, fits_gib, fits_ram_gib, rejected_ram_gib) in [
            (32_u64, 32_u64, 32.0, 33.0),
            (64, 64, 64.0, 65.0),
            (128, 102, 102.0, 103.0),
        ] {
            let (port, server) = spawn_health_server().await;
            let mut scheduler = SlotScheduler::with_host_memory(
                configured,
                fake_factory(),
                Some(pool_gib * GIB),
                Some(pool_gib),
            );
            let expected_ceiling = (102 * GIB).min(pool_gib * GIB);
            assert_eq!(
                scheduler.allocatable(),
                expected_ceiling,
                "{pool_gib} GiB host"
            );

            let error = load_result(
                &mut scheduler,
                "over",
                rejected_ram_gib,
                1000,
                port,
                Duration::from_secs(5),
            )
            .await
            .expect_err("need above the capped ceiling must be rejected");
            let RuntimeError::BudgetExceeded {
                needed_bytes,
                allocatable_bytes,
                protected_bytes,
                evictable_bytes,
                shortfall_bytes,
                ..
            } = error
            else {
                panic!("expected BudgetExceeded, got {error:?}");
            };
            assert_eq!(allocatable_bytes, expected_ceiling);
            // S-19 evidence on the empty scheduler: the whole
            // overshoot above the capped ceiling is the shortfall.
            let expected_needed = estimated_bytes(rejected_ram_gib).expect("fixture GiB estimate");
            assert_eq!(needed_bytes, expected_needed);
            assert_eq!(protected_bytes, 0);
            assert_eq!(evictable_bytes, 0);
            assert_eq!(shortfall_bytes, expected_needed - expected_ceiling);
            assert_eq!(scheduler.list_slots().len(), 0);

            load_ok(&mut scheduler, "fits", fits_ram_gib, 2000, port).await;
            assert_eq!(scheduler.used_bytes(), fits_gib * GIB);

            unload_all(&mut scheduler).await;
            server.abort();
        }
    }

    #[tokio::test]
    async fn missing_host_counters_leave_scheduler_unchanged() {
        // S-02 acceptance: unknown counters (None, or Some(0)
        // sanitized to None) leave the operator ceiling standing
        // and skip min_host_ram_gib enforcement entirely.
        let (port, server) = spawn_health_server().await;
        for mut scheduler in [
            SlotScheduler::new(budget(30 * GIB), fake_factory()),
            SlotScheduler::with_host_memory(budget(30 * GIB), fake_factory(), None, None),
            SlotScheduler::with_host_memory(budget(30 * GIB), fake_factory(), Some(0), Some(0)),
        ] {
            assert_eq!(scheduler.allocatable(), 30 * GIB);
            assert_eq!(scheduler.live_pool_bytes(), None);
            assert_eq!(scheduler.host_ram_gib(), None);
            let recipe = recipe_with_min("a", 10.0, 128);
            load_recipe_result(
                &mut scheduler,
                "a",
                &recipe,
                1000,
                port,
                Duration::from_secs(5),
            )
            .await
            .expect("unknown host RAM must not refuse the load");
            assert_eq!(scheduler.used_bytes(), 10 * GIB);
            unload_all(&mut scheduler).await;
        }
        server.abort();
    }

    #[tokio::test]
    async fn ensure_loaded_is_idempotent_for_live_slot() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let first = load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let second = load_ok(&mut scheduler, "a", 10.0, 2000, port).await;

        assert_eq!(first.pid, second.pid, "second load must not respawn");
        assert_eq!(second.last_used_at_unix_ms, 2000);
        assert_eq!(scheduler.list_slots().len(), 1);
        assert_eq!(scheduler.used_bytes(), 10 * GIB);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[test]
    fn estimated_bytes_edges() {
        assert_eq!(estimated_bytes(0.5).expect("0.5 GiB"), GIB / 2);
        assert_eq!(estimated_bytes(10.0).expect("10 GiB"), 10 * GIB);
        assert_eq!(estimated_bytes(0.1).expect("0.1 GiB ceil"), 107_374_183);
        assert_eq!(
            SlotScheduler::estimated_bytes(0.5).expect("assoc 0.5 GiB"),
            GIB / 2
        );
        for bad in [
            0.0,
            -1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1.0e20,
        ] {
            let error = estimated_bytes(bad).expect_err("bad GiB must be rejected");
            assert!(
                matches!(error, RuntimeError::InvalidLaunch(_)),
                "{bad} got {error:?}"
            );
        }
    }

    #[test]
    fn crash_loop_retry_after_ceil_is_overflow_safe() {
        // Review defect 4: the ceil must saturate, never wrap, at
        // the `i64` boundary.
        assert_eq!(crash_loop_retry_after_secs(1), 1);
        assert_eq!(crash_loop_retry_after_secs(1_000), 1);
        assert_eq!(crash_loop_retry_after_secs(1_001), 2);
        assert_eq!(crash_loop_retry_after_secs(29_000), 29);
        let at_max = u64::try_from(i64::MAX / 1_000).expect("secs fit u64");
        assert_eq!(crash_loop_retry_after_secs(i64::MAX), at_max);
        assert_eq!(crash_loop_retry_after_secs(i64::MAX - 1), at_max);
    }

    #[test]
    fn crash_loop_states_snapshot_backoff_half_open_and_parked() {
        // S-77: the read-only breaker snapshot mirrors the gate:
        // backoff retry-after counts down, expiry reads as
        // half-open (`None`), and the 5th failure parks.
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        assert_eq!(
            scheduler.crash_loop_states(1_700_000_000_000),
            Vec::<SlotBreakerState>::new()
        );

        let t0 = 1_700_000_000_000_i64;
        scheduler.record_crash_loop_failure("slot-b", t0);
        scheduler.record_crash_loop_failure("slot-a", t0);

        let states = scheduler.crash_loop_states(t0);
        assert_eq!(states.len(), 2);
        assert_eq!(states[0].slot_id, "slot-a", "sorted by slot id");
        assert_eq!(states[0].failures, 1);
        assert!(!states[0].parked);
        assert_eq!(states[0].retry_after_secs, Some(30));
        assert_eq!(states[0].last_failure_ms, t0);

        // Ceil countdown, then half-open at the boundary.
        assert_eq!(
            scheduler.crash_loop_states(t0 + 29_000)[0].retry_after_secs,
            Some(1)
        );
        assert_eq!(
            scheduler.crash_loop_states(t0 + 30_000)[0].retry_after_secs,
            None
        );

        // Second consecutive failure: 60s backoff.
        scheduler.record_crash_loop_failure("slot-a", t0 + 30_000);
        let state_a = scheduler
            .crash_loop_states(t0 + 30_000)
            .into_iter()
            .find(|state| state.slot_id == "slot-a")
            .expect("slot-a state");
        assert_eq!(state_a.failures, 2);
        assert_eq!(state_a.retry_after_secs, Some(60));

        // Fifth consecutive failure parks (300s recheck hint even
        // far in the future — parked never half-opens).
        for _ in 0..3 {
            scheduler.record_crash_loop_failure("slot-a", t0 + 90_000);
        }
        let parked = scheduler
            .crash_loop_states(t0 + 900_000_000)
            .into_iter()
            .find(|state| state.slot_id == "slot-a")
            .expect("parked state");
        assert_eq!(parked.failures, 5);
        assert!(parked.parked);
        assert_eq!(parked.retry_after_secs, Some(300));
    }

    #[tokio::test]
    async fn health_timeout_retains_no_slot_and_retry_succeeds() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());

        // Port 1 on loopback refuses connections; the fake child
        // (`sleep`) is killed and reaped by the supervisor.
        let error = load_result(
            &mut scheduler,
            "a",
            10.0,
            1000,
            1,
            Duration::from_millis(300),
        )
        .await
        .expect_err("closed health port must fail");
        assert!(
            matches!(&error, RuntimeError::HealthTimeout { url, .. } if url == "http://127.0.0.1:1/health"),
            "got {error:?}"
        );
        assert_eq!(scheduler.list_slots().len(), 0);
        assert_eq!(scheduler.used_bytes(), 0);

        // S-03: the health failure feeds the crash-loop breaker, so
        // an immediate retry at +1s would be refused `CrashLooping`;
        // advance the synthetic clock past the 30s base backoff
        // (measured from failure completion, plus slack for the
        // ~300ms attempt elapsed) for the half-open trial.
        let slot = load_ok(&mut scheduler, "a", 10.0, 1000 + 35_000, port).await;
        assert!(slot.pid.is_some());
        assert_eq!(scheduler.list_slots().len(), 1);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn unknown_slot_operations_and_unload_stops_child() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());

        assert!(!scheduler.touch("missing", 1000));
        let pin_error = scheduler.pin("missing", true).expect_err("pin unknown");
        assert!(
            matches!(&pin_error, RuntimeError::SlotNotFound { slot_id } if slot_id.as_str() == "missing"),
            "got {pin_error:?}"
        );
        assert!(!scheduler.unload("missing").await.expect("unload unknown"));

        let slot = load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let pid = slot.pid.expect("pid");
        assert!(scheduler.unload("a").await.expect("unload a"));
        assert!(pid_gone(pid).await, "unloaded pid {pid} must be reaped");
        assert!(!scheduler.unload("a").await.expect("second unload"));
        assert_eq!(scheduler.used_bytes(), 0);

        server.abort();
    }

    #[tokio::test]
    async fn crashed_slot_is_pruned_and_budget_reusable() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let slot = load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let pid = slot.pid.expect("pid");

        let status = tokio::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .await
            .expect("kill child");
        assert!(status.success());

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while scheduler.used_bytes() != 0 {
            assert!(tokio::time::Instant::now() < deadline, "crash never pruned");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(scheduler.list_slots().len(), 0);

        load_ok(&mut scheduler, "a", 10.0, 2000, port).await;
        assert_eq!(scheduler.list_slots().len(), 1);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    /// Controllable health server modes for watchdog probe tests
    /// (S-05): the fake `Engine` child stays the `sleep` argv; only
    /// the health endpoint's behavior flips.
    const HEALTH_OK: u8 = 0;
    const HEALTH_FAIL: u8 = 1;
    const HEALTH_HANG: u8 = 2;

    async fn spawn_controllable_health_server(
        mode: Arc<std::sync::atomic::AtomicU8>,
    ) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind controllable health");
        let port = listener.local_addr().expect("addr").port();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mode = Arc::clone(&mode);
                tokio::spawn(async move {
                    let request = read_fake_request(&mut socket).await;
                    match mode.load(Ordering::SeqCst) {
                        HEALTH_FAIL => {
                            let _ = socket
                                .write_all(
                                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad",
                                )
                                .await;
                        }
                        HEALTH_HANG => {
                            // Accept-and-stall: hold the socket
                            // well past any probe timeout.
                            tokio::time::sleep(Duration::from_secs(10)).await;
                        }
                        _ => {
                            let _ = socket.write_all(&fake_response(request.as_bytes())).await;
                        }
                    }
                    let _ = socket.flush().await;
                });
            }
        });
        (port, handle)
    }

    async fn sigkill_pid(pid: u32) {
        let status = tokio::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .await
            .expect("kill child");
        assert!(status.success());
    }

    /// Drives `watchdog_tick` until it records a tombstone
    /// (bounded), returning that tick's records.
    async fn tick_until_tombstone(
        scheduler: &mut SlotScheduler,
        now_ms: i64,
    ) -> Vec<SlotTombstone> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let recorded = scheduler.watchdog_tick(now_ms).await;
            if !recorded.is_empty() {
                return recorded;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "watchdog tick never tombstoned the killed child"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[tokio::test]
    async fn watchdog_tick_tombstones_killed_child_once_and_reload_clears() {
        // S-05 acceptance: kill fake child (SIGKILL via pid) ->
        // tick tombstones it exactly once; reload clears the
        // tombstone (live wins); a repeat death increments the
        // flap count.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let slot = load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let pid = slot.pid.expect("pid");
        sigkill_pid(pid).await;

        let recorded = tick_until_tombstone(&mut scheduler, 5000).await;
        assert_eq!(recorded.len(), 1, "exactly one tombstone: {recorded:?}");
        let tombstone = &recorded[0];
        assert_eq!(tombstone.slot_id, "a");
        assert_eq!(tombstone.recipe_id.as_deref(), Some("test/a"));
        assert_eq!(tombstone.pid, Some(pid));
        assert_eq!(tombstone.died_at_ms, 5000);
        assert_eq!(tombstone.flap_count, 1);
        assert_eq!(
            tombstone.exit_signal,
            Some(9),
            "SIGKILL exit signal captured: {tombstone:?}"
        );
        assert!(
            tombstone.last_error.contains("exited"),
            "last_error: {}",
            tombstone.last_error
        );
        assert_eq!(scheduler.list_slots().len(), 0, "dead slot pruned");
        // Re-querying / re-ticking must not duplicate the death.
        assert_eq!(
            scheduler.watchdog_tick(6000).await.len(),
            0,
            "second tick must record no duplicate"
        );
        let retained = scheduler.tombstones();
        assert_eq!(retained.len(), 1, "no duplicate tombstone: {retained:?}");
        assert_eq!(retained[0].flap_count, 1);

        // Reload clears the tombstone; flap count persists, so the
        // next death of the same id increments it.
        load_ok(&mut scheduler, "a", 10.0, 2000, port).await;
        assert!(
            scheduler.tombstones().is_empty(),
            "successful reload must clear the tombstone"
        );
        let pid2 = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "a")
            .and_then(|slot| slot.pid)
            .expect("reloaded pid");
        sigkill_pid(pid2).await;
        let recorded2 = tick_until_tombstone(&mut scheduler, 7000).await;
        assert_eq!(recorded2.len(), 1);
        assert_eq!(recorded2[0].flap_count, 2, "repeat death increments flap");
        assert_eq!(recorded2[0].pid, Some(pid2));

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn explicit_unload_of_live_slot_records_no_tombstone() {
        // S-05: explicit unload is an operator action, not a death.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        assert!(scheduler.unload("a").await.expect("unload a"));
        assert!(
            scheduler.watchdog_tick(5000).await.is_empty(),
            "tick after unload must record nothing"
        );
        assert!(
            scheduler.tombstones().is_empty(),
            "explicit unload must not tombstone"
        );
        server.abort();
    }

    #[tokio::test]
    async fn pin_error_preserves_flap_unload_tombstone_only_clears_it() {
        // Review M-1: a `SlotNotFound` pin resets NOTHING (flap
        // included); an unload of a tombstone-only id is operator
        // cleanup — it clears the tombstone, resets flap, and
        // reports `Ok(true)` (symmetric with the breaker reset).
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let pid = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "a")
            .and_then(|slot| slot.pid)
            .expect("pid");
        sigkill_pid(pid).await;
        let recorded = tick_until_tombstone(&mut scheduler, 5000).await;
        assert_eq!(recorded[0].flap_count, 1);

        // Tombstone-only id: no live slot, no breaker -> pin errors…
        let error = scheduler.pin("a", true).expect_err("pin tombstone-only id");
        assert!(
            matches!(&error, RuntimeError::SlotNotFound { slot_id } if slot_id == "a"),
            "got {error:?}"
        );
        // …and the failed pin must NOT have reset the flap count:
        // reload + die again reads flap 2, not 1.
        load_ok(&mut scheduler, "a", 10.0, 2000, port).await;
        let pid2 = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "a")
            .and_then(|slot| slot.pid)
            .expect("reloaded pid");
        sigkill_pid(pid2).await;
        let recorded2 = tick_until_tombstone(&mut scheduler, 6000).await;
        assert_eq!(recorded2[0].flap_count, 2, "failed pin must not reset flap");

        // Unload of the tombstone-only id: clears record + flap.
        assert!(
            scheduler.unload("a").await.expect("unload tombstone-only"),
            "clearing a tombstone is an operator reset -> Ok(true)"
        );
        assert!(
            scheduler.tombstones().is_empty(),
            "tombstone-only unload clears the tombstone"
        );
        load_ok(&mut scheduler, "a", 10.0, 3000, port).await;
        let pid3 = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "a")
            .and_then(|slot| slot.pid)
            .expect("reloaded pid");
        sigkill_pid(pid3).await;
        let recorded3 = tick_until_tombstone(&mut scheduler, 7000).await;
        assert_eq!(recorded3[0].flap_count, 1, "unload must have reset flap");
        // Truly unknown id still reports false.
        assert!(
            !scheduler
                .unload("never-existed")
                .await
                .expect("unload unknown"),
            "unknown id stays Ok(false)"
        );
        server.abort();
    }

    #[tokio::test]
    async fn state_restore_pin_preserves_flap_count() {
        // Review M-2 (scheduler side): `pin_for_state_restore`
        // (gateway stored-pin restoration) must NOT reset flap —
        // die (1), reload + restore pin, die again reads flap 2.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let pid = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "a")
            .and_then(|slot| slot.pid)
            .expect("pid");
        sigkill_pid(pid).await;
        assert_eq!(
            tick_until_tombstone(&mut scheduler, 5000).await[0].flap_count,
            1
        );

        load_ok(&mut scheduler, "a", 10.0, 2000, port).await;
        scheduler
            .pin_for_state_restore("a", true)
            .expect("restore pin on live slot");
        assert!(
            scheduler
                .list_slots()
                .iter()
                .any(|slot| slot.id == "a" && slot.pinned),
            "restore must apply the pin"
        );
        let pid2 = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "a")
            .and_then(|slot| slot.pid)
            .expect("reloaded pid");
        sigkill_pid(pid2).await;
        let recorded = tick_until_tombstone(&mut scheduler, 6000).await;
        assert_eq!(recorded[0].flap_count, 2, "restore pin must not reset flap");
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn entry_prune_death_counts_as_unacked_tombstone() {
        // Review M-3 (scheduler side): a death discovered by an
        // ENTRY-POINT prune (here `list_slots`, no tick) still
        // increments the unacked count, survives a tick that
        // records nothing new, and acks saturating.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        assert_eq!(scheduler.unacked_tombstone_count(), 0);
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let pid = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "a")
            .and_then(|slot| slot.pid)
            .expect("pid");
        sigkill_pid(pid).await;
        // Entry prune discovers the death (bounded poll like the
        // other prune tests — no watchdog_tick call).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !scheduler.list_slots().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "entry prune never fired"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(scheduler.tombstones().len(), 1);
        assert_eq!(
            scheduler.unacked_tombstone_count(),
            1,
            "entry-prune discovery must count as unacked for the next tick sweep"
        );
        // A tick that records nothing new must not clear it (the
        // gateway sweeps + acks based on this count).
        assert_eq!(scheduler.watchdog_tick(6000).await.len(), 0);
        assert_eq!(scheduler.unacked_tombstone_count(), 1);
        scheduler.ack_tombstones(1);
        assert_eq!(scheduler.unacked_tombstone_count(), 0);
        scheduler.ack_tombstones(99);
        assert_eq!(scheduler.unacked_tombstone_count(), 0, "ack saturates");
        server.abort();
    }

    /// Adapter whose child reaches `Running` under the external
    /// health server, then exits with code 3 on its own (review
    /// pin TEST: exit-code capture, complementing the SIGKILL
    /// signal capture).
    struct ExitThreeAdapter {
        engine: Engine,
    }

    impl EngineAdapter for ExitThreeAdapter {
        fn engine(&self) -> Engine {
            self.engine
        }

        fn binary_name(&self) -> &'static str {
            "python3"
        }

        fn health_url(&self, host: &str, port: u16) -> String {
            format!("http://{host}:{port}/health")
        }

        fn readiness_probe_kind(&self) -> crate::ReadinessProbeKind {
            crate::ReadinessProbeKind::ModelsNonEmpty
        }

        fn build_command(&self, req: &LaunchRequest) -> Result<crate::LaunchCommand, RuntimeError> {
            Ok(crate::LaunchCommand {
                program: "python3".to_string(),
                args: vec![
                    "-c".to_string(),
                    "import sys, time; time.sleep(1); sys.exit(3)".to_string(),
                ],
                env: Vec::new(),
                mode: req.mode,
                container_image: req.container_image.clone(),
                container_name: None,
            })
        }
    }

    #[tokio::test]
    async fn self_exit_code_3_tombstone_carries_exit_code() {
        let (port, server) = spawn_health_server().await;
        let factory: AdapterFactory =
            Arc::new(|engine| Box::new(ExitThreeAdapter { engine }) as Box<dyn EngineAdapter>);
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), factory);
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        // Child exits(3) ~1s after spawn; tick (bounded) tombstones.
        let recorded = tick_until_tombstone(&mut scheduler, 5000).await;
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].exit_code,
            Some(3),
            "exit code captured: {:?}",
            recorded[0]
        );
        assert_eq!(recorded[0].exit_signal, None);
        server.abort();
    }

    #[tokio::test]
    async fn tombstone_ring_bounded_64_fifo_and_dedupes() {
        // S-05 unit acceptance: ring capacity 64 with FIFO
        // eviction; same slot-id+pid re-presentation dedupes.
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let dead_poll = SlotPoll {
            running: false,
            exit_code: Some(1),
            exit_signal: None,
            exit_status: Some("exit status: 1".to_string()),
            starter_gone: false,
        };
        for index in 0..70_u32 {
            let recorded = scheduler.record_tombstone(
                &format!("slot-{index}"),
                Some("test/x".to_string()),
                Some(1000 + index),
                SlotState::Running,
                &dead_poll,
                1000,
            );
            assert!(recorded.is_some(), "death {index} recorded");
        }
        let ring = scheduler.tombstones();
        assert_eq!(ring.len(), SLOT_TOMBSTONE_RING_CAPACITY);
        assert_eq!(ring[0].slot_id, "slot-6", "oldest six evicted FIFO");
        assert_eq!(ring[63].slot_id, "slot-69");
        // Dedupe: same slot-id+pid again counts/logs nothing new.
        let duplicate = scheduler.record_tombstone(
            "slot-69",
            Some("test/x".to_string()),
            Some(1069),
            SlotState::Running,
            &dead_poll,
            2000,
        );
        assert!(duplicate.is_none(), "same death must dedupe");
        let ring = scheduler.tombstones();
        assert_eq!(ring.len(), SLOT_TOMBSTONE_RING_CAPACITY);
        assert_eq!(ring[63].flap_count, 1, "dedupe must not bump flap");
    }

    #[tokio::test]
    async fn hung_slot_flagged_stalled_not_killed_and_recovers() {
        // S-05 acceptance: health starts failing, then hanging,
        // after `Running` -> `stalled` flagged, child NOT killed
        // (pid alive), slot still listed; recovery clears.
        let mode = Arc::new(std::sync::atomic::AtomicU8::new(HEALTH_OK));
        let (port, server) = spawn_controllable_health_server(Arc::clone(&mode)).await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        scheduler.set_watchdog_probe_timeout(Duration::from_millis(200));
        let slot = load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        let pid = slot.pid.expect("pid");

        mode.store(HEALTH_FAIL, Ordering::SeqCst);
        // In-use guard (review pin TEST): while a request is in
        // flight the tick must skip probing entirely — a long run
        // holds health down by itself — so no streak accrues.
        assert!(scheduler.mark_in_use("a"));
        for _ in 0..3 {
            scheduler.watchdog_tick(2500).await;
        }
        assert!(scheduler.unmark_in_use("a"));
        let listed = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "a")
            .expect("in-use slot still listed");
        assert!(
            !listed.stalled,
            "in-use ticks must not accrue probe failures"
        );
        for tick_no in 1..=3 {
            scheduler.watchdog_tick(3000).await;
            let listed = scheduler
                .list_slots()
                .into_iter()
                .find(|slot| slot.id == "a")
                .expect("hung slot still listed");
            assert_eq!(listed.state, SlotState::Running);
            assert_eq!(
                listed.stalled,
                tick_no >= 3,
                "stalled only at the failure threshold (tick {tick_no})"
            );
        }
        assert!(
            std::fs::metadata(format!("/proc/{pid}")).is_ok(),
            "stalled child must NOT be killed"
        );

        mode.store(HEALTH_OK, Ordering::SeqCst);
        scheduler.watchdog_tick(4000).await;
        let listed = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "a")
            .expect("recovered slot still listed");
        assert!(!listed.stalled, "successful probe clears stalled");

        // Hanging endpoint: each probe bounded by the 200ms
        // timeout, streak still flags, child still alive.
        mode.store(HEALTH_HANG, Ordering::SeqCst);
        let started = tokio::time::Instant::now();
        for _ in 0..3 {
            scheduler.watchdog_tick(5000).await;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "hung probes must be timeout-bounded: {:?}",
            started.elapsed()
        );
        let listed = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "a")
            .expect("hanging slot still listed");
        assert!(listed.stalled, "hanging health must flag stalled");
        assert!(
            std::fs::metadata(format!("/proc/{pid}")).is_ok(),
            "hanging child must NOT be killed"
        );
        mode.store(HEALTH_OK, Ordering::SeqCst);
        scheduler.watchdog_tick(6000).await;
        let listed = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "a")
            .expect("slot still listed");
        assert!(!listed.stalled, "recovery after hang clears stalled");

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn warming_slot_never_tombstoned_while_child_alive() {
        // S-05 + S-04: a `Warming` slot whose child is alive is
        // never tombstoned (and never probed) by the tick.
        let gate = Arc::new(GateLatch::default());
        let (port, server) = spawn_fake_upstream(
            MODELS_OK_BODY.to_string(),
            MODELS_OK_BODY.to_string(),
            Some(Arc::clone(&gate)),
        )
        .await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let recipe = recipe("slow", 10.0);
        let cancelled = tokio::time::timeout(
            Duration::from_millis(200),
            scheduler.ensure_loaded(
                "slow",
                &recipe,
                &tune(),
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                2000,
                Duration::from_secs(10),
                Duration::from_millis(25),
            ),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "caller must time out during gated models"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if scheduler
                .list_slots()
                .iter()
                .any(|slot| slot.id == "slow" && slot.state == SlotState::Warming)
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Warming never observed"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let recorded = scheduler.watchdog_tick(9000).await;
        assert!(recorded.is_empty(), "Warming tick records no tombstone");
        assert!(
            scheduler.tombstones().is_empty(),
            "Warming slot with live child must not be tombstoned"
        );
        let slow = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "slow")
            .expect("Warming slot still listed after tick");
        assert_eq!(slow.state, SlotState::Warming);
        assert!(!slow.stalled, "Warming slots are never probe-flagged");

        gate.release();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if scheduler
                .list_slots()
                .iter()
                .any(|slot| slot.id == "slow" && slot.state == SlotState::Running)
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "released readiness must finalize to Running"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn invalid_inputs_and_tie_break_and_multi_eviction() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());

        // Blank id / negative now rejected before any spawn/prune churn.
        let good = recipe("a", 10.0);
        for (id, now_ms) in [("", 1000), ("has space", 1000), ("a", -1)] {
            let err = scheduler
                .ensure_loaded(
                    id,
                    &good,
                    &tune(),
                    PathBuf::from("/models/model.gguf"),
                    "127.0.0.1".to_string(),
                    port,
                    ExecutionMode::Native,
                    None,
                    now_ms,
                    Duration::from_secs(5),
                    Duration::from_millis(25),
                )
                .await
                .expect_err("invalid ensure_loaded input");
            assert!(
                matches!(err, RuntimeError::InvalidLaunch(_)),
                "{id}/{now_ms} gave {err:?}"
            );
        }
        assert_eq!(scheduler.list_slots().len(), 0);

        // Tie-break: equal last_used evicts lexicographically smallest id.
        load_ok(&mut scheduler, "b-slot", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "a-slot", 10.0, 1000, port).await;
        // Invalid launch (bad recipe ram) evicts nothing.
        let bad = recipe("c", f64::NAN);
        let err = scheduler
            .ensure_loaded(
                "c",
                &bad,
                &tune(),
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                2000,
                Duration::from_secs(5),
                Duration::from_millis(25),
            )
            .await
            .expect_err("NaN ram must fail");
        assert!(matches!(err, RuntimeError::InvalidLaunch(_)));
        assert_eq!(slot_ids(&mut scheduler), vec!["a-slot", "b-slot"]);

        // Multi-eviction: 30 GiB need == allocatable, with 20 used,
        // must evict BOTH 10 GiB slots (only exactly-fitting-need path).
        load_ok(&mut scheduler, "big", 30.0, 3000, port).await;
        assert_eq!(slot_ids(&mut scheduler), vec!["big"]);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn cancelled_ensure_keeps_pending_reservation_until_finalized() {
        // Cancel the caller future mid-health-wait: the detached
        // starter keeps ownership, the Pending reservation stays
        // accounted, and a later ensure_loaded reattaches to the
        // finalized Running slot (single child, no orphan).
        let (keeper_port, keeper_server) = spawn_health_server().await;
        let (port, gate, slow_server) = spawn_gated_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "keeper", 10.0, 1000, keeper_port).await;

        let recipe = recipe("slow", 10.0);
        let cancelled = tokio::time::timeout(
            Duration::from_millis(50),
            scheduler.ensure_loaded(
                "slow",
                &recipe,
                &tune(),
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                2000,
                Duration::from_secs(30),
                Duration::from_millis(25),
            ),
        )
        .await;
        assert!(cancelled.is_err(), "caller future must time out first");
        // Pending reservation is visible+accounted immediately.
        assert_eq!(scheduler.used_bytes(), 20 * GIB);
        gate.release();

        // Reservation is accounted while startup continues detached.
        // (list_slots prunes/reconciles; Pending counts as used.)
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut finalized = false;
        while tokio::time::Instant::now() < deadline {
            let slots = scheduler.list_slots();
            if slots
                .iter()
                .any(|slot| slot.id == "slow" && slot.state == SlotState::Running)
            {
                finalized = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(finalized, "detached starter must finalize the slot");
        assert_eq!(slot_ids(&mut scheduler), vec!["keeper", "slow"]);

        // Reattach: same slot, no second spawn (pid stable + accounted once).
        let before = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "slow")
            .expect("slow slot")
            .pid;
        load_ok(&mut scheduler, "slow", 10.0, 3000, port).await;
        let after = scheduler
            .list_slots()
            .into_iter()
            .find(|slot| slot.id == "slow")
            .expect("slow slot")
            .pid;
        assert_eq!(before, after, "reattach must not respawn");
        assert_eq!(scheduler.used_bytes(), 20 * GIB);

        unload_all(&mut scheduler).await;
        keeper_server.abort();
        slow_server.abort();
    }

    #[tokio::test]
    async fn logs_for_unknown_is_none_and_starter_owned_slot_answers() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        assert_eq!(scheduler.logs_for("missing"), None);
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        // `sleep 30` writes nothing: the starter-owned supervisor
        // answers over the Logs control channel with an empty ring.
        assert_eq!(scheduler.logs_for("a"), Some(Vec::new()));
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn crash_loop_backoff_blocks_with_zero_builds_then_half_open_fails_longer() {
        // S-03 acceptance: attempt 1 spawns and health-times-out; an
        // immediate retry is refused `CrashLooping` (retry_after>0)
        // with zero additional builds/spawns; advancing past the
        // backoff permits exactly one half-open spawn, whose failure
        // re-backs-off for longer.
        let builds = Arc::new(AtomicU64::new(0));
        let mut scheduler =
            SlotScheduler::new(budget(30 * GIB), counting_factory(Arc::clone(&builds)));
        let t0 = 1_700_000_000_000_i64;

        let error = load_result(&mut scheduler, "a", 10.0, t0, 1, Duration::from_millis(200))
            .await
            .expect_err("closed health port must fail");
        assert!(
            matches!(error, RuntimeError::HealthTimeout { .. }),
            "attempt 1 must be the real health failure, got {error:?}"
        );
        let builds_after_first = builds.load(Ordering::SeqCst);
        assert!(builds_after_first > 0, "attempt 1 must have built/spawned");

        let error = load_result(
            &mut scheduler,
            "a",
            10.0,
            t0 + 1_000,
            1,
            Duration::from_millis(200),
        )
        .await
        .expect_err("in-backoff retry must be refused");
        let first_retry_after = crash_looping_retry_after(&error, "a");
        // Completion-stamped (defect 1): remaining ≈ 30s base +
        // attempt elapsed (~0.2s+) − 1s probe offset, so 29s floor
        // plus elapsed slack — assert the level, not an exact second.
        assert!(
            (29..=35).contains(&first_retry_after),
            "base-level retry_after expected, got {first_retry_after}"
        );
        assert_eq!(
            builds.load(Ordering::SeqCst),
            builds_after_first,
            "in-backoff refusal must cause zero additional builds/spawns"
        );

        // Half-open past the completion-stamped expiry (30s backoff
        // + attempt elapsed + 5s slack): one real spawn.
        let error = load_result(
            &mut scheduler,
            "a",
            10.0,
            t0 + 35_000,
            1,
            Duration::from_millis(200),
        )
        .await
        .expect_err("half-open trial must really attempt (health failure)");
        assert!(
            matches!(error, RuntimeError::HealthTimeout { .. }),
            "half-open must spawn, got {error:?}"
        );
        assert_eq!(
            builds.load(Ordering::SeqCst),
            builds_after_first * 2,
            "half-open must be exactly one more spawn attempt"
        );

        // Failing the half-open trial backs off longer (60s level).
        let error = load_result(
            &mut scheduler,
            "a",
            10.0,
            t0 + 36_000,
            1,
            Duration::from_millis(200),
        )
        .await
        .expect_err("post-half-open retry must be refused again");
        let retry_after = crash_looping_retry_after(&error, "a");
        assert!(
            (59..=65).contains(&retry_after),
            "second failure backs off at the 60s level, got {retry_after}"
        );
        assert!(
            retry_after > first_retry_after,
            "backoff must grow after a failed trial"
        );
        assert_eq!(
            builds.load(Ordering::SeqCst),
            builds_after_first * 2,
            "refused retry must not build/spawn"
        );
    }

    #[tokio::test]
    async fn crash_loop_parks_after_n_failures_until_unload_resets() {
        // S-03 acceptance: N consecutive failures park the slot —
        // no spawn even long after the normal backoff cap — until
        // an unload reset, after which the next attempt spawns.
        let builds = Arc::new(AtomicU64::new(0));
        let mut scheduler =
            SlotScheduler::new(budget(30 * GIB), counting_factory(Arc::clone(&builds)));
        let t0 = 1_700_000_000_000_i64;
        let last_failure = drive_to_parked(&mut scheduler, "a", t0).await;
        let builds_at_park = builds.load(Ordering::SeqCst);
        assert_eq!(
            scheduler.list_slots().len(),
            0,
            "parked slot has no live Slot"
        );

        for probe_now in [last_failure + 300_000, last_failure + 10_000_000] {
            let error = load_result(
                &mut scheduler,
                "a",
                10.0,
                probe_now,
                1,
                Duration::from_millis(200),
            )
            .await
            .expect_err("parked slot must refuse loads");
            assert_eq!(
                crash_looping_retry_after(&error, "a"),
                CRASH_LOOP_PARKED_RETRY_AFTER_SECS,
                "parked retry_after must stay > 0"
            );
            assert_eq!(
                builds.load(Ordering::SeqCst),
                builds_at_park,
                "parked refusal must not build/spawn"
            );
        }

        // Unload resets the breaker (operator intent) even though
        // no live Slot exists, and reports the reset.
        assert!(
            scheduler.unload("a").await.expect("unload parked"),
            "unload of a breaker-only slot must report true"
        );
        assert!(
            !scheduler.unload("a").await.expect("second unload"),
            "second unload (no slot, no breaker) must report false"
        );

        let error = load_result(
            &mut scheduler,
            "a",
            10.0,
            last_failure + 10_000_000,
            1,
            Duration::from_millis(200),
        )
        .await
        .expect_err("post-reset attempt must really spawn (health failure)");
        assert!(
            matches!(error, RuntimeError::HealthTimeout { .. }),
            "post-reset attempt must spawn, got {error:?}"
        );
        assert!(
            builds.load(Ordering::SeqCst) > builds_at_park,
            "post-reset attempt must build/spawn again"
        );
    }

    #[tokio::test]
    async fn crash_loop_park_resets_via_pin_on_breaker_only_slot() {
        // S-03 acceptance: pin resets a parked breaker. The parked
        // slot has no live Slot, so pin must still succeed (clearing
        // the breaker record) instead of `SlotNotFound`.
        let builds = Arc::new(AtomicU64::new(0));
        let mut scheduler =
            SlotScheduler::new(budget(30 * GIB), counting_factory(Arc::clone(&builds)));
        let t0 = 1_700_000_000_000_i64;
        let last_failure = drive_to_parked(&mut scheduler, "a", t0).await;
        let builds_at_park = builds.load(Ordering::SeqCst);

        scheduler
            .pin("a", true)
            .expect("pin must reset a parked breaker-only slot");
        assert_eq!(scheduler.list_slots().len(), 0);

        let error = load_result(
            &mut scheduler,
            "a",
            10.0,
            last_failure + 1_000,
            1,
            Duration::from_millis(200),
        )
        .await
        .expect_err("post-pin attempt must really spawn (health failure)");
        assert!(
            matches!(error, RuntimeError::HealthTimeout { .. }),
            "post-pin attempt must spawn, got {error:?}"
        );
        assert!(
            builds.load(Ordering::SeqCst) > builds_at_park,
            "post-pin attempt must build/spawn again"
        );
    }

    #[tokio::test]
    async fn crash_loop_success_clears_counter_so_next_failure_starts_at_base() {
        // S-03 acceptance: a success after failures clears the
        // counter, so the NEXT failure (after the loaded child is
        // killed — no pin/unload involved) backs off from the base
        // again, not from the pre-success level.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let t0 = 1_700_000_000_000_i64;

        let error = load_result(&mut scheduler, "a", 10.0, t0, 1, Duration::from_millis(200))
            .await
            .expect_err("first load must health-time-out");
        assert!(matches!(error, RuntimeError::HealthTimeout { .. }));

        let slot = load_ok(&mut scheduler, "a", 10.0, t0 + 35_000, port).await;
        let pid = slot.pid.expect("half-open success pid");

        // Kill the child (no pin/unload): prune removes the corpse,
        // leaving success-clearing — not a reset — as the only
        // reason the next failure restarts at base.
        let status = tokio::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .await
            .expect("kill child");
        assert!(status.success());
        // Close the port for real: aborting the fake health
        // server removes the listener the successful load
        // polled. (Leaving it up made this load race the 200ms
        // health timeout against a live listener — a
        // parallel-load flake: the fresh `sleep` child was
        // health-checked against the stale server and could
        // reach Running instead of timing out.)
        server.abort();
        // Both post-kill conditions must hold before the next
        // load, or it can succeed instead of health-timing-out:
        // (1) the corpse is pruned, else ensure reattaches to the
        // not-yet-pruned Running record instead of spawning
        // fresh; (2) the aborted listener refuses connects, else
        // the fresh child is health-checked against the stale
        // server and can reach Running. Sequential bounded polls
        // (house pattern), not fixed sleeps.
        //
        // (1) Synchronize on the corpse being pruned before the
        // post-kill load: `kill` signals the child but the
        // zombie is only reaped when the scheduler next polls
        // it, and under parallel load the post-kill ensure
        // could otherwise reattach to the not-yet-pruned
        // Running record instead of spawning fresh. Bounded
        // state poll (house pattern), not a fixed sleep.
        // `list_slots` prunes dead slots first, so polling it
        // drives the reap.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if !scheduler
                .list_slots()
                .iter()
                .any(|slot| slot.id == "a" && slot.pid == Some(pid))
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "killed child must be pruned before the post-kill load"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // (2) abort() only schedules cancellation: the listener stays
        // bound until the task is polled again, which under load
        // can lose the race above. Wait until connects are
        // refused so the closed port is a fact, not a hope.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err()
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "health server port {port} still accepting after abort"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let t1 = t0 + 40_000;
        let error = load_result(&mut scheduler, "a", 10.0, t1, 1, Duration::from_millis(200))
            .await
            .expect_err("post-kill closed-port load must health-time-out");
        assert!(
            matches!(error, RuntimeError::HealthTimeout { .. }),
            "got {error:?}"
        );

        let error = load_result(
            &mut scheduler,
            "a",
            10.0,
            t1 + 1_000,
            1,
            Duration::from_millis(200),
        )
        .await
        .expect_err("retry inside the fresh backoff must be refused");
        let retry_after = crash_looping_retry_after(&error, "a");
        assert!(
            (29..=35).contains(&retry_after) && retry_after < 59,
            "success must have cleared the counter: base 30s level, not 60s; got {retry_after}"
        );

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn preflight_failures_never_trip_crash_loop_breaker() {
        // S-03 acceptance: preflight-invalid failures
        // (`InvalidLaunch` estimate, `BudgetExceeded`,
        // `InsufficientHostRam`; build-command `InvalidLaunch` has
        // its own test below) never count — repeated attempts
        // keep returning their own error, never `CrashLooping`,
        // and a later valid load spawns immediately.
        let (port, server) = spawn_health_server().await;
        let t0 = 1_700_000_000_000_i64;

        // InvalidLaunch (NaN estimate) + BudgetExceeded, repeated
        // past the park threshold on one scheduler.
        let builds = Arc::new(AtomicU64::new(0));
        let mut scheduler =
            SlotScheduler::new(budget(30 * GIB), counting_factory(Arc::clone(&builds)));
        let bad_ram = recipe("bad-ram", f64::NAN);
        for i in 0..6 {
            let error = load_recipe_result(
                &mut scheduler,
                "bad-ram",
                &bad_ram,
                t0 + i * 1_000,
                port,
                Duration::from_secs(5),
            )
            .await
            .expect_err("NaN estimate must fail preflight");
            assert!(
                matches!(error, RuntimeError::InvalidLaunch(_)),
                "attempt {i} must stay InvalidLaunch, got {error:?}"
            );
        }
        for i in 0..3 {
            let error = load_result(
                &mut scheduler,
                "huge",
                31.0,
                t0 + i * 1_000,
                port,
                Duration::from_secs(5),
            )
            .await
            .expect_err("over-budget load must fail preflight");
            assert!(
                matches!(error, RuntimeError::BudgetExceeded { .. }),
                "attempt {i} must stay BudgetExceeded, got {error:?}"
            );
        }
        assert_eq!(
            builds.load(Ordering::SeqCst),
            0,
            "estimate/budget preflight refusals happen before any adapter build"
        );

        // The same slot id loads immediately afterwards: the
        // breaker was never tripped.
        load_ok(&mut scheduler, "bad-ram", 10.0, t0 + 10_000, port).await;
        unload_all(&mut scheduler).await;

        // InsufficientHostRam, repeated, on a host-aware scheduler.
        let mut host_scheduler = SlotScheduler::with_host_memory(
            budget(100 * GIB),
            fake_factory(),
            Some(64 * GIB),
            Some(64),
        );
        let big = recipe_with_min("big", 10.0, 128);
        for i in 0..3 {
            let error = load_recipe_result(
                &mut host_scheduler,
                "big",
                &big,
                t0 + i * 1_000,
                port,
                Duration::from_secs(5),
            )
            .await
            .expect_err("128 GiB minimum must be refused on a 64 GiB host");
            assert!(
                matches!(error, RuntimeError::InsufficientHostRam { .. }),
                "attempt {i} must stay InsufficientHostRam, got {error:?}"
            );
        }
        let fits = recipe_with_min("big", 10.0, 32);
        load_recipe_result(
            &mut host_scheduler,
            "big",
            &fits,
            t0 + 10_000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("valid load after preflight refusals must spawn");
        unload_all(&mut host_scheduler).await;

        server.abort();
    }

    #[tokio::test]
    async fn preflight_build_failure_never_trips_crash_loop_breaker() {
        // S-03: `InvalidLaunch` from `build_command` is still
        // preflight (the starter/spawn never runs), so repeating it
        // past the park threshold keeps returning `InvalidLaunch`.
        let t0 = 1_700_000_000_000_i64;
        let mut build_scheduler = SlotScheduler::new(
            budget(30 * GIB),
            Arc::new(|engine| Box::new(FailBuildAdapter { engine }) as Box<dyn EngineAdapter>),
        );
        for i in 0..6 {
            let error = load_result(
                &mut build_scheduler,
                "bad-build",
                10.0,
                t0 + i * 1_000,
                1,
                Duration::from_secs(5),
            )
            .await
            .expect_err("failing build_command must fail preflight");
            assert!(
                matches!(error, RuntimeError::InvalidLaunch(_)),
                "attempt {i} must stay InvalidLaunch, got {error:?}"
            );
        }
        assert_eq!(build_scheduler.list_slots().len(), 0);
    }

    #[tokio::test]
    async fn spawn_failure_feeds_crash_loop_breaker() {
        // S-03: a spawn failure (`Io`, nonexistent program) counts
        // exactly like a health failure — the next attempt inside
        // the backoff is refused without building.
        let builds = Arc::new(AtomicU64::new(0));
        let counting_builds = Arc::clone(&builds);
        let mut scheduler = SlotScheduler::new(
            budget(30 * GIB),
            Arc::new(move |engine| {
                counting_builds.fetch_add(1, Ordering::SeqCst);
                Box::new(NoSpawnAdapter { engine }) as Box<dyn EngineAdapter>
            }),
        );
        let t0 = 1_700_000_000_000_i64;

        let error = load_result(&mut scheduler, "a", 10.0, t0, 1, Duration::from_secs(5))
            .await
            .expect_err("nonexistent program must fail to spawn");
        assert!(
            matches!(error, RuntimeError::Io(_)),
            "attempt 1 must be the real spawn failure, got {error:?}"
        );
        let builds_after_first = builds.load(Ordering::SeqCst);
        assert!(builds_after_first > 0);

        let error = load_result(
            &mut scheduler,
            "a",
            10.0,
            t0 + 1_000,
            1,
            Duration::from_secs(5),
        )
        .await
        .expect_err("in-backoff retry must be refused");
        let retry_after = crash_looping_retry_after(&error, "a");
        assert!(
            (29..=35).contains(&retry_after),
            "base-level retry_after expected, got {retry_after}"
        );
        assert_eq!(
            builds.load(Ordering::SeqCst),
            builds_after_first,
            "in-backoff refusal must not build/spawn"
        );
    }

    #[tokio::test]
    async fn crash_loop_failure_stamp_is_completion_not_attempt_start() {
        // Review defect 1 regression: production loads burn up to a
        // 300s health timeout, so a failure stamped at attempt
        // START leaves every pre-park backoff already expired by
        // the first retry. The stamp must be the completion time
        // (start + real elapsed). Simulated production gap without
        // real sleeps: cancel the caller mid-attempt (short 600ms
        // health timeout on the closed port), backdate the attempt
        // `Instant` by 60s in-module (a 60s-long attempt — beyond
        // the 30s base backoff), then retry at simulated
        // completion + 1s: it must be refused `CrashLooping` with
        // zero builds. With a start stamp the retry instant
        // (t0+61s) is past t0+30s and the attempt would spawn.
        let builds = Arc::new(AtomicU64::new(0));
        let mut scheduler =
            SlotScheduler::new(budget(30 * GIB), counting_factory(Arc::clone(&builds)));
        let t0 = 1_700_000_000_000_i64;
        let recipe = recipe("a", 10.0);

        let cancelled = tokio::time::timeout(
            Duration::from_millis(50),
            scheduler.ensure_loaded(
                "a",
                &recipe,
                &tune(),
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                1,
                ExecutionMode::Native,
                None,
                t0,
                Duration::from_millis(600),
                Duration::from_millis(25),
            ),
        )
        .await;
        assert!(cancelled.is_err(), "caller future must time out first");
        // Wait until the detached starter has built its adapter.
        for _ in 0..100 {
            if builds.load(Ordering::SeqCst) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            builds.load(Ordering::SeqCst) >= 2,
            "starter must have built"
        );

        let index = scheduler
            .slots
            .iter()
            .position(|managed| managed.slot.id == "a")
            .expect("pending record survives cancellation");
        scheduler.slots[index].started_instant = scheduler.slots[index]
            .started_instant
            .checked_sub(Duration::from_secs(60))
            .expect("monotonic origin must predate the process by >60s");

        // The starter health-times-out after ~600ms real; polling
        // reconciles the outcome, recording the completion stamp
        // (≈ t0 + 60s simulated) and dropping the reservation.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !scheduler.list_slots().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "detached failure never reconciled"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let builds_after_failure = builds.load(Ordering::SeqCst);

        let error = load_result(
            &mut scheduler,
            "a",
            10.0,
            t0 + 61_000,
            1,
            Duration::from_millis(200),
        )
        .await
        .expect_err("retry at simulated completion+1s must be refused");
        let retry_after = crash_looping_retry_after(&error, "a");
        assert!(
            (29..=35).contains(&retry_after),
            "completion-stamped base backoff expected, got {retry_after}"
        );
        assert_eq!(
            builds.load(Ordering::SeqCst),
            builds_after_failure,
            "refused retry must not build/spawn"
        );
    }

    #[tokio::test]
    async fn retained_failed_slot_surfaces_crash_looping_instead_of_ok() {
        // Review defect 2: a retained-child `Failed` reservation
        // must not be handed out `Ok` while the breaker is tripped.
        // White-box setup (forcing a real `TerminationUnconfirmed`
        // deterministically is impractical): flip a loaded slot to
        // `Failed` and insert its breaker record directly.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let t0 = 1_700_000_000_000_i64;
        load_ok(&mut scheduler, "a", 10.0, t0, port).await;

        let managed = scheduler
            .slots
            .iter_mut()
            .find(|managed| managed.slot.id == "a")
            .expect("loaded slot");
        managed.slot.state = SlotState::Failed;
        scheduler.crash_loops.insert(
            "a".to_string(),
            CrashLoopState {
                failures: 1,
                last_failure_ms: t0,
            },
        );

        let error = load_result(
            &mut scheduler,
            "a",
            10.0,
            t0 + 1_000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("retained Failed with a tripped breaker must refuse");
        assert_eq!(crash_looping_retry_after(&error, "a"), 29);

        // Expired breaker: the pre-existing retained semantics are
        // preserved (the `Failed` reservation is returned `Ok`).
        scheduler.crash_loops.insert(
            "a".to_string(),
            CrashLoopState {
                failures: 1,
                last_failure_ms: t0 - 60_000,
            },
        );
        let slot = load_result(
            &mut scheduler,
            "a",
            10.0,
            t0 + 1_000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("expired breaker preserves retained reservation semantics");
        assert_eq!(slot.state, SlotState::Failed);

        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn crash_loop_pending_joiner_gets_crash_looping_after_failure() {
        // Review defect 3: a caller joining an in-flight attempt
        // that settles as a failure gets `CrashLooping` with the
        // remaining backoff, not `InvalidLaunch("startup did not
        // complete")`. Cancel the first caller mid-health-wait
        // (closed port, 300ms health timeout), then join.
        let builds = Arc::new(AtomicU64::new(0));
        let mut scheduler =
            SlotScheduler::new(budget(30 * GIB), counting_factory(Arc::clone(&builds)));
        let t0 = 1_700_000_000_000_i64;
        let recipe = recipe("a", 10.0);

        let cancelled = tokio::time::timeout(
            Duration::from_millis(50),
            scheduler.ensure_loaded(
                "a",
                &recipe,
                &tune(),
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                1,
                ExecutionMode::Native,
                None,
                t0,
                Duration::from_millis(300),
                Duration::from_millis(25),
            ),
        )
        .await;
        assert!(cancelled.is_err(), "caller future must time out first");
        for _ in 0..100 {
            if builds.load(Ordering::SeqCst) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let builds_after_attempt = builds.load(Ordering::SeqCst);
        assert!(builds_after_attempt >= 2, "starter must have built");

        let error = load_result(
            &mut scheduler,
            "a",
            10.0,
            t0 + 1_000,
            1,
            Duration::from_millis(200),
        )
        .await
        .expect_err("joiner of a failed pending attempt must be refused");
        let retry_after = crash_looping_retry_after(&error, "a");
        assert!(
            (29..=35).contains(&retry_after),
            "joiner must get the remaining base backoff, got {retry_after}"
        );
        assert_eq!(
            builds.load(Ordering::SeqCst),
            builds_after_attempt,
            "joiner must not build/spawn a second trial"
        );
        assert_eq!(scheduler.list_slots().len(), 0);
    }

    #[test]
    fn container_names_are_injective_for_distinct_slot_ids() {
        assert_ne!(sanitize_slot_name("a/b"), sanitize_slot_name("a-b"));
        assert_ne!(sanitize_slot_name("a/b"), sanitize_slot_name("a%2Fb"));
        assert_eq!(sanitize_slot_name("a/b"), "a%2Fb");
        assert_eq!(sanitize_slot_name("a-b"), "a-b");
        assert_eq!(sanitize_slot_name("plain-name_1.5"), "plain-name_1.5");
    }

    #[tokio::test]
    async fn thinking_only_tune_change_records_without_restart() {
        // S-27 acceptance (fake adapter): a change limited to the
        // reserved `enable_thinking` toggle is recorded on the live
        // slot without restarting it (same pid, zero extra builds;
        // the toggle is not yet consumed by engine argv).
        let (port, server) = spawn_health_server().await;
        let (factory, recorded) = recording_factory();
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), factory);
        let recipe = recipe("tuned", 10.0);
        let base = tune();
        let t0 = 1_700_000_000_000_i64;
        let first = load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &recipe,
            &base,
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("base tune load");
        assert_eq!(recorded.lock().expect("builds").len(), 1);
        assert_eq!(recorded.lock().expect("builds")[0], (32_768, Vec::new()));

        // Same tune: reuse, no build.
        let same = load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &recipe,
            &base,
            t0 + 1_000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("same tune reload");
        assert_eq!(same.pid, first.pid);
        assert_eq!(recorded.lock().expect("builds").len(), 1);

        let thinking = Tune {
            enable_thinking: true,
            ..base
        };
        let live = load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &recipe,
            &thinking,
            t0 + 2_000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("thinking-only reload");
        assert_eq!(live.pid, first.pid, "thinking-only change must not restart");
        assert_eq!(recorded.lock().expect("builds").len(), 1);
        assert!(
            scheduler
                .slots
                .iter()
                .find(|managed| managed.slot.id == "tuned")
                .is_some_and(|managed| managed.tune.enable_thinking),
            "thinking toggle is recorded on the slot without restart"
        );
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn restart_class_tune_change_respawns_with_new_argv() {
        // S-27 acceptance (fake adapter): a restart-class tune change
        // (context_length / extra_args) stops the slot and respawns
        // it with the new effective tune's argv.
        let (port, server) = spawn_health_server().await;
        let (factory, recorded) = recording_factory();
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), factory);
        let recipe = recipe("tuned", 10.0);
        let base = tune();
        let t0 = 1_700_000_000_000_i64;
        let first = load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &recipe,
            &base,
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("base tune load");
        scheduler.pin("tuned", true).expect("pin base slot");

        // Context change: restart-required, new spawn with new ctx.
        let ctx = Tune {
            context_length: 65_536,
            ..base
        };
        let restarted = load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &recipe,
            &ctx,
            t0 + 3_000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("ctx restart");
        assert_ne!(restarted.pid, first.pid, "ctx change must respawn");
        assert!(restarted.pinned, "successful replacement must preserve pin");
        {
            let builds = recorded.lock().expect("builds");
            assert_eq!(builds.len(), 2);
            assert_eq!(builds[1], (65_536, Vec::new()));
        }

        // extra_args change: restart-required, new argv recorded.
        let args = Tune {
            launch: TuneLaunch {
                extra_args: vec!["--flash-attn".to_string()],
                sentinel: false,
                runner_configuration: None,
            },
            ..ctx
        };
        let restarted_args = load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &recipe,
            &args,
            t0 + 4_000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("extra_args restart");
        assert_ne!(restarted_args.pid, restarted.pid);
        {
            let builds = recorded.lock().expect("builds");
            assert_eq!(builds.len(), 3);
            assert_eq!(builds[2], (65_536, vec!["--flash-attn".to_string()]));
        }
        assert_eq!(slot_ids(&mut scheduler), ["tuned"]);
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn restart_preflight_failure_keeps_live_slot_running() {
        // S-27 review fix: a replacement that fails budget or launch
        // validation must not stop the working slot first.
        let (port, server) = spawn_health_server().await;
        let (factory, recorded) = recording_factory();
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), factory);
        let small_recipe = recipe("tuned", 10.0);
        let base = tune();
        let t0 = 1_700_000_000_000_i64;
        let first = load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &small_recipe,
            &base,
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("base tune load");
        let changed = Tune {
            context_length: 65_536,
            ..base
        };
        // Invalid replacement: container mode without an image fails
        // build_command; the old slot must stay live and untouched.
        let err = scheduler
            .ensure_loaded(
                "tuned",
                &small_recipe,
                &changed,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Container,
                None,
                t0 + 1_000,
                Duration::from_secs(5),
                Duration::from_millis(25),
            )
            .await
            .expect_err("missing container image must fail preflight");
        assert!(matches!(err, RuntimeError::InvalidLaunch(_)), "got {err:?}");
        let live = scheduler.list_slots();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].state, SlotState::Running);
        assert_eq!(live[0].pid, first.pid, "old slot must keep running");
        assert_eq!(recorded.lock().expect("builds").len(), 1);

        // Budget refusal on the replacement also leaves the old slot.
        let huge = recipe("tuned", 35.0);
        let err = scheduler
            .ensure_loaded(
                "tuned",
                &huge,
                &changed,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                t0 + 2_000,
                Duration::from_secs(5),
                Duration::from_millis(25),
            )
            .await
            .expect_err("over-budget replacement must fail");
        assert!(
            matches!(err, RuntimeError::BudgetExceeded { .. }),
            "got {err:?}"
        );
        let live = scheduler.list_slots();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].state, SlotState::Running);
        assert_eq!(live[0].pid, first.pid);
        assert_eq!(recorded.lock().expect("builds").len(), 1);
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn restart_replacement_budget_excludes_old_slot() {
        // A valid replacement is evaluated excluding the old slot it
        // will stop: 10 GiB live + 12 GiB replacement in a 15 GiB
        // budget fits only under replacement accounting.
        let (port, server) = spawn_health_server().await;
        let (factory, recorded) = recording_factory();
        let mut scheduler = SlotScheduler::new(budget(15 * GIB), factory);
        let base = tune();
        let t0 = 1_700_000_000_000_i64;
        let first = load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &recipe("tuned", 10.0),
            &base,
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("base load");
        let bigger = recipe("tuned", 12.0);
        let changed = Tune {
            context_length: 65_536,
            ..base
        };
        let restarted = load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &bigger,
            &changed,
            t0 + 1_000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("replacement fits when old slot excluded");
        assert_ne!(restarted.pid, first.pid);
        assert_eq!(recorded.lock().expect("builds").len(), 2);
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn deferred_pending_unload_keeps_reservation_until_confirmed() {
        let gate = Arc::new(GateLatch::default());
        let (port, server) = spawn_fake_upstream(
            MODELS_OK_BODY.to_string(),
            MODELS_OK_BODY.to_string(),
            Some(Arc::clone(&gate)),
        )
        .await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let recipe = recipe("slow", 10.0);
        let tune = tune();
        let cancelled = tokio::time::timeout(
            Duration::from_millis(200),
            scheduler.ensure_loaded(
                "slow",
                &recipe,
                &tune,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                2000,
                Duration::from_secs(10),
                Duration::from_millis(25),
            ),
        )
        .await;
        assert!(cancelled.is_err(), "caller times out while startup gated");
        assert!(scheduler.load_pending("slow"));
        assert_eq!(scheduler.used_bytes(), 10 * GIB);
        assert_eq!(
            scheduler.schedule_pending_unload("slow"),
            PendingUnloadSchedule::Scheduled
        );
        assert_eq!(
            scheduler.schedule_pending_unload("slow"),
            PendingUnloadSchedule::AlreadyScheduled
        );
        assert!(
            scheduler.poll_pending_unloads().is_empty(),
            "still starting: reservation must stay owned"
        );
        assert_eq!(scheduler.used_bytes(), 10 * GIB);
        // New loads against the id are refused while cleanup is pending.
        let retry = scheduler
            .ensure_loaded(
                "slow",
                &recipe,
                &tune,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                2500,
                Duration::from_secs(1),
                Duration::from_millis(25),
            )
            .await
            .expect_err("stopping pending slot must not join");
        assert!(
            matches!(retry, RuntimeError::InvalidLaunch(_)),
            "got {retry:?}"
        );
        // Other scheduler operations stay responsive while starting.
        assert_eq!(scheduler.list_slots().len(), 1);
        gate.release();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut confirmed = false;
        while tokio::time::Instant::now() < deadline {
            if scheduler
                .poll_pending_unloads()
                .iter()
                .any(|event| matches!(event, PendingUnloadEvent::Confirmed { slot_id } if slot_id == "slow"))
            {
                confirmed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(confirmed, "deferred cleanup must confirm termination");
        assert!(!scheduler.load_pending("slow"));
        assert_eq!(scheduler.used_bytes(), 0);
        assert_eq!(scheduler.list_slots().len(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn same_tune_recipe_change_replaces_slot_instead_of_reusing() {
        let (port, server) = spawn_health_server().await;
        let (factory, recorded) = recording_factory();
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), factory);
        let base_tune = tune();
        let t0 = 1_700_000_000_000_i64;
        let first_recipe = recipe("same", 10.0);
        let first = load_recipe_result_with_tune(
            &mut scheduler,
            "same",
            &first_recipe,
            &base_tune,
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("first recipe loads");
        assert_eq!(first.recipe_id, "test/same");
        let mut second_recipe = recipe("same", 10.0);
        second_recipe.id = "test/other".to_string();
        let second = load_recipe_result_with_tune(
            &mut scheduler,
            "same",
            &second_recipe,
            &base_tune,
            t0 + 1,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("different recipe replaces the slot");
        assert_ne!(second.pid, first.pid, "slot must be replaced, not reused");
        assert_eq!(second.recipe_id, "test/other");
        assert_eq!(
            recorded.lock().expect("builds").len(),
            2,
            "replacement must build the new recipe launch"
        );
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn pending_join_with_different_tune_is_refused() {
        // S-27 review fix: joining an in-flight starter under a
        // different restart-class tune must not silently succeed.
        let gate = Arc::new(GateLatch::default());
        let (port, server) = spawn_fake_upstream(
            MODELS_OK_BODY.to_string(),
            MODELS_OK_BODY.to_string(),
            Some(Arc::clone(&gate)),
        )
        .await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let recipe = recipe("slow", 10.0);
        let tune_a = tune();
        let tune_b = Tune {
            context_length: 65_536,
            ..tune()
        };
        let cancelled = tokio::time::timeout(
            Duration::from_millis(200),
            scheduler.ensure_loaded(
                "slow",
                &recipe,
                &tune_a,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                2000,
                Duration::from_secs(10),
                Duration::from_millis(25),
            ),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "caller must time out during gated readiness"
        );
        let err = scheduler
            .ensure_loaded(
                "slow",
                &recipe,
                &tune_b,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                3000,
                Duration::from_secs(1),
                Duration::from_millis(25),
            )
            .await
            .expect_err("different-tune pending join must be refused");
        assert!(matches!(err, RuntimeError::InvalidLaunch(_)), "got {err:?}");
        gate.release();
        let slot = scheduler
            .ensure_loaded(
                "slow",
                &recipe,
                &tune_a,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                4000,
                Duration::from_secs(5),
                Duration::from_millis(25),
            )
            .await
            .expect("same-tune join succeeds");
        assert_eq!(slot.state, SlotState::Running);
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn replacement_victim_eviction_failure_keeps_live_slot_running() {
        // S-27 review fix: victim eviction runs before the old slot is
        // stopped, so a victim TerminationUnconfirmed leaves the old
        // process running.
        let (port, server) = spawn_health_server().await;
        let (factory, _recorded) = recording_factory();
        let mut scheduler = SlotScheduler::new(budget(20 * GIB), factory);
        let base = tune();
        let t0 = 1_700_000_000_000_i64;
        let first = load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &recipe("tuned", 10.0),
            &base,
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("old slot load");
        load_recipe_result_with_tune(
            &mut scheduler,
            "victim",
            &recipe("victim", 10.0),
            &base,
            t0 + 1,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("victim load");
        let victim_index = scheduler
            .slots
            .iter()
            .position(|managed| managed.slot.id == "victim")
            .expect("victim listed");
        // Keep the real control sender alive (so the victim child
        // stays running) but give stop_managed a closed channel so
        // victim eviction fails deterministically. Marking the
        // victim `Failed` keeps prune_dead from treating the closed
        // channel as a dead slot while it stays an eviction candidate.
        let kept_control = scheduler.slots[victim_index]
            .control
            .take()
            .expect("victim control channel");
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        drop(closed_rx);
        scheduler.slots[victim_index].control = Some(closed_tx);
        scheduler.slots[victim_index].slot.state = SlotState::Failed;

        let changed = Tune {
            context_length: 65_536,
            ..base
        };
        let err = scheduler
            .ensure_loaded(
                "tuned",
                &recipe("tuned", 15.0),
                &changed,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                t0 + 2,
                Duration::from_secs(5),
                Duration::from_millis(25),
            )
            .await
            .expect_err("victim eviction failure must fail the replacement");
        assert!(
            matches!(err, RuntimeError::TerminationUnconfirmed { .. }),
            "got {err:?}"
        );
        let live = scheduler.list_slots();
        let old = live
            .iter()
            .find(|slot| slot.id == "tuned")
            .expect("old slot must remain live");
        assert_eq!(old.state, SlotState::Running);
        assert_eq!(old.pid, first.pid, "old slot pid must be unchanged");
        assert!(
            live.iter().any(|slot| slot.id == "victim"),
            "victim record retained for retry"
        );
        scheduler.slots[victim_index].control = Some(kept_control);
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn replacement_start_failure_rolls_back_and_reuses_working_slot() {
        // S-27 review fix: a replacement that passes preflight but
        // fails startup (spawn/health) must restore the previous
        // working configuration; a repeat request for the same
        // failing tune reuses the restored slot instead of retrying.
        let (port, server) = spawn_health_server().await;
        let (factory, recorded) = flaky_recording_factory(65_536);
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), factory);
        let recipe = recipe("tuned", 10.0);
        let base = tune();
        let t0 = 1_700_000_000_000_i64;
        load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &recipe,
            &base,
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("base load");
        scheduler.pin("tuned", true).expect("pin base slot");
        let bad = Tune {
            context_length: 65_536,
            ..base
        };
        let error = scheduler
            .ensure_loaded(
                "tuned",
                &recipe,
                &bad,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                t0 + 1_000,
                Duration::from_secs(2),
                Duration::from_millis(25),
            )
            .await
            .expect_err("failing replacement must surface an error");
        assert_ne!(error.to_string(), "");

        // Rollback respawns the previous working configuration and
        // reaches Running.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let rolled_back = loop {
            if let Some(slot) = scheduler
                .list_slots()
                .into_iter()
                .find(|slot| slot.id == "tuned" && slot.state == SlotState::Running)
            {
                break slot;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "rollback did not reach Running"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        assert_eq!(rolled_back.recipe_id, "test/tuned");
        assert!(rolled_back.pinned, "rollback must preserve the slot pin");
        {
            let builds = recorded.lock().expect("builds");
            // Recorded adapter builds: base + rollback (the failing
            // replacement returns its bad command before recording).
            assert_eq!(
                builds.len(),
                2,
                "expected base + rollback builds: {builds:?}"
            );
            assert_eq!(builds[0].0, 32_768);
            assert_eq!(
                builds[1].0, 32_768,
                "rollback must relaunch the previous context"
            );
        }

        // Repeat request for the same failing tune is served by the
        // restored slot with zero new builds.
        let before = recorded.lock().expect("builds").len();
        let reused_slot = load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &recipe,
            &bad,
            t0 + 2_000,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("repeat failing tune reuses working slot");
        assert_eq!(reused_slot.state, SlotState::Running);
        assert_eq!(
            recorded.lock().expect("builds").len(),
            before,
            "failing tune must not be reapplied"
        );
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn replacement_pending_reserves_rollback_capacity() {
        // S-27 review fix: while a replacement is pending, reserve
        // max(replacement, rollback) so an intervening load cannot
        // consume the capacity a rollback would need.
        let (base_port, base_server) = spawn_health_server().await;
        let (new_port, gate, new_server) = spawn_gated_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let base_tune = tune();
        let t0 = 1_700_000_000_000_i64;
        load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &recipe("tuned", 20.0),
            &base_tune,
            t0,
            base_port,
            Duration::from_secs(5),
        )
        .await
        .expect("base 20 GiB load");
        let changed = Tune {
            context_length: 65_536,
            ..base_tune.clone()
        };
        // Replacement estimate 10 GiB, rollback 20 GiB: 10 GiB of the
        // released capacity stays reserved until startup settles.
        let started = scheduler
            .begin_load(
                "tuned",
                &recipe("tuned", 10.0),
                &changed,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                new_port,
                ExecutionMode::Native,
                None,
                t0 + 1_000,
                Duration::from_secs(5),
                Duration::from_millis(25),
                DEFAULT_SLOT_PRIORITY,
            )
            .await
            .expect("replacement begin");
        assert!(matches!(started, BeginLoad::Pending));
        // 15 GiB cannot fit alongside the reserved 20 GiB.
        let error = load_recipe_result_with_tune(
            &mut scheduler,
            "b",
            &recipe("b", 15.0),
            &base_tune,
            t0 + 2_000,
            base_port,
            Duration::from_secs(5),
        )
        .await
        .expect_err("intervening load must not consume rollback reserve");
        assert!(
            matches!(error, RuntimeError::BudgetExceeded { .. }),
            "got {error:?}"
        );
        gate.release();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if scheduler
                .list_slots()
                .iter()
                .any(|slot| slot.id == "tuned" && slot.state == SlotState::Running)
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "replacement did not reach Running"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        // Surplus released after success: 10 (tuned) + 15 (b) = 25 fits.
        load_recipe_result_with_tune(
            &mut scheduler,
            "b",
            &recipe("b", 15.0),
            &base_tune,
            t0 + 3_000,
            base_port,
            Duration::from_secs(5),
        )
        .await
        .expect("load after replacement settles");
        unload_all(&mut scheduler).await;
        base_server.abort();
        new_server.abort();
    }

    #[tokio::test]
    async fn replacement_budget_refusal_reports_raw_new_recipe_need() {
        // S-27 review fix: BudgetExceeded.needed_bytes stays the raw
        // new Recipe estimate even when admission used a larger
        // rollback reservation floor.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let base = tune();
        let t0 = 1_700_000_000_000_i64;
        load_recipe_result_with_tune(
            &mut scheduler,
            "c",
            &recipe("c", 10.0),
            &base,
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("pinned c load");
        scheduler.pin("c", true).expect("pin c");
        load_recipe_result_with_tune(
            &mut scheduler,
            "tuned",
            &recipe("tuned", 20.0),
            &base,
            t0 + 1,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("tuned 20 GiB load");
        scheduler.set_headroom_bytes(5 * GIB);
        let changed = Tune {
            context_length: 65_536,
            ..base
        };
        let error = scheduler
            .ensure_loaded(
                "tuned",
                &recipe("tuned", 10.0),
                &changed,
                PathBuf::from("/models/model.gguf"),
                "127.0.0.1".to_string(),
                port,
                ExecutionMode::Native,
                None,
                t0 + 2,
                Duration::from_secs(5),
                Duration::from_millis(25),
            )
            .await
            .expect_err("rollback reservation plus headroom must refuse");
        let RuntimeError::BudgetExceeded { needed_bytes, .. } = &error else {
            panic!("expected BudgetExceeded, got {error:?}");
        };
        assert_eq!(
            *needed_bytes,
            10 * GIB,
            "needed_bytes must stay the raw 10 GiB replacement estimate"
        );
        assert!(
            scheduler
                .list_slots()
                .iter()
                .any(|slot| slot.id == "tuned" && slot.state == SlotState::Running),
            "old slot must remain running after budget refusal"
        );
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn failed_load_after_eviction_restores_lru_victims() {
        // MB-06 transactional hot-load regression: a new load that
        // evicts LRU victims and then fails must restore those victims
        // instead of leaving them evicted (MBufo HandleLoad defect).
        let (port, server) = spawn_health_server().await;
        let (factory, builds) = flaky_recording_factory(8192);
        let mut scheduler = SlotScheduler::new(budget(25 * GIB), factory);
        let t0 = 1_700_000_000_000_i64;
        load_recipe_result_with_tune(
            &mut scheduler,
            "a",
            &recipe("a", 10.0),
            &tune(),
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("victim a");
        load_recipe_result_with_tune(
            &mut scheduler,
            "b",
            &recipe("b", 10.0),
            &tune(),
            t0 + 1,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("victim b");
        scheduler.touch("a", t0 + 2);
        assert_eq!(scheduler.used_bytes(), 20 * GIB);

        let mut failing_tune = tune();
        failing_tune.context_length = 8192;
        let error = load_recipe_result_with_tune(
            &mut scheduler,
            "c",
            &recipe("c", 10.0),
            &failing_tune,
            t0 + 3,
            port,
            Duration::from_secs(2),
        )
        .await
        .expect_err("spawn failure must surface");
        assert!(matches!(error, RuntimeError::Io(_)), "{error:?}");

        // The LRU victim `b` was evicted to admit `c`; after `c` failed,
        // `b` must be respawned and become dispatch-ready again.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            scheduler.reconcile_pending();
            let slots = scheduler.list_slots();
            let b_running = slots
                .iter()
                .any(|slot| slot.id == "b" && slot.state == SlotState::Running);
            let c_gone = !slots.iter().any(|slot| slot.id == "c");
            if b_running && c_gone {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "victim b was not restored after failed load: {slots:?} builds={:?}",
                builds.lock().expect("builds")
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let ids = slot_ids(&mut scheduler);
        assert!(
            ids.contains(&"a".to_string()),
            "untouched victim a stays: {ids:?}"
        );
        assert!(
            ids.contains(&"b".to_string()),
            "evicted victim b restored: {ids:?}"
        );
        assert!(
            builds
                .lock()
                .expect("builds")
                .iter()
                .any(|(context_length, _)| *context_length == 32_768),
            "restored victim built with its previous tune"
        );
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn pending_unload_restores_evicted_lru_victims() {
        // MB-06 transactional hot-load regression: cancelling a
        // pending load through the deferred unload path must restore
        // the LRU victims it evicted, not drop them with the record.
        let (port, server) = spawn_health_server().await;
        let (gated_port, gate, gated_server) = spawn_gated_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(25 * GIB), fake_factory());
        let t0 = 1_700_000_000_000_i64;
        load_recipe_result_with_tune(
            &mut scheduler,
            "a",
            &recipe("a", 10.0),
            &tune(),
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("victim a");
        load_recipe_result_with_tune(
            &mut scheduler,
            "b",
            &recipe("b", 10.0),
            &tune(),
            t0 + 1,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("victim b");
        scheduler.touch("a", t0 + 2);
        assert_eq!(scheduler.used_bytes(), 20 * GIB);

        let cancelled = tokio::time::timeout(
            Duration::from_millis(150),
            load_recipe_result_with_tune(
                &mut scheduler,
                "c",
                &recipe("c", 10.0),
                &tune(),
                t0 + 3,
                gated_port,
                Duration::from_secs(10),
            ),
        )
        .await;
        assert!(cancelled.is_err(), "c must stay pending behind the gate");
        assert!(scheduler.load_pending("c"));
        let live = scheduler.list_slots();
        assert!(
            live.iter().any(|slot| slot.id == "c"),
            "pending c reserved: {live:?}"
        );
        assert!(
            !live.iter().any(|slot| slot.id == "b"),
            "victim b was evicted for pending c: {live:?}"
        );
        assert_eq!(
            scheduler.schedule_pending_unload("c"),
            PendingUnloadSchedule::Scheduled
        );
        gate.release();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut confirmed = false;
        while Instant::now() < deadline {
            if scheduler
                .poll_pending_unloads()
                .iter()
                .any(|event| matches!(event, PendingUnloadEvent::Confirmed { slot_id } if slot_id == "c"))
            {
                confirmed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(confirmed, "deferred pending unload must confirm");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let slots = scheduler.list_slots();
            let b_running = slots
                .iter()
                .any(|slot| slot.id == "b" && slot.state == SlotState::Running);
            let c_gone = !slots.iter().any(|slot| slot.id == "c");
            if b_running && c_gone {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "victim b was not restored after pending unload: {slots:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let ids = slot_ids(&mut scheduler);
        assert!(ids.contains(&"a".to_string()), "a stays: {ids:?}");
        assert!(ids.contains(&"b".to_string()), "b restored: {ids:?}");
        assert!(!ids.contains(&"c".to_string()), "c removed: {ids:?}");
        assert_eq!(scheduler.used_bytes(), 20 * GIB);
        unload_all(&mut scheduler).await;
        server.abort();
        gated_server.abort();
    }

    #[tokio::test]
    async fn deferred_evicted_victim_restored_when_capacity_frees() {
        // A retained-child failure can leave an evicted victim queued
        // because the retained failed reservation still holds memory.
        // Once that reservation is removed, the deferred victim must
        // be restored rather than leaked in the queue.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(25 * GIB), fake_factory());
        let t0 = 1_700_000_000_000_i64;
        load_recipe_result_with_tune(
            &mut scheduler,
            "a",
            &recipe("a", 10.0),
            &tune(),
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("a");
        load_recipe_result_with_tune(
            &mut scheduler,
            "b",
            &recipe("b", 10.0),
            &tune(),
            t0 + 1,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("b");
        let b_index = scheduler
            .slots
            .iter()
            .position(|managed| managed.slot.id == "b")
            .expect("b loaded");
        let b_spec = scheduler.victim_launch_spec(b_index);
        assert!(scheduler.unload("b").await.expect("unload b"));
        scheduler.deferred_evicted_victims.push(b_spec);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let slots = scheduler.list_slots();
            let b_running = slots
                .iter()
                .any(|slot| slot.id == "b" && slot.state == SlotState::Running);
            if b_running {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "deferred victim b never restored: {slots:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(scheduler.deferred_evicted_victims.len(), 0);
        let ids = slot_ids(&mut scheduler);
        assert!(ids.contains(&"a".to_string()), "a stays: {ids:?}");
        assert!(ids.contains(&"b".to_string()), "b restored: {ids:?}");
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn victim_restore_respects_capacity_and_reclaimed_ids() {
        // Review findings: restoration must not overcommit the budget
        // when another load consumed the freed capacity, and must not
        // append a duplicate record when a newer load owns the id.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let t0 = 1_700_000_000_000_i64;
        load_recipe_result_with_tune(
            &mut scheduler,
            "a",
            &recipe("a", 20.0),
            &tune(),
            t0,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("a");
        let a_index = scheduler
            .slots
            .iter()
            .position(|managed| managed.slot.id == "a")
            .expect("a loaded");
        let a_spec = scheduler.victim_launch_spec(a_index);
        assert!(scheduler.unload("a").await.expect("unload a"));
        load_recipe_result_with_tune(
            &mut scheduler,
            "c",
            &recipe("c", 15.0),
            &tune(),
            t0 + 1,
            port,
            Duration::from_secs(5),
        )
        .await
        .expect("c");
        // 15 + 20 > 30: a must stay deferred, not overcommit.
        scheduler.restore_evicted_victims(vec![a_spec.clone()]);
        let slots = scheduler.list_slots();
        assert!(!slots.iter().any(|slot| slot.id == "a"), "{slots:?}");
        assert_eq!(scheduler.deferred_evicted_victims.len(), 1);
        assert_eq!(scheduler.used_bytes(), 15 * GIB);
        // Freeing c lets the deferred victim restore.
        assert!(scheduler.unload("c").await.expect("unload c"));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let slots = scheduler.list_slots();
            if slots
                .iter()
                .any(|slot| slot.id == "a" && slot.state == SlotState::Running)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "deferred victim never restored: {slots:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(scheduler.deferred_evicted_victims.len(), 0);
        assert_eq!(scheduler.used_bytes(), 20 * GIB);
        // Re-restoring a while its id is live must be skipped.
        let a_live_index = scheduler
            .slots
            .iter()
            .position(|managed| managed.slot.id == "a")
            .expect("a live");
        let live_spec = scheduler.victim_launch_spec(a_live_index);
        scheduler.restore_evicted_victims(vec![live_spec]);
        let a_count = scheduler
            .slots
            .iter()
            .filter(|managed| managed.slot.id == "a")
            .count();
        assert_eq!(a_count, 1, "duplicate slot id must not be registered");
        assert_eq!(scheduler.deferred_evicted_victims.len(), 0);
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn shutdown_suppresses_victim_restoration() {
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let t0 = 1_700_000_000_000_i64;
        load_ok(&mut scheduler, "a", 10.0, t0, port).await;
        load_ok(&mut scheduler, "b", 10.0, t0 + 1, port).await;
        let a_index = scheduler
            .slots
            .iter()
            .position(|managed| managed.slot.id == "a")
            .expect("a loaded");
        let a_spec = scheduler.victim_launch_spec(a_index);
        assert!(scheduler.unload("a").await.expect("unload a"));
        scheduler.deferred_evicted_victims.push(a_spec);
        scheduler.begin_shutdown();
        assert!(scheduler.unload("b").await.expect("unload b"));
        let slots = scheduler.list_slots();
        assert!(
            slots.is_empty(),
            "no victim may start after shutdown: {slots:?}"
        );
        assert_eq!(scheduler.deferred_evicted_victims.len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn eviction_plan_orders_by_priority_then_lru() {
        // S-31: lower priority tier evicts first regardless of
        // recency; equal tiers fall back to LRU then slot id.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        load_ok(&mut scheduler, "b", 10.0, 2000, port).await;
        load_ok(&mut scheduler, "c", 10.0, 3000, port).await;
        for managed in &mut scheduler.slots {
            managed.priority = match managed.slot.id.as_str() {
                "b" => 10,
                "c" => 200,
                _ => DEFAULT_SLOT_PRIORITY,
            };
        }
        let plan = scheduler.plan_load(&recipe("d", 35.0)).expect("plan for d");
        assert!(!plan.fits);
        let order: Vec<&str> = plan
            .evictable_lru
            .iter()
            .map(|candidate| candidate.slot_id.as_str())
            .collect();
        assert_eq!(order, ["b", "a", "c"]);
        assert_eq!(plan.evictable_lru[0].priority, 10);
        assert_eq!(plan.evictable_lru[2].priority, 200);
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn idle_ttl_watchdog_evicts_expired_unpinned_only() {
        // S-31: past-TTL unpinned+unused slots evict on tick;
        // pinned, in-use, and fresh slots survive.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(50 * GIB), fake_factory())
            .with_idle_ttl(Duration::from_secs(60));
        load_ok(&mut scheduler, "old", 10.0, 1_000, port).await;
        load_ok(&mut scheduler, "pinned", 10.0, 1_000, port).await;
        load_ok(&mut scheduler, "busy", 10.0, 1_000, port).await;
        load_ok(&mut scheduler, "fresh", 10.0, 100_000, port).await;
        scheduler.pin("pinned", true).expect("pin");
        assert!(scheduler.mark_in_use("busy"), "busy slot marked in use");

        scheduler.watchdog_tick(100_000).await;

        let ids = slot_ids(&mut scheduler);
        assert!(
            !ids.iter().any(|id| id == "old"),
            "expired slot evicted: {ids:?}"
        );
        assert!(
            ids.iter().any(|id| id == "pinned"),
            "pinned survives: {ids:?}"
        );
        assert!(
            ids.iter().any(|id| id == "busy"),
            "in-use survives: {ids:?}"
        );
        assert!(
            ids.iter().any(|id| id == "fresh"),
            "fresh survives: {ids:?}"
        );
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn request_outcome_counters_stamp_slot_view() {
        // S-37: completed requests increment served/failed and
        // stamp last TTFT on the live slot view; unknown slots
        // report false.
        let (port, server) = spawn_health_server().await;
        let mut scheduler = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut scheduler, "a", 10.0, 1000, port).await;
        assert!(scheduler.record_request_outcome("a", true, Some(12.5)));
        assert!(scheduler.record_request_outcome("a", true, None));
        assert!(scheduler.record_request_outcome("a", false, None));
        assert!(!scheduler.record_request_outcome("ghost", true, None));
        let slots = scheduler.list_slots();
        let slot = slots.iter().find(|s| s.id == "a").expect("slot a");
        assert_eq!(slot.requests_served, 2);
        assert_eq!(slot.requests_failed, 1);
        assert_eq!(slot.last_ttft_ms, Some(12.5));
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[tokio::test]
    async fn assess_unknown_without_probe_and_parity_with_none_probe() {
        // S-32: no live counters => Unknown (never Fits), and a
        // probe returning None is behaviour-identical to no
        // probe for admission planning.
        let plain = SlotScheduler::new(budget(30 * GIB), fake_factory());
        let probed_none =
            SlotScheduler::new(budget(30 * GIB), fake_factory()).with_live_probe(Arc::new(|| None));
        for scheduler in [&plain, &probed_none] {
            let assessment = scheduler.assess_recipe(&recipe("d", 10.0));
            assert_eq!(assessment.verdict, FitVerdict::Unknown);
            assert_eq!(assessment.free_bytes, None);
        }
        assert_eq!(
            plain.plan_load(&recipe("d", 10.0)).expect("plain plan"),
            probed_none
                .plan_load(&recipe("d", 10.0))
                .expect("probed plan")
        );
    }

    #[test]
    fn memory_status_accessors_expose_budget_and_live_footprint() {
        let probe: LiveProbe = Arc::new(|| {
            Some(LiveFootprint {
                used_bytes: 12 * GIB,
                total_bytes: 96 * GIB,
            })
        });
        let scheduler = SlotScheduler::with_host_memory(
            MemoryBudget {
                max_bytes: 100 * GIB,
                reserve_bytes: 10 * GIB,
            },
            fake_factory(),
            Some(96 * GIB),
            Some(96),
        )
        .with_live_probe(probe);
        assert_eq!(scheduler.budget().max_bytes, 100 * GIB);
        assert_eq!(scheduler.budget().reserve_bytes, 10 * GIB);
        assert_eq!(scheduler.live_pool_bytes(), Some(96 * GIB));
        assert_eq!(scheduler.allocatable(), 90 * GIB);
        assert_eq!(scheduler.host_ram_gib(), Some(96));
        assert_eq!(scheduler.headroom_bytes(), 0);
        let footprint = scheduler.current_footprint().expect("live footprint");
        assert_eq!(footprint.used_bytes, 12 * GIB);
        assert_eq!(footprint.total_bytes, 96 * GIB);
    }

    #[test]
    fn assess_fits_tight_exceeds_boundaries() {
        // S-32 tight boundary: remaining == 10% of allocatable
        // is Fits; just under is Tight; beyond free is Exceeds.
        let probe: LiveProbe = Arc::new(|| {
            Some(LiveFootprint {
                used_bytes: 0,
                total_bytes: 100 * GIB,
            })
        });
        let scheduler =
            SlotScheduler::new(budget(100 * GIB), fake_factory()).with_live_probe(probe);
        assert_eq!(
            scheduler.assess_recipe(&recipe("fits", 80.0)).verdict,
            FitVerdict::Fits
        );
        assert_eq!(
            scheduler.assess_recipe(&recipe("edge", 90.0)).verdict,
            FitVerdict::Fits,
            "remaining == 10% threshold is still Fits"
        );
        assert_eq!(
            scheduler.assess_recipe(&recipe("tight", 95.0)).verdict,
            FitVerdict::Tight
        );
        let exceeds = scheduler.assess_recipe(&recipe("big", 101.0));
        assert_eq!(exceeds.verdict, FitVerdict::Exceeds);
        assert_eq!(exceeds.free_bytes, Some(100 * GIB));
    }

    #[tokio::test]
    async fn live_pressure_tightens_admission_plan() {
        // S-32 pressure fixture: live used (25 GiB) beyond slot
        // estimates (10 GiB) counts as protected, flipping a
        // 20 GiB load from fits to shortfall.
        let (port, server) = spawn_health_server().await;
        let mut plain = SlotScheduler::new(budget(30 * GIB), fake_factory());
        load_ok(&mut plain, "a", 10.0, 1000, port).await;
        assert!(
            plain
                .plan_load(&recipe("d", 20.0))
                .expect("plain plan")
                .fits,
            "estimate-only plan fits by evicting a"
        );

        let live = Arc::new(std::sync::Mutex::new(None::<LiveFootprint>));
        let probe_live = Arc::clone(&live);
        let mut probed = SlotScheduler::new(budget(30 * GIB), fake_factory())
            .with_live_probe(Arc::new(move || *probe_live.lock().expect("live lock")));
        load_ok(&mut probed, "a", 10.0, 1000, port).await;
        *live.lock().expect("live lock") = Some(LiveFootprint {
            used_bytes: 25 * GIB,
            total_bytes: 30 * GIB,
        });
        let pressured = probed.plan_load(&recipe("d", 20.0)).expect("probed plan");
        assert!(!pressured.fits, "live pressure must refuse the 20 GiB load");
        assert_eq!(
            probed.assess_recipe(&recipe("d", 20.0)).verdict,
            FitVerdict::Exceeds
        );
        unload_all(&mut plain).await;
        unload_all(&mut probed).await;
        server.abort();
    }

    #[tokio::test]
    async fn live_pressure_admission_evicts_planned_victim() {
        // T02-01 (#233): under live memory pressure (live used above
        // the sum of slot estimates), plan_load names the LRU victim
        // using live-adjusted usage; ensure_loaded must evict that
        // same victim instead of skipping it via estimate-only usage
        // and overcommitting the live-tightened ceiling.
        let (port, server) = spawn_health_server().await;
        let live = Arc::new(std::sync::Mutex::new(LiveFootprint {
            used_bytes: 0,
            total_bytes: 64 * GIB,
        }));
        let probe = Arc::clone(&live);
        let mut scheduler = SlotScheduler::new(budget(64 * GIB), fake_factory())
            .with_live_probe(Arc::new(move || Some(*probe.lock().expect("live"))));
        load_ok(&mut scheduler, "a", 8.0, 1000, port).await;
        *live.lock().expect("live") = LiveFootprint {
            used_bytes: 50 * GIB,
            total_bytes: 64 * GIB,
        };
        let plan = scheduler.plan_load(&recipe("b", 20.0)).expect("plan b");
        assert!(plan.fits, "fixture plan should fit after evicting a");
        assert_eq!(candidate_ids(&plan), ["a"], "plan names a as victim");
        load_ok(&mut scheduler, "b", 20.0, 2000, port).await;
        let ids = slot_ids(&mut scheduler);
        unload_all(&mut scheduler).await;
        server.abort();
        assert_eq!(ids, ["b"], "planned eviction skipped; left {ids:?}");
    }

    #[tokio::test]
    async fn live_total_ceiling_evicts_planned_victim() {
        // T02-01 (#233): when the live pool total is below the
        // configured Memory Budget, the eviction loop must stop
        // against the live-capped ceiling too, not the configured
        // allocatable bytes.
        let (port, server) = spawn_health_server().await;
        let live = Arc::new(std::sync::Mutex::new(LiveFootprint {
            used_bytes: 0,
            total_bytes: 32 * GIB,
        }));
        let probe = Arc::clone(&live);
        let mut scheduler = SlotScheduler::new(budget(64 * GIB), fake_factory())
            .with_live_probe(Arc::new(move || Some(*probe.lock().expect("live"))));
        load_ok(&mut scheduler, "a", 8.0, 1000, port).await;
        *live.lock().expect("live") = LiveFootprint {
            used_bytes: 20 * GIB,
            total_bytes: 32 * GIB,
        };
        let plan = scheduler.plan_load(&recipe("b", 20.0)).expect("plan b");
        assert!(plan.fits, "fixture plan should fit after evicting a");
        assert_eq!(candidate_ids(&plan), ["a"], "plan names a as victim");
        load_ok(&mut scheduler, "b", 20.0, 2000, port).await;
        let ids = slot_ids(&mut scheduler);
        unload_all(&mut scheduler).await;
        server.abort();
        assert_eq!(ids, ["b"], "live-capped eviction skipped; left {ids:?}");
    }

    #[tokio::test]
    async fn deferred_victim_restore_respects_live_pressure() {
        // T02-01 (#233): deferred victims must not be restored over
        // a live-tightened ceiling that slot estimates alone miss.
        let (port, server) = spawn_health_server().await;
        let live = Arc::new(std::sync::Mutex::new(LiveFootprint {
            used_bytes: 0,
            total_bytes: 64 * GIB,
        }));
        let probe = Arc::clone(&live);
        let mut scheduler = SlotScheduler::new(budget(64 * GIB), fake_factory())
            .with_live_probe(Arc::new(move || Some(*probe.lock().expect("live"))));
        load_ok(&mut scheduler, "big", 20.0, 1000, port).await;
        let index = scheduler
            .slots
            .iter()
            .position(|managed| managed.slot.id == "big")
            .expect("big loaded");
        let big_spec = scheduler.victim_launch_spec(index);
        assert!(scheduler.unload("big").await.expect("unload big"));
        // 50 GiB unattributed live pressure leaves only 14 GiB free:
        // the 20 GiB victim must stay deferred instead of restoring.
        *live.lock().expect("live") = LiveFootprint {
            used_bytes: 50 * GIB,
            total_bytes: 64 * GIB,
        };
        scheduler.restore_evicted_victims(vec![big_spec]);
        let slots = scheduler.list_slots();
        assert!(
            !slots.iter().any(|slot| slot.id == "big"),
            "live pressure must keep victim deferred: {slots:?}"
        );
        assert_eq!(scheduler.deferred_evicted_victims.len(), 1);
        // Pressure easing to 40 GiB (24 GiB free) admits the restore.
        *live.lock().expect("live") = LiveFootprint {
            used_bytes: 40 * GIB,
            total_bytes: 64 * GIB,
        };
        scheduler.try_restore_deferred_victims();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let slots = scheduler.list_slots();
            if slots
                .iter()
                .any(|slot| slot.id == "big" && slot.state == SlotState::Running)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "deferred victim never restored: {slots:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(scheduler.deferred_evicted_victims.len(), 0);
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[test]
    fn host_guard_refuses_loads_below_reserve_or_fragmented_blocks() {
        // 3 GiB usable free is below the default 4 GiB reserve.
        let below_floor = SlotScheduler::new(budget(32 * GIB), fake_factory())
            .with_host_guard(Some(HostGuardSnapshot::new(Some(3 * GIB), Some(8 * GIB))));
        let error = below_floor
            .plan_load(&recipe("small", 1.0))
            .expect_err("below floor must refuse");
        match error {
            RuntimeError::HostMemoryGuard {
                recipe_id,
                needed_bytes,
                gpu_usable_free_bytes,
                reserve_bytes,
                ..
            } => {
                assert_eq!(recipe_id, "test/small");
                assert_eq!(needed_bytes, GIB);
                assert_eq!(gpu_usable_free_bytes, Some(3 * GIB));
                assert_eq!(reserve_bytes, 4 * GIB);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        let assessment = below_floor.assess_recipe(&recipe("small", 1.0));
        assert_eq!(assessment.verdict, FitVerdict::Exceeds);
        assert!(
            assessment.reason.contains("host memory guard"),
            "{}",
            assessment.reason
        );

        // 6 GiB free covers the reserve but not a 3 GiB load.
        let tight = SlotScheduler::new(budget(32 * GIB), fake_factory())
            .with_host_guard(Some(HostGuardSnapshot::new(Some(6 * GIB), Some(8 * GIB))));
        assert!(matches!(
            tight.plan_load(&recipe("too-big", 3.0)),
            Err(RuntimeError::HostMemoryGuard { .. })
        ));
        assert!(
            tight
                .plan_load(&recipe("fits", 2.0))
                .expect("2 GiB fits")
                .fits
        );

        // Fragmentation refuses even with ample free pages.
        let fragmented =
            SlotScheduler::new(budget(32 * GIB), fake_factory()).with_host_guard(Some(
                HostGuardSnapshot::new(Some(32 * GIB), Some(256 * 1024 * 1024)),
            ));
        let error = fragmented
            .plan_load(&recipe("small", 1.0))
            .expect_err("low order-9 blocks must refuse");
        assert!(error.to_string().contains("order-9"), "{error}");
        assert_eq!(
            fragmented.host_guard_status().expect("status").ok,
            Some(false)
        );
    }

    #[test]
    fn host_guard_unknown_counters_and_custom_policy_follow_config() {
        let unknown = SlotScheduler::new(budget(32 * GIB), fake_factory())
            .with_host_guard(Some(HostGuardSnapshot::new(None, None)));
        assert!(
            unknown
                .plan_load(&recipe("small", 1.0))
                .expect("unknown guard does not refuse")
                .fits
        );
        assert_eq!(unknown.host_guard_status().expect("status").ok, None);

        // Custom 2 GiB reserve lets a 3 GiB free host admit a 1 GiB load.
        let custom = SlotScheduler::new(budget(32 * GIB), fake_factory())
            .with_host_guard(Some(HostGuardSnapshot::new(Some(3 * GIB), Some(8 * GIB))))
            .with_host_guard_policy(HostGuardPolicy::new(2 * GIB, 512 * 1024 * 1024));
        assert_eq!(custom.host_guard_policy().reserve_bytes, 2 * GIB);
        assert!(custom.plan_load(&recipe("small", 1.0)).expect("fits").fits);
        assert_eq!(custom.host_guard_status().expect("status").ok, Some(true));

        // No snapshot keeps PB-02 behaviour untouched.
        let none = SlotScheduler::new(budget(32 * GIB), fake_factory());
        assert!(none.host_guard_snapshot().is_none());
        assert!(none.plan_load(&recipe("small", 1.0)).expect("fits").fits);
    }

    #[test]
    fn fit_assessment_exposes_demand_bytes_for_context_assumption() {
        let mut with_context = recipe("ctx", 4.0);
        with_context.memory.context_assumption = Some(65_536);
        let scheduler = SlotScheduler::new(budget(32 * GIB), fake_factory());
        let assessment = scheduler.assess_recipe(&with_context);
        let expected_rate = strixd_core::effective_kv_mib_per_1k(&with_context.memory, 0);
        assert_eq!(expected_rate, strixd_core::KV_MIB_PER_1K_TOKENS);
        let expected_demand = strixd_core::kv_bytes_for(65_536, expected_rate);
        assert_eq!(assessment.demand_bytes, Some(expected_demand));
        assert!(expected_demand < assessment.need_bytes);
        assert_eq!(
            assessment.kv_mib_per_1k_tokens,
            strixd_core::KV_MIB_PER_1K_TOKENS
        );

        // MB-03 per-recipe KV rate feeds MB-08 demand bytes.
        let mut rated = recipe("rated", 4.0);
        rated.memory.context_assumption = Some(65_536);
        rated.memory.kv_mib_per_1k_tokens = Some(4);
        let rated_assessment = scheduler.assess_recipe(&rated);
        assert_eq!(rated_assessment.kv_mib_per_1k_tokens, 4);
        assert_eq!(
            rated_assessment.demand_bytes,
            Some(strixd_core::kv_bytes_for(65_536, 4))
        );
        assert_eq!(rated_assessment.context_assumption, Some(65_536));

        let plain = scheduler.assess_recipe(&recipe("plain", 4.0));
        assert_eq!(plain.demand_bytes, None);
    }

    #[test]
    fn host_guard_probe_is_re_evaluated_after_host_memory_recovers() {
        let live = Arc::new(std::sync::Mutex::new(HostGuardSnapshot::new(
            Some(3 * GIB),
            Some(8 * GIB),
        )));
        let probe_live = Arc::clone(&live);
        // Static boot snapshot is ample, while the live probe starts
        // below the reserve: the live reading must win.
        let scheduler = SlotScheduler::new(budget(32 * GIB), fake_factory())
            .with_host_guard(Some(HostGuardSnapshot::new(Some(32 * GIB), Some(8 * GIB))))
            .with_host_guard_probe(Some(Arc::new(move || {
                *probe_live.lock().expect("guard probe lock")
            })));
        let refused = scheduler
            .plan_load(&recipe("small", 1.0))
            .expect_err("below reserve must refuse on live probe");
        assert!(matches!(refused, RuntimeError::HostMemoryGuard { .. }));
        assert_eq!(
            scheduler.host_guard_status().expect("status").ok,
            Some(false)
        );

        // Host memory recovers without restarting the scheduler.
        *live.lock().expect("guard probe lock") =
            HostGuardSnapshot::new(Some(8 * GIB), Some(8 * GIB));
        assert!(
            scheduler
                .plan_load(&recipe("small", 1.0))
                .expect("recovered host admits")
                .fits
        );
        assert_eq!(
            scheduler.host_guard_status().expect("status").ok,
            Some(true)
        );
        assert_eq!(
            scheduler
                .host_guard_snapshot()
                .expect("snapshot")
                .gpu_usable_free_bytes,
            Some(8 * GIB)
        );

        // Unknown live counters override the stale static snapshot:
        // unknown never refuses.
        *live.lock().expect("guard probe lock") = HostGuardSnapshot::default();
        assert!(
            scheduler
                .plan_load(&recipe("small", 1.0))
                .expect("unknown live counters never refuse")
                .fits
        );
        assert_eq!(scheduler.host_guard_status().expect("status").ok, None);
    }

    #[tokio::test]
    async fn component_paths_are_attached_to_launch_requests() {
        struct CaptureAdapter {
            seen: Arc<std::sync::Mutex<Vec<LaunchComponents>>>,
        }
        impl EngineAdapter for CaptureAdapter {
            fn engine(&self) -> Engine {
                Engine::LlamaCpp
            }
            fn binary_name(&self) -> &'static str {
                "sleep"
            }
            fn health_url(&self, host: &str, port: u16) -> String {
                format!("http://{host}:{port}/health")
            }
            fn build_command(
                &self,
                req: &LaunchRequest,
            ) -> Result<crate::LaunchCommand, RuntimeError> {
                self.seen
                    .lock()
                    .expect("capture lock")
                    .push(req.components.clone());
                Ok(crate::LaunchCommand {
                    program: "sleep".to_string(),
                    args: vec!["30".to_string()],
                    env: Vec::new(),
                    mode: req.mode,
                    container_image: req.container_image.clone(),
                    container_name: None,
                })
            }
        }
        let (port, server) = spawn_health_server().await;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let factory: AdapterFactory = Arc::new(move |_engine| {
            Box::new(CaptureAdapter {
                seen: Arc::clone(&recorded),
            }) as Box<dyn EngineAdapter>
        });
        let mut scheduler = SlotScheduler::new(budget(4 * GIB), factory);
        let components = LaunchComponents {
            drafter_path: Some(PathBuf::from("/tier/gufo%2Ftest/drafter.gguf")),
            vision_path: Some(PathBuf::from("/tier/gufo%2Ftest/mmproj.gguf")),
            overlays: vec![crate::ResolvedOverlay {
                kind: "overlay".to_string(),
                path: PathBuf::from("/tier/gufo%2Ftest/overlay.gguf"),
            }],
        };
        scheduler.set_component_paths(HashMap::from([("test/a".to_string(), components.clone())]));
        load_ok(&mut scheduler, "a", 1.0, 1000, port).await;
        let recorded = seen.lock().expect("capture lock").clone();
        assert_eq!(recorded, vec![components]);
        unload_all(&mut scheduler).await;
        server.abort();
    }

    #[test]
    fn tune_runner_configuration_selects_npu_passthrough_end_to_end() {
        // W4-04/#234 end-to-end: Tune JSON/TOML -> TuneLaunch ->
        // scheduler build_validated_launch -> LaunchRequest ->
        // container argv. Only the exact NPU configuration opts into
        // accel; other values and unset never do.
        let production_factory: AdapterFactory = Arc::new(|engine| crate::adapter_for(engine));
        let scheduler = SlotScheduler::new(budget(30 * GIB), production_factory);
        let mut gufo_recipe = recipe("npu-model", 10.0);
        gufo_recipe.engine = Engine::Gufo;
        let build = |tune: &Tune, mode: ExecutionMode| {
            scheduler
                .build_validated_launch(
                    "npu-slot",
                    &gufo_recipe,
                    tune,
                    PathBuf::from("/tier/gufo/model.gguf"),
                    &LaunchComponents::default(),
                    "127.0.0.1".to_string(),
                    8811,
                    mode,
                    (mode == ExecutionMode::Container)
                        .then(|| "example.test/gufo-npu:1".to_string()),
                    GIB,
                    1000,
                )
                .expect("validated launch command")
                .2
        };

        let json_tune = Tune::from_json(
            r#"{
                "schema": "strixd.tune.v1",
                "id": "gufo-npu",
                "name": "Gufo NPU",
                "engine": "gufo",
                "context_length": 32768,
                "launch": {"runner_configuration": "rocm-gfx1151-npu"}
            }"#,
        )
        .expect("JSON NPU tune parses");
        let toml_tune = Tune::from_toml(
            r#"
schema = "strixd.tune.v1"
id = "gufo-npu"
name = "Gufo NPU"
engine = "gufo"
context_length = 32768

[launch]
runner_configuration = "rocm-gfx1151-npu"
"#,
        )
        .expect("TOML NPU tune parses");
        assert_eq!(json_tune, toml_tune);
        for tune in [&json_tune, &toml_tune] {
            let container = build(tune, ExecutionMode::Container);
            assert_eq!(container.mode, ExecutionMode::Container);
            assert!(
                container
                    .args
                    .iter()
                    .any(|arg| arg == "--device=/dev/accel/accel0"),
                "NPU tune must pass accel device: {:?}",
                container.args
            );
            assert!(
                container.args.iter().any(|arg| arg == "--device=/dev/kfd"),
                "GPU devices stay passed: {:?}",
                container.args
            );
            // Upstream Gufo v0.45.0 has no verified text-LLM NPU
            // flag or activation env; do not invent one for native.
            let native = build(tune, ExecutionMode::Native);
            assert_eq!(native.mode, ExecutionMode::Native);
            assert_eq!(native.program, "gufo");
            assert!(
                !native
                    .args
                    .iter()
                    .any(|arg| arg.contains("accel") || arg == "--npu"),
                "native launch must not invent accel/NPU argv: {:?}",
                native.args
            );
            assert!(
                native.env.is_empty(),
                "native launch must not invent unverified env: {:?}",
                native.env
            );
        }

        let unset = Tune::from_json(
            r#"{"schema":"strixd.tune.v1","id":"gufo-plain","name":"Gufo","engine":"gufo","context_length":32768}"#,
        )
        .expect("unset tune parses");
        let other = Tune::from_json(
            r#"{"schema":"strixd.tune.v1","id":"gufo-gfx","name":"Gufo","engine":"gufo","context_length":32768,"launch":{"runner_configuration":"rocm-gfx1151"}}"#,
        )
        .expect("other-config tune parses");
        for tune in [&unset, &other] {
            let container = build(tune, ExecutionMode::Container);
            assert!(
                !container.args.iter().any(|arg| arg.contains("accel")),
                "non-NPU configuration must not pass accel: {:?}",
                container.args
            );
        }
    }
}
