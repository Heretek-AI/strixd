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

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use strixd_core::{Engine, ExecutionMode, MemoryBudget, Recipe, Slot, SlotState};

use crate::adapters::{EngineAdapter, LaunchRequest};
use crate::error::RuntimeError;
use crate::supervisor::{SlotLaunch, SlotSupervisor};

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

/// One loaded `Slot` plus the supervisor running its child process.
struct ManagedSlot {
    slot: Slot,
    /// The live supervisor once startup finalized. `None` while a
    /// detached starter thread owns startup/operation (the
    /// supervisor is `!Send` and never crosses threads; controls
    /// for such slots route through the starter-owned command
    /// channel below — see `control`).
    supervisor: Option<SlotSupervisor>,
    /// Startup in flight (watermark): the detached starter task owns
    /// the real supervisor until it finalizes this record.
    pending: bool,
    /// Completion of the detached starter task (Some while pending):
    /// yields `(start result, finalized supervisor-backing outcome)`.
    /// Draining it (see `reconcile_pending`) installs the real
    /// supervisor even if the original `ensure_loaded` caller cancelled.
    completion: Option<tokio::sync::oneshot::Receiver<StartOutcome>>,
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
    /// Real monotonic start of this spawn attempt (S-03):
    /// completion stamp = `started_at_ms + started_instant.elapsed()`.
    started_instant: Instant,
    /// Live `Slot` snapshots from the starter-owned supervisor
    /// (S-04): drained in `reconcile_pending` so `Starting`/
    /// `Warming` are observable while startup is still pending.
    state_rx: Option<std::sync::mpsc::Receiver<Slot>>,
}

/// Commands understood by a starter-owned Slot thread.
enum SlotControl {
    /// Stop the child (SIGTERM->SIGKILL confirmed); ack when done.
    Stop { ack: std::sync::mpsc::Sender<bool> },
    /// Poll liveness via the owned supervisor; ack with result.
    Poll { ack: std::sync::mpsc::Sender<bool> },
    /// Snapshot the supervisor log ring; ack with the lines.
    Logs {
        ack: std::sync::mpsc::Sender<Vec<String>>,
    },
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

/// Enforces a [`MemoryBudget`] across concurrent `Slots` with LRU
/// eviction of idle unpinned `Slots` and pin protection.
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
    /// Crash-loop breaker state per slot id (S-03), in-memory only.
    /// Keyed by the same stable slot id `ensure_loaded` receives
    /// (the gateway derives it injectively from the route alias),
    /// so retries for one alias share one counter.
    crash_loops: HashMap<String, CrashLoopState>,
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
            crash_loops: HashMap::new(),
        }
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

    /// Injected host RAM in `GiB` for `min_host_ram_gib`
    /// enforcement, or `None` when unknown (enforcement skipped).
    #[must_use]
    pub const fn host_ram_gib(&self) -> Option<u64> {
        self.host_ram_gib
    }

    /// Estimated bytes accounted to live `Slots`.
    ///
    /// Dead `Slots` (child exited while `Running`/`Starting`) are
    /// pruned first, so this takes `&mut self`.
    pub fn used_bytes(&mut self) -> u64 {
        self.prune_dead();
        self.used_bytes_unpruned()
    }

    /// Returns the live `Slot` for `slot_id`, loading it if needed.
    ///
    /// If `slot_id` is already loaded, its `last_used_at_unix_ms` is
    /// updated to `now_ms` and it is returned unchanged (no second
    /// spawn). Otherwise the needed bytes are derived from
    /// `recipe.memory.estimated_ram_gib`; when they do not fit,
    /// least-recently-used unpinned `Slots` are evicted (oldest
    /// `last_used_at_unix_ms` first, ties broken by slot id) until
    /// the new `Slot` fits. Pinned `Slots` are never evicted: when
    /// pinned bytes plus the new need exceed the allocatable budget,
    /// [`RuntimeError::BudgetExceeded`] is returned and nothing is
    /// evicted. The launch command is built and validated before any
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
        model_path: PathBuf,
        host: String,
        port: u16,
        mode: ExecutionMode,
        image: Option<String>,
        now_ms: i64,
        health_timeout: Duration,
        health_interval: Duration,
    ) -> Result<&Slot, RuntimeError> {
        if slot_id.is_empty() || slot_id.chars().any(char::is_whitespace) {
            return Err(RuntimeError::InvalidLaunch(format!(
                "invalid slot id: {slot_id:?}"
            )));
        }
        if now_ms < 0 {
            return Err(RuntimeError::InvalidLaunch(format!(
                "slot {slot_id} last_used_at_unix_ms must not be negative: {now_ms}"
            )));
        }

        self.prune_dead();
        let existing = self
            .slots
            .iter()
            .position(|managed| managed.slot.id == slot_id);
        if let Some(mut index) = existing {
            if self.slots[index].pending {
                index = self.await_existing_pending(index, slot_id, now_ms).await?;
            }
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
            self.slots[index].slot.last_used_at_unix_ms = now_ms;
            return Ok(&self.slots[index].slot);
        }

        let need = self.check_budget(recipe)?;
        // Crash-loop gate (S-03): after the budget preflight (its
        // errors surface unchanged and never count) but before any
        // adapter build, so a refused retry costs zero builds and
        // zero spawns.
        self.crash_loop_gate(slot_id, now_ms)?;
        let allocatable = self.allocatable();

        // Build and validate the launch before evicting anything, so
        // an invalid request never destroys already-loaded Slots.
        let (health_url, readiness_url, command, provisional) = self.build_validated_launch(
            slot_id, recipe, model_path, host, port, mode, image, need, now_ms,
        )?;

        self.evict_until_fits(need, allocatable).await?;

        let index = self.register_and_spawn_pending(
            provisional,
            command,
            health_url,
            readiness_url,
            recipe.launch.sentinel.unwrap_or(false),
            health_timeout,
            health_interval,
            recipe.engine,
        );
        // Await completion on THIS call: cancellation of our future
        // drops only this await — the task + pending record remain.
        self.await_pending_outcome(index, now_ms).await?;
        debug_assert!(!self.slots[index].pending);
        match self.slots.last() {
            Some(managed) => Ok(&managed.slot),
            None => Err(RuntimeError::InvalidLaunch(
                "slot lost immediately after successful start".to_string(),
            )),
        }
    }

    /// Budget preflight: enforces `min_host_ram_gib` first, then
    /// estimates `recipe` need and rejects when it can never fit
    /// (alone or alongside protected bytes) under the effective
    /// live-pool-capped ceiling.
    ///
    /// The host-RAM check runs inside `check_budget`, which
    /// `ensure_loaded` calls before `build_validated_launch`, so
    /// a refusal happens pre-launch-build: zero adapter builds
    /// and zero evictions. Unknown host RAM (`None`) skips the
    /// check entirely.
    fn check_budget(&self, recipe: &Recipe) -> Result<u64, RuntimeError> {
        if let Some(host_gib) = self.host_ram_gib
            && recipe.memory.min_host_ram_gib > host_gib
        {
            return Err(RuntimeError::InsufficientHostRam {
                recipe_id: recipe.id.clone(),
                min_host_ram_gib: recipe.memory.min_host_ram_gib,
                host_ram_gib: host_gib,
            });
        }
        let need = Self::estimated_bytes(recipe.memory.estimated_ram_gib)?;
        let allocatable = self.allocatable();
        let used = self.used_bytes_unpruned();
        if need > allocatable || need > allocatable.saturating_sub(self.protected_used_bytes()) {
            return Err(RuntimeError::BudgetExceeded {
                needed_bytes: need,
                allocatable_bytes: allocatable,
                used_bytes: used,
            });
        }
        Ok(need)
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
        model_path: PathBuf,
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
        let mut request = LaunchRequest::new(recipe.clone(), model_path, host, port);
        request.mode = mode;
        request.container_image = image;
        request.slot_name = sanitize_slot_name(slot_id);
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
        };
        provisional.validate().map_err(|error| {
            RuntimeError::InvalidLaunch(format!("invalid slot {slot_id}: {error}"))
        })?;
        Ok((health_url, readiness_url, command, provisional))
    }

    /// Evicts LRU victims (confirming exit before each removal)
    /// until `need` fits the allocatable budget.
    async fn evict_until_fits(&mut self, need: u64, allocatable: u64) -> Result<(), RuntimeError> {
        while need > allocatable.saturating_sub(self.used_bytes_unpruned()) {
            let Some(index) = self.lru_victim_index() else {
                return Err(RuntimeError::BudgetExceeded {
                    needed_bytes: need,
                    allocatable_bytes: allocatable,
                    used_bytes: self.used_bytes_unpruned(),
                });
            };
            // Confirm exit BEFORE removal: stop() errors with
            // TerminationUnconfirmed while retaining the child, and
            // the `?` propagates with the victim (and its memory
            // reservation) still tracked here for retry via unload().
            self.stop_managed(index).await?;
            self.slots.remove(index);
        }
        Ok(())
    }

    /// Registers the Pending reservation and spawns the detached
    /// starter thread owning the real supervisor. Returns the
    /// reservation index.
    #[allow(clippy::too_many_arguments)]
    fn register_and_spawn_pending(
        &mut self,
        provisional: Slot,
        command: crate::LaunchCommand,
        health_url: String,
        readiness_url: Option<String>,
        sentinel: bool,
        health_timeout: Duration,
        health_interval: Duration,
        engine: Engine,
    ) -> usize {
        let fallback = provisional.clone();
        let (state_tx, state_rx) = std::sync::mpsc::channel::<Slot>();
        let launch = SlotLaunch::new(provisional, command, health_url)
            .with_health(health_timeout, health_interval)
            .with_readiness(readiness_url)
            .with_sentinel(sentinel)
            .with_state_tx(state_tx);
        // The adapter (and thus the supervisor built from it) is
        // constructed INSIDE the starter thread below: trait objects
        // without Send/Sync bounds cannot cross threads at all. The
        // factory is `Send + Sync` by type, so it can be cloned in.
        let starter_factory = Arc::clone(&self.factory);
        let starter_engine = engine;
        // Register the reservation BEFORE starting: the provisional
        // Slot (Pending, full estimate) owns budget accounting from
        // this moment, so the child is never unaccounted.
        let index = self.slots.len();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<StartOutcome>();
        let (control_tx, control_rx) = std::sync::mpsc::channel::<SlotControl>();
        self.slots.push(ManagedSlot {
            slot: fallback.clone(),
            supervisor: None,
            pending: true,
            completion: Some(done_rx),
            control: Some(control_tx),
            users: 0,
            // The provisional Slot's `last_used_at_unix_ms` is the
            // spawning call's `now_ms` (set in `build_validated_launch`).
            started_at_ms: fallback.last_used_at_unix_ms,
            started_instant: Instant::now(),
            state_rx: Some(state_rx),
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
                    if failed_retained || result_is_ok {
                        // Ownership stays with this thread's supervisor
                        // until a Stop control confirms exit; the
                        // scheduler keeps the reservation and routes
                        // unload() here. Loop until Stop acked.
                        serve_slot_controls(&mut supervisor, control_rx).await;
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
        let Ok(outcome) = outcome else {
            // Starter thread died without sending (panic): no
            // child handle survived; drop the reservation. This is
            // a post-spawn failure, so it feeds the breaker (S-03).
            let failed_slot_id = self.slots[index].slot.id.clone();
            let failure_ms = crash_loop_completion_ms(
                self.slots[index].started_at_ms,
                self.slots[index].started_instant,
            );
            self.record_crash_loop_failure(&failed_slot_id, failure_ms);
            self.slots.remove(index);
            return Err(RuntimeError::InvalidLaunch(
                "slot start task terminated without outcome".to_string(),
            ));
        };
        self.slots[index].completion = None;
        self.slots[index].pending = false;
        match outcome.result {
            Ok(()) => {
                // Success clears the breaker (S-03).
                self.crash_loops.remove(&outcome.slot.id);
                let mut slot = outcome.slot;
                slot.state = SlotState::Running;
                slot.pinned = false;
                slot.last_used_at_unix_ms = now_ms;
                self.slots[index].slot = slot;
                self.slots[index].supervisor = None;
                Ok(())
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
                    failed.state = SlotState::Failed;
                    failed.last_used_at_unix_ms = now_ms;
                    self.slots[index].slot = failed;
                    self.slots[index].supervisor = None;
                } else {
                    self.slots[index].control = None;
                    self.slots.remove(index);
                }
                Err(error)
            }
        }
    }

    /// Marks `slot_id` pinned (never evicted) or unpinned.
    ///
    /// Operator reset (S-03): pinning (either value) also clears the
    /// slot id's crash-loop breaker — the operator presumably fixed
    /// the cause, so the next load runs unthrottled. A parked or
    /// backing-off id has no live `Slot`, so a pin that clears a
    /// breaker record succeeds (`Ok`) even with no live `Slot`.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::SlotNotFound`] when no live `Slot`
    /// has that id and no breaker record exists for it.
    pub fn pin(&mut self, slot_id: &str, pinned: bool) -> Result<(), RuntimeError> {
        self.prune_dead();
        let reset = self.crash_loops.remove(slot_id).is_some();
        let Some(managed) = self
            .slots
            .iter_mut()
            .find(|managed| managed.slot.id == slot_id)
        else {
            return if reset {
                Ok(())
            } else {
                Err(RuntimeError::SlotNotFound {
                    slot_id: slot_id.to_string(),
                })
            };
        };
        managed.slot.pinned = pinned;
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
            // Bounded wait: starter stop() itself is bounded
            // (TERM grace + bounded reap); allow generous margin.
            return match tokio::time::timeout(std::time::Duration::from_secs(30), async move {
                ack_rx.recv().unwrap_or(false)
            })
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

    /// Whether the slot at `index` is running, via its owner.
    fn managed_is_running(&mut self, index: usize) -> bool {
        if self.slots[index].pending {
            return true; // starting counts as live for pruning
        }
        if let Some(control) = &self.slots[index].control {
            let (ack_tx, ack_rx) = std::sync::mpsc::channel::<bool>();
            if control.send(SlotControl::Poll { ack: ack_tx }).is_ok() {
                // Poll is synchronous-ish on the starter thread; a
                // short bounded wait avoids stalling prune in sync
                // contexts. Timeout => assume running (fail-safe:
                // never prune a maybe-live slot).
                return ack_rx
                    .recv_timeout(std::time::Duration::from_millis(200))
                    .unwrap_or(true);
            }
            return false; // channel closed: starter gone => dead
        }
        match &mut self.slots[index].supervisor {
            Some(supervisor) => supervisor.is_running(),
            None => false,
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

    pub async fn unload(&mut self, slot_id: &str) -> Result<bool, RuntimeError> {
        self.prune_dead();
        let Some(index) = self
            .slots
            .iter()
            .position(|managed| managed.slot.id == slot_id)
        else {
            // No live `Slot`: an unload that clears a breaker
            // record (S-03 operator reset for a backing-off/parked
            // id, which has no live `Slot`) reports `Ok(true)`;
            // a truly unknown id stays `Ok(false)`.
            return Ok(self.crash_loops.remove(slot_id).is_some());
        };
        self.stop_managed(index).await?;
        self.slots.remove(index);
        // Confirmed stop: clear the breaker (S-03). A failed stop
        // propagates above and keeps both record and breaker.
        self.crash_loops.remove(slot_id);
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
            .map(|managed| managed.slot.clone())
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
    /// same blocking-receive shape `managed_is_running` uses for
    /// `Poll`, confined to the scheduler worker thread. Still-
    /// starting Slots have no serving control loop yet and yield
    /// an empty list. Returns `None` when no Slot has that id.
    #[must_use]
    pub fn logs_for(&self, slot_id: &str) -> Option<Vec<String>> {
        let managed = self
            .slots
            .iter()
            .find(|managed| managed.slot.id == slot_id)?;
        if managed.pending {
            return Some(Vec::new());
        }
        if let Some(supervisor) = &managed.supervisor {
            return Some(supervisor.log_lines());
        }
        if let Some(control) = &managed.control {
            let (ack_tx, ack_rx) = std::sync::mpsc::channel::<Vec<String>>();
            if control.send(SlotControl::Logs { ack: ack_tx }).is_ok() {
                let lines = ack_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .unwrap_or_default();
                return Some(lines);
            }
        }
        Some(Vec::new())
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
            if !self.slots[index].pending {
                continue;
            }
            // Drain live supervisor snapshots (S-04) so `Starting`/
            // `Warming` are observable on the pending record. Only
            // state+pid cross over (the scheduler copy stays
            // authoritative for pin/`last_used`); a `Running`
            // snapshot is capped back to the pre-outcome state
            // while still pending — the completion outcome below
            // is what flips the record to `Running`.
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
                    managed.slot.state = snapshot.state;
                }
                managed.slot.pid = snapshot.pid;
            }
            let outcome = match self.slots[index].completion.as_mut() {
                Some(receiver) => match receiver.try_recv() {
                    Ok(outcome) => Some(outcome),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => None,
                    Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                        // Starter thread died without sending: drop
                        // reservation (no supervisor handle survived).
                        // Post-spawn failure: feed the breaker (S-03),
                        // stamped with the failure completion time.
                        let failed_slot_id = self.slots[index].slot.id.clone();
                        let failure_ms = crash_loop_completion_ms(
                            self.slots[index].started_at_ms,
                            self.slots[index].started_instant,
                        );
                        self.record_crash_loop_failure(&failed_slot_id, failure_ms);
                        self.slots.remove(index);
                        continue;
                    }
                },
                None => None,
            };
            let Some(outcome) = outcome else { continue };
            self.slots[index].completion = None;
            self.slots[index].pending = false;
            match outcome.result {
                Ok(()) => {
                    // Success clears the breaker (S-03), including a
                    // detached start whose caller was cancelled.
                    self.crash_loops.remove(&outcome.slot.id);
                    let mut slot = outcome.slot;
                    if slot.state != SlotState::Running {
                        slot.state = SlotState::Running;
                    }
                    self.slots[index].slot = slot;
                    self.slots[index].supervisor = None;
                }
                Err(error) => {
                    // Post-spawn failure feeds the breaker (S-03),
                    // stamped with the failure completion time.
                    let failed_slot_id = outcome.slot.id.clone();
                    let failure_ms = crash_loop_completion_ms(
                        self.slots[index].started_at_ms,
                        self.slots[index].started_instant,
                    );
                    self.record_crash_loop_failure(&failed_slot_id, failure_ms);
                    if matches!(error, RuntimeError::TerminationUnconfirmed { .. }) {
                        let mut failed = outcome.slot;
                        failed.state = SlotState::Failed;
                        self.slots[index].slot = failed;
                        self.slots[index].supervisor = None;
                    } else {
                        self.slots[index].control = None;
                        self.slots.remove(index);
                    }
                }
            }
        }
    }

    /// Removes `Slots` whose child exited while `Running` or
    /// `Starting`. Polled supervisors reap exited children through
    /// `try_wait`, so a pruned crash leaves no zombie behind.
    pub fn prune_dead(&mut self) {
        self.reconcile_pending();
        let mut index = self.slots.len();
        while index > 0 {
            index -= 1;
            let dead = !self.managed_is_running(index)
                && matches!(
                    self.slots[index].slot.state,
                    SlotState::Running | SlotState::Starting | SlotState::Warming
                );
            if dead {
                self.slots.remove(index);
            }
        }
    }

    fn used_bytes_unpruned(&self) -> u64 {
        self.slots.iter().fold(0_u64, |total, managed| {
            total.saturating_add(managed.slot.estimated_ram_bytes)
        })
    }

    /// Bytes that can never be evicted right now: pinned Slots plus
    /// Slots with in-flight requests.
    fn protected_used_bytes(&self) -> u64 {
        self.slots
            .iter()
            .filter(|managed| managed.slot.pinned || managed.users > 0 || managed.pending)
            .fold(0_u64, |total, managed| {
                total.saturating_add(managed.slot.estimated_ram_bytes)
            })
    }

    fn lru_victim_index(&self) -> Option<usize> {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, managed)| !managed.slot.pinned && managed.users == 0 && !managed.pending)
            .min_by(|(_, left), (_, right)| {
                left.slot
                    .last_used_at_unix_ms
                    .cmp(&right.slot.last_used_at_unix_ms)
                    .then_with(|| left.slot.id.cmp(&right.slot.id))
            })
            .map(|(index, _)| index)
    }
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
                if stopped {
                    break;
                }
            }
            SlotControl::Poll { ack } => {
                let _ = ack.send(supervisor.is_running());
            }
            SlotControl::Logs { ack } => {
                let _ = ack.send(supervisor.log_lines());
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

    use strixd_core::{ArtifactTier, FootprintSource, RecipeArtifact, RecipeLaunch, RecipeMemory};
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
            schema: "strixd.recipe.v1".to_string(),
            id: format!("test/{slot_id}"),
            name: "Test Model".to_string(),
            engine: Engine::LlamaCpp,
            context_length: 32_768,
            revision: None,
            sha256: None,
            memory: RecipeMemory {
                estimated_ram_gib,
                min_host_ram_gib: 32,
                context_assumption: None,
                source: FootprintSource::default(),
                measured_on: None,
            },
            launch: RecipeLaunch {
                extra_args: Vec::new(),
                sentinel: None,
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
    async fn spawn_gated_health_server()
    -> (u16, Arc<tokio::sync::Notify>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind gated health");
        let port = listener.local_addr().expect("health addr").port();
        let gate = Arc::new(tokio::sync::Notify::new());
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
                        gate.notified().await;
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
        models_gate: Option<Arc<tokio::sync::Notify>>,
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
                            gate.notified().await;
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
            }
        };
        assert!(SlotScheduler::is_ready_for_dispatch(&running));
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
        let gate = Arc::new(tokio::sync::Notify::new());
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
        gate.notify_waiters();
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
        // S-04: `recipe.launch.sentinel = Some(true)` plumbs to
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
        let mut sentinel_recipe = recipe("sent", 10.0);
        sentinel_recipe.launch.sentinel = Some(true);
        let t0 = 1_700_000_000_000_i64;
        let error = load_recipe_result(
            &mut scheduler,
            "sent",
            &sentinel_recipe,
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
        let retry = load_recipe_result(
            &mut scheduler,
            "sent",
            &sentinel_recipe,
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
        match scheduler
            .ensure_loaded(
                slot_id,
                recipe,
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
        } = error
        else {
            panic!("expected BudgetExceeded, got {error:?}");
        };
        assert_eq!(needed_bytes, 20 * GIB);
        assert_eq!(allocatable_bytes, 30 * GIB);
        assert_eq!(used_bytes, 20 * GIB);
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
        } = error
        else {
            panic!("expected BudgetExceeded, got {error:?}");
        };
        assert_eq!(needed_bytes, 31 * GIB);
        assert_eq!(allocatable_bytes, 30 * GIB);
        assert_eq!(used_bytes, 0);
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
                allocatable_bytes, ..
            } = error
            else {
                panic!("expected BudgetExceeded, got {error:?}");
            };
            assert_eq!(allocatable_bytes, expected_ceiling);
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
        gate.notify_waiters();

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
}
