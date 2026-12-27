//! Single-`Slot` process supervisor.
//!
//! [`SlotSupervisor`] spawns a pre-built [`LaunchCommand`] with
//! argv arrays only (never a shell), pumps stdout/stderr lines into
//! a bounded ring buffer, waits for the `Engine` health endpoint,
//! and stops the child gracefully: `SIGTERM` via the `kill` program
//! with a grace period, then `SIGKILL` escalation. (`tokio`'s
//! `Child` has no signal API and no `libc`/`nix` dependency is
//! added for this.) In container mode the signal goes to the
//! `podman`/`docker run` client process, which forwards
//! termination to the container.
//!
//! One supervisor instance manages one `Slot`; a registry of
//! supervisors keyed by slot id belongs to the scheduler milestone.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use strixd_core::budget::{
    HEALTH_INTERVAL, HEALTH_REQUEST_TIMEOUT, HEALTH_TIMEOUT, PUMP_DRAIN_TIMEOUT, REAP_WAIT,
    SENTINEL_TIMEOUT, SIGNAL_CALL_TIMEOUT, STOP_GRACE, TERMINATE_CALL_TIMEOUT,
};
use strixd_core::{Slot, SlotState};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::adapters::EngineAdapter;
use crate::error::RuntimeError;

/// Maximum number of log lines retained per `Slot`.
const LOG_RING_CAPACITY: usize = 500;
/// Poll interval while waiting for a signalled child to exit.
/// Local poll cadence, not a lifecycle budget (S-06 boundary:
/// `strixd_core::budget` owns the phase bounds, not poll ticks).
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Default opt-in sentinel timeout (S-04): one short completion
/// must answer within the budget sentinel bound. Slow-prefill
/// false positives are the accepted tradeoff of an opt-in probe;
/// recipes that enable the sentinel accept this bound (see
/// `docs/NOTES.md`).
pub(crate) const DEFAULT_SENTINEL_TIMEOUT: Duration = SENTINEL_TIMEOUT;

/// A launch: the `Slot` record to update, the command to spawn, and
/// the health-wait parameters.
#[derive(Debug, Clone)]
pub struct SlotLaunch {
    /// `Slot` record whose state/pid this supervisor maintains.
    pub slot: Slot,
    /// Command to spawn (built by an `EngineAdapter`).
    pub command: crate::adapters::LaunchCommand,
    /// URL polled until it returns a success status.
    pub health_url: String,
    /// How long to wait for health before failing the launch.
    pub health_timeout: Duration,
    /// Delay between health polls.
    pub health_interval: Duration,
    /// Layered-readiness probe URL (S-04; usually
    /// `GET /v1/models` on the upstream base) polled after health
    /// passes, bounded by the REMAINING health budget.
    /// `None` = health-only (zero change).
    pub readiness_url: Option<String>,
    /// Opt-in sentinel completion (S-04): when true, one minimal
    /// chat completion must return coherent nonempty text after
    /// readiness passes, before `Running`. Default off.
    pub sentinel: bool,
    /// Bound for the single sentinel request (its own short
    /// timeout, independent of the shared health budget).
    pub sentinel_timeout: Duration,
    /// Optional sink receiving a `Slot` snapshot on every state
    /// transition (S-04 `Warming` observability): the scheduler
    /// subscribes so a `Warming` snapshot is visible while the
    /// starter thread still owns this supervisor.
    pub state_tx: Option<std::sync::mpsc::Sender<Slot>>,
}

impl SlotLaunch {
    /// A launch with the central lifecycle health budget (S-06:
    /// `strixd_core::budget::HEALTH_TIMEOUT` / `HEALTH_INTERVAL`;
    /// model loads are slow).
    #[must_use]
    pub fn new(slot: Slot, command: crate::adapters::LaunchCommand, health_url: String) -> Self {
        Self {
            slot,
            command,
            health_url,
            health_timeout: HEALTH_TIMEOUT,
            health_interval: HEALTH_INTERVAL,
            readiness_url: None,
            sentinel: false,
            sentinel_timeout: DEFAULT_SENTINEL_TIMEOUT,
            state_tx: None,
        }
    }

    /// Overrides the health-wait parameters.
    #[must_use]
    pub const fn with_health(mut self, timeout: Duration, interval: Duration) -> Self {
        self.health_timeout = timeout;
        self.health_interval = interval;
        self
    }

    /// Sets the layered-readiness probe URL (`None` = health-only).
    #[must_use]
    pub fn with_readiness(mut self, readiness_url: Option<String>) -> Self {
        self.readiness_url = readiness_url;
        self
    }

    /// Enables or disables the opt-in sentinel completion.
    #[must_use]
    pub const fn with_sentinel(mut self, sentinel: bool) -> Self {
        self.sentinel = sentinel;
        self
    }

    /// Overrides the sentinel request timeout.
    #[must_use]
    pub const fn with_sentinel_timeout(mut self, timeout: Duration) -> Self {
        self.sentinel_timeout = timeout;
        self
    }

    /// Subscribes to `Slot` snapshots on every state transition.
    #[must_use]
    pub fn with_state_tx(mut self, state_tx: std::sync::mpsc::Sender<Slot>) -> Self {
        self.state_tx = Some(state_tx);
        self
    }
}

/// Supervises one `Slot` child process.
pub struct SlotSupervisor {
    adapter: Box<dyn EngineAdapter>,
    client: reqwest::Client,
    child: Option<Child>,
    slot: Option<Slot>,
    /// Container identity (`--name`) in container mode; retained so
    /// termination targets the container, not just the run client.
    container_name: Option<String>,
    container_runtime: Option<String>,
    logs: Arc<Mutex<VecDeque<String>>>,
    pump_tasks: Vec<JoinHandle<()>>,
    /// State-transition sink from the active launch (S-04).
    state_tx: Option<std::sync::mpsc::Sender<Slot>>,
    /// Most recent child exit captured by `poll_child` (S-05):
    /// `(exit code, terminating signal, display status)` — feeds
    /// the scheduler tombstone's exit info. `None` until an exit
    /// is observed through a poll.
    last_exit: Option<(Option<i32>, Option<i32>, String)>,
}

impl SlotSupervisor {
    /// Creates a supervisor for one `Slot` using `adapter` (kept for
    /// callers that pair command-building with supervision).
    #[must_use]
    pub fn new(adapter: Box<dyn EngineAdapter>) -> Self {
        Self {
            adapter,
            // Bounded per-poll (health request budget): an
            // accept-and-stall peer must not wedge health polling
            // past its deadline. Fail fast on build error rather
            // than falling back unbounded.
            client: reqwest::Client::builder()
                .timeout(HEALTH_REQUEST_TIMEOUT)
                .connect_timeout(HEALTH_REQUEST_TIMEOUT)
                .build()
                .expect("health client build (bounded timeouts are required)"),
            child: None,
            slot: None,
            container_name: None,
            container_runtime: None,
            logs: Arc::new(Mutex::new(VecDeque::new())),
            pump_tasks: Vec::new(),
            state_tx: None,
            last_exit: None,
        }
    }

    /// The adapter this supervisor was created with.
    #[must_use]
    pub fn adapter(&self) -> &dyn EngineAdapter {
        self.adapter.as_ref()
    }

    /// Current `Slot` record, if a launch has been attempted.
    #[must_use]
    pub fn slot(&self) -> Option<&Slot> {
        self.slot.as_ref()
    }

    /// Current `SlotState`, if a launch has been attempted.
    #[must_use]
    pub fn state(&self) -> Option<SlotState> {
        self.slot.as_ref().map(|slot| slot.state)
    }

    /// Snapshot of the retained log lines (oldest first).
    #[must_use]
    pub fn log_lines(&self) -> Vec<String> {
        lock_logs(&self.logs).iter().cloned().collect()
    }

    /// Whether the child is currently running. An unexpected exit
    /// while `Starting`/`Running` moves the `Slot` to `Failed`.
    pub fn is_running(&mut self) -> bool {
        if self.child.is_none() {
            return false;
        }
        self.poll_child().is_none()
    }

    /// Polls `url` until it returns a success status or `timeout`
    /// elapses. Returns whether a success was observed. One absolute
    /// deadline bounds every pending request AND poll sleep.
    pub async fn wait_health(&self, url: &str, timeout: Duration, interval: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if self.health_ok_bounded(url, remaining).await {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(interval).await;
        }
    }

    /// Spawns `launch.command`, starts log pumps, and waits for
    /// `launch.health_url` to answer successfully.
    ///
    /// On success the `Slot` is `Running`. When the child exits
    /// before becoming healthy, or the health deadline elapses
    /// (the child is killed and reaped first), the `Slot` is
    /// `Failed` and an error is returned; no orphan is left.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::InvalidLaunch`] when a child is
    /// already running or exits before health, [`RuntimeError::Io`]
    /// when spawn fails, and [`RuntimeError::HealthTimeout`] when
    /// the health deadline elapses.
    pub async fn start(&mut self, launch: SlotLaunch) -> Result<(), RuntimeError> {
        if self.is_running() {
            return Err(RuntimeError::InvalidLaunch(
                "slot supervisor already has a running child".to_string(),
            ));
        }
        self.abort_pumps().await;
        lock_logs(&self.logs).clear();

        self.container_name
            .clone_from(&launch.command.container_name);
        self.container_runtime = Some(launch.command.program.clone());
        self.state_tx.clone_from(&launch.state_tx);
        let mut slot = launch.slot.clone();
        // Guarded (S-06): a launch record must enter via Pending;
        // anything else is a caller bug, refused before spawn.
        slot.transition(SlotState::Starting, false)
            .map_err(|error| {
                RuntimeError::InvalidLaunch(format!("slot {} cannot start: {error}", slot.id))
            })?;
        slot.pid = None;
        self.slot = Some(slot);

        let mut command = build_spawn_command(&launch);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                self.set_state(SlotState::Failed, false);
                return Err(error.into());
            }
        };
        let pid = child.id();
        if let Some(slot) = self.slot.as_mut() {
            slot.pid = pid;
        }
        if let Some(stdout) = child.stdout.take() {
            self.pump_tasks
                .push(spawn_pump(stdout, Arc::clone(&self.logs)));
        }
        if let Some(stderr) = child.stderr.take() {
            self.pump_tasks
                .push(spawn_pump(stderr, Arc::clone(&self.logs)));
        }
        self.child = Some(child);

        let started = Instant::now();
        loop {
            if let Some(status) = self.poll_child() {
                let detail = format!(
                    "child pid {} exited ({status}) before health check passed for {}",
                    pid.unwrap_or_default(),
                    launch.health_url
                );
                self.child = None;
                self.drain_pumps().await;
                self.set_state(SlotState::Failed, false);
                return Err(RuntimeError::InvalidLaunch(detail));
            }
            let remaining = launch
                .health_timeout
                .checked_sub(started.elapsed())
                .unwrap_or(Duration::ZERO);
            if self.health_ok_bounded(&launch.health_url, remaining).await {
                break;
            }
            if started.elapsed() >= launch.health_timeout {
                if !self.kill_and_reap().await {
                    // Termination unconfirmed: keep the child (and
                    // the Failed slot record) so the caller retains
                    // ownership and can retry stop() instead of the
                    // supervisor being discarded over a live child.
                    self.set_state(SlotState::Failed, false);
                    return Err(RuntimeError::TerminationUnconfirmed {
                        slot_id: self
                            .slot
                            .as_ref()
                            .map_or_else(String::new, |slot| slot.id.clone()),
                        detail: "health-timeout SIGKILL could not be confirmed".to_string(),
                    });
                }
                self.drain_pumps().await;
                self.set_state(SlotState::Failed, false);
                return Err(RuntimeError::HealthTimeout {
                    url: launch.health_url.clone(),
                    timeout_secs: launch.health_timeout.as_secs(),
                });
            }
            tokio::time::sleep(launch.health_interval).await;
        }
        // Layered readiness (S-04): the `Slot` is `Warming` while
        // the post-health probe (and opt-in sentinel) run; it may
        // enter `Running` only after both pass. Readiness shares
        // the health budget (`started` deadline); the sentinel has
        // its own short timeout. Any failure here is post-spawn:
        // the child is killed/reaped and the error feeds the
        // scheduler crash-loop breaker exactly like a health
        // failure (never a preflight refusal).
        let model_hint = self.wait_readiness(&launch, started).await?;
        self.run_sentinel(&launch, model_hint).await?;
        self.set_state(SlotState::Running, false);
        Ok(())
    }

    /// Post-health readiness phase: polls `launch.readiness_url`
    /// until it returns a success status with a nonempty
    /// OpenAI-shaped model list, bounded by the remaining health
    /// budget (same `started` deadline and poll interval as
    /// health). Returns the first listed model id (`Some("")`
    /// when the entry carries none) for sentinel use, or `None`
    /// when readiness is health-only.
    async fn wait_readiness(
        &mut self,
        launch: &SlotLaunch,
        started: Instant,
    ) -> Result<Option<String>, RuntimeError> {
        let Some(url) = launch.readiness_url.clone() else {
            return Ok(None);
        };
        self.set_state(SlotState::Warming, false);
        loop {
            if let Some(status) = self.poll_child() {
                let detail = format!("child exited ({status}) during readiness probe");
                return Err(self
                    .fail_after_spawn(RuntimeError::ReadinessFailed { url, detail })
                    .await);
            }
            let remaining = launch
                .health_timeout
                .checked_sub(started.elapsed())
                .unwrap_or(Duration::ZERO);
            if remaining.is_zero() {
                let timeout_secs = launch.health_timeout.as_secs();
                return Err(self
                    .fail_after_spawn(RuntimeError::ReadinessFailed {
                        url,
                        detail: format!(
                            "readiness probe timed out after {timeout_secs}s \
                             (shared health budget exhausted)"
                        ),
                    })
                    .await);
            }
            if let Some(first_id) = self.models_ready_bounded(&url, remaining).await {
                return Ok(Some(first_id));
            }
            let remaining = launch
                .health_timeout
                .checked_sub(started.elapsed())
                .unwrap_or(Duration::ZERO);
            tokio::time::sleep(launch.health_interval.min(remaining)).await;
        }
    }

    /// One readiness poll bounded by `budget`: success status plus
    /// a body whose `data` array is nonempty. Garbage/non-JSON or
    /// wrong-shape bodies are simply not ready (polled again until
    /// the shared deadline). Returns the first model id.
    async fn models_ready_bounded(&self, url: &str, budget: Duration) -> Option<String> {
        let poll = async {
            let response = self.client.get(url).send().await.ok()?;
            if !response.status().is_success() {
                return None;
            }
            let body = response.text().await.ok()?;
            models_first_id(&body)
        };
        tokio::time::timeout(budget, poll).await.ok().flatten()
    }

    /// Opt-in sentinel (S-04): POSTs one minimal chat completion
    /// to the upstream base and requires coherent nonempty
    /// completion text (shape check only, never exact-match).
    /// No-op when `launch.sentinel` is off.
    async fn run_sentinel(
        &mut self,
        launch: &SlotLaunch,
        model_hint: Option<String>,
    ) -> Result<(), RuntimeError> {
        if !launch.sentinel {
            return Ok(());
        }
        let base_source = launch
            .readiness_url
            .as_deref()
            .unwrap_or(&launch.health_url);
        let url = format!("{}/v1/chat/completions", upstream_origin(base_source));
        let model = model_hint.filter(|id| !id.is_empty()).unwrap_or_else(|| {
            self.slot
                .as_ref()
                .map_or_else(String::new, |slot| slot.recipe_id.clone())
        });
        let budget = launch.sentinel_timeout;
        let body = serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": "Say pong."}],
            "max_tokens": 16,
            "stream": false,
            "temperature": 0,
        });
        let send = async {
            self.client
                .post(&url)
                .timeout(budget)
                .json(&body)
                .send()
                .await
        };
        let outcome = tokio::time::timeout(budget, send).await;
        let detail = match outcome {
            Ok(Ok(response)) if response.status().is_success() => match response.text().await {
                Ok(text) if sentinel_coherent(&text) => return Ok(()),
                Ok(_) => "response carried no nonempty completion text".to_string(),
                Err(error) => format!("could not read sentinel response: {error}"),
            },
            Ok(Ok(response)) => format!("sentinel request returned HTTP {}", response.status()),
            Ok(Err(error)) => format!("sentinel request failed: {error}"),
            Err(_) => format!("sentinel request timed out after {}s", budget.as_secs()),
        };
        Err(self
            .fail_after_spawn(RuntimeError::SentinelFailed { detail })
            .await)
    }

    /// Post-spawn failure cleanup shared by the health, readiness,
    /// and sentinel failures: kills/reaps the child and marks the
    /// `Slot` `Failed`, returning the original error. Unconfirmed
    /// termination retains the child and surfaces
    /// [`RuntimeError::TerminationUnconfirmed`] instead, exactly
    /// like the historical health-timeout path.
    async fn fail_after_spawn(&mut self, error: RuntimeError) -> RuntimeError {
        if !self.kill_and_reap().await {
            self.set_state(SlotState::Failed, false);
            return RuntimeError::TerminationUnconfirmed {
                slot_id: self
                    .slot
                    .as_ref()
                    .map_or_else(String::new, |slot| slot.id.clone()),
                detail: format!("{error}; SIGKILL could not be confirmed"),
            };
        }
        self.drain_pumps().await;
        self.set_state(SlotState::Failed, false);
        error
    }

    /// Gracefully stops the child: `SIGTERM` (via the `kill`
    /// program), up to the stop-grace budget to exit, then `SIGKILL`
    /// escalation and a final `wait` so no zombie remains. The
    /// `Slot` ends `Stopped`; stopping an already-stopped or
    /// absent child is a no-op success.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeError::TerminationUnconfirmed`] when the
    /// child's exit cannot be confirmed: the child handle is
    /// retained (state stays `Stopping`) so callers must retry
    /// `stop()` instead of discarding the supervisor.
    pub async fn stop(&mut self) -> Result<(), RuntimeError> {
        if self.child.is_none() {
            return Ok(());
        }
        self.set_state(SlotState::Stopping, false);
        if let Some(mut child) = self.child.take() {
            let termed = self.terminate_child(&mut child, "-TERM").await;
            self.child = Some(child);
            if !termed {
                warn_termination_failed("-TERM");
            }
            let deadline = Instant::now() + STOP_GRACE;
            while self.poll_child().is_none() && Instant::now() < deadline {
                tokio::time::sleep(EXIT_POLL_INTERVAL).await;
            }
        }
        if self.child.is_some() && self.poll_child().is_none() {
            if !self.kill_and_reap().await {
                // Unconfirmed: retain child + Stopping state so a
                // retry can re-attempt; do NOT report Stopped.
                return Err(RuntimeError::TerminationUnconfirmed {
                    slot_id: self
                        .slot
                        .as_ref()
                        .map_or_else(String::new, |slot| slot.id.clone()),
                    detail: "SIGKILL exit could not be confirmed; child retained for retry"
                        .to_string(),
                });
            }
        } else if let Some(mut child) = self.child.take()
            && !wait_bounded(&mut child).await
        {
            self.child = Some(child);
            return Err(RuntimeError::TerminationUnconfirmed {
                slot_id: self
                    .slot
                    .as_ref()
                    .map_or_else(String::new, |slot| slot.id.clone()),
                detail: "child exit could not be confirmed within reap bound".to_string(),
            });
        }
        debug_assert!(self.exit_confirmed());
        self.drain_pumps().await;
        // Confirmed-cleanup force site (S-06): the child exit is
        // confirmed above, so force `Stopped` even if the record
        // drifted out of `Stopping` (e.g. an exit poll stamped
        // `Failed` first) — a reaped `Slot` must never strand in a
        // non-terminal state.
        self.set_state(SlotState::Stopped, true);
        Ok(())
    }

    /// One health poll bounded by `budget` (in addition to the
    /// client's own 2s timeouts): the caller's absolute deadline is
    /// enforced even while a request is pending.
    async fn health_ok_bounded(&self, url: &str, budget: Duration) -> bool {
        let poll = async {
            self.client
                .get(url)
                .send()
                .await
                .is_ok_and(|response| response.status().is_success())
        };
        tokio::time::timeout(budget, poll).await.unwrap_or(false)
    }

    /// Captured exit of the most recent poll-observed child exit
    /// (S-05): `(exit code, terminating signal, display status)`.
    pub(crate) fn last_exit_info(&self) -> Option<(Option<i32>, Option<i32>, String)> {
        self.last_exit.clone()
    }

    /// `try_wait` without state changes; reaps the child on exit.
    fn poll_child(&mut self) -> Option<std::process::ExitStatus> {
        let status = self
            .child
            .as_mut()
            .and_then(|child| child.try_wait().ok().flatten());
        if let Some(exited) = status {
            use std::os::unix::process::ExitStatusExt;
            self.last_exit = Some((exited.code(), exited.signal(), exited.to_string()));
        }
        if status.is_some()
            && matches!(
                self.slot.as_ref().map(|slot| slot.state),
                Some(SlotState::Starting | SlotState::Warming | SlotState::Running)
            )
        {
            self.set_state(SlotState::Failed, false);
        }
        status
    }

    /// Escalates to `SIGKILL` and confirms exit. Returns `true`
    /// only when the child is confirmed exited (reaped, or already
    /// exited via `try_wait`); when termination cannot be confirmed
    /// the child handle is RETAINED in `self.child` for retry and
    /// `false` is returned — callers must not discard the supervisor
    /// or its accounting reservation in that case.
    async fn kill_and_reap(&mut self) -> bool {
        if let Some(mut child) = self.child.take() {
            // Already exited (e.g. TERM landed during the grace poll
            // race): try_wait reaps it; nothing left to confirm.
            if child.try_wait().is_ok_and(|status| status.is_some()) {
                return true;
            }
            let terminated = self.terminate_child(&mut child, "-KILL").await;
            if !terminated {
                self.child = Some(child);
                return false;
            }
            // SIGKILLed child should exit promptly; bound the reap
            // anyway (uninterruptible-sleep children must not hang
            // shutdown forever — a leaked zombie beats a hung Drop).
            if wait_bounded(&mut child).await {
                true
            } else {
                // Signal delivered but exit unconfirmed within the
                // reap bound (uninterruptible sleep): retain for retry.
                self.child = Some(child);
                false
            }
        } else {
            true
        }
    }

    /// Whether a child exit is confirmed (no child held, or the
    /// held child has already exited and been reaped by `try_wait`).
    pub(crate) fn exit_confirmed(&mut self) -> bool {
        self.child.is_none() || self.poll_child().is_some()
    }

    /// Whether this supervisor still owns a (possibly live) child
    /// handle — e.g. after `TerminationUnconfirmed` retained it.
    pub(crate) fn child_retained(&self) -> bool {
        self.child.is_some()
    }

    /// Terminates `child` with `signal`, VERIFYING the operation:
    /// first the `kill` program, then the native `Child::kill`
    /// fallback; container mode targets the container itself via
    /// `podman/docker stop|kill` (signalling only the run client
    /// does not stop the container).
    async fn terminate_child(&self, child: &mut Child, signal: &str) -> bool {
        if let Some(name) = self.container_name().map(str::to_string) {
            let runtime = self
                .container_runtime
                .clone()
                .unwrap_or_else(|| "podman".to_string());
            return container_terminate(&runtime, &name, signal).await;
        }
        if let Some(pid) = child.id()
            && send_signal(pid, signal).await
        {
            return true;
        }
        child.kill().await.is_ok()
    }

    fn container_name(&self) -> Option<&str> {
        self.container_name.as_deref()
    }

    /// Lets pumps drain to EOF (bounded), then aborts stragglers.
    /// Called AFTER child exit so short-lived diagnostics flushed
    /// just before exit are retained, not discarded by abort.
    async fn drain_pumps(&mut self) {
        let drain = async {
            for handle in self.pump_tasks.drain(..) {
                let _ = handle.await;
            }
        };
        if tokio::time::timeout(PUMP_DRAIN_TIMEOUT, drain)
            .await
            .is_err()
        {
            // Timeout: remaining handles were moved into the future
            // and dropped with it (detached); abort is moot. Pumps
            // only append to the ring, so detaching is safe.
            tracing::warn!("log pump drain timed out; detaching pumps");
        }
    }

    async fn abort_pumps(&mut self) {
        for handle in self.pump_tasks.drain(..) {
            handle.abort();
            let _ = handle.await;
        }
    }

    /// Guarded state move (S-06): applies `state` through
    /// [`Slot::transition`] and stamps/emits only on success. An
    /// illegal unforced transition is warn-logged and refused —
    /// the physical lifecycle (spawn/kill/reap already in flight)
    /// continues regardless, and a later confirmed-cleanup force
    /// site (`Stopped` after a confirmed exit) rescues the record.
    fn set_state(&mut self, state: SlotState, force: bool) {
        let applied = match self.slot.as_mut() {
            Some(slot) => match slot.transition(state, force) {
                Ok(()) => {
                    slot.last_used_at_unix_ms = now_unix_ms();
                    true
                }
                Err(error) => {
                    tracing::warn!(
                        slot_id = %slot.id,
                        from = %slot.state.as_str(),
                        to = %state.as_str(),
                        "refusing illegal slot state transition: {error}"
                    );
                    false
                }
            },
            None => false,
        };
        if !applied {
            return;
        }
        if let Some(tx) = self.state_tx.as_ref()
            && let Some(slot) = self.slot.as_ref()
        {
            // Best-effort observability sink (S-04 Warming): a gone
            // receiver must never fail supervision.
            let _ = tx.send(slot.clone());
        }
    }
}

/// Parses an OpenAI-shaped model list defensively (S-04): returns
/// the first entry's `id` (`""` when absent) iff `data` is a
/// nonempty array. Garbage, non-JSON, wrong-shape, and empty-list
/// bodies all return `None` (not ready).
fn models_first_id(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let data = value.get("data")?.as_array()?;
    let first = data.first()?;
    Some(
        first
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string(),
    )
}

/// Sentinel coherence shape check (S-04): valid JSON carrying a
/// first choice with nonempty completion text — either
/// `choices[0].message.content` (string, or array of parts with a
/// nonempty `text`) or legacy `choices[0].text`. Never an
/// exact-match requirement.
fn sentinel_coherent(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let Some(choice) = value
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
    else {
        return false;
    };
    if let Some(text) = choice.get("text").and_then(serde_json::Value::as_str)
        && !text.trim().is_empty()
    {
        return true;
    }
    let Some(content) = choice
        .get("message")
        .and_then(|message| message.get("content"))
    else {
        return false;
    };
    match content {
        serde_json::Value::String(text) => !text.trim().is_empty(),
        serde_json::Value::Array(parts) => parts.iter().any(|part| {
            part.get("text")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
        }),
        _ => false,
    }
}

/// `scheme://authority` origin of `url` (path stripped), for
/// deriving the sentinel endpoint from a health/readiness URL.
fn upstream_origin(url: &str) -> String {
    if let Some(scheme_end) = url.find("://") {
        let authority_start = scheme_end + 3;
        let authority_end = url[authority_start..]
            .find('/')
            .map_or(url.len(), |offset| authority_start + offset);
        url[..authority_end].to_string()
    } else {
        url.trim_end_matches('/').to_string()
    }
}

fn lock_logs(logs: &Arc<Mutex<VecDeque<String>>>) -> std::sync::MutexGuard<'_, VecDeque<String>> {
    logs.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn spawn_pump<R>(reader: R, logs: Arc<Mutex<VecDeque<String>>>) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let mut ring = lock_logs(&logs);
            ring.push_back(line);
            while ring.len() > LOG_RING_CAPACITY {
                ring.pop_front();
            }
        }
    })
}

/// Waits for `child` to exit with a hard bound. Returns `true` when
/// the child exited within the reap budget (`REAP_WAIT`).
async fn wait_bounded(child: &mut Child) -> bool {
    tokio::time::timeout(REAP_WAIT, child.wait())
        .await
        .is_ok_and(|result| result.is_ok())
}

fn warn_termination_failed(signal: &str) {
    tracing::warn!(
        signal,
        "checked termination failed; escalating/falling back"
    );
}

/// Terminates a container by name via the runtime CLI
/// (`podman|docker stop|kill`), bounded. Signalling only the
/// `run` client does NOT stop the container.
/// Prepends the packaged runner bin directory to the inherited
/// `PATH`, preserving the inherited bytes verbatim (including
/// non-UTF-8 directories) through OS-string operations.
fn merged_runner_path(runner_bin_dir: &Path, inherited: Option<&OsStr>) -> OsString {
    let mut merged = OsString::from(runner_bin_dir.as_os_str());
    if let Some(inherited) = inherited.filter(|value| !value.is_empty()) {
        merged.push(":");
        merged.push(inherited);
    }
    merged
}

/// Builds the child `Command`, resolving packaged native runner binaries under
/// `/opt/strixd/runners/<engine>/bin` and prepending that directory to `PATH`.
fn build_spawn_command(launch: &SlotLaunch) -> Command {
    let runner_bin_dir = std::path::PathBuf::from("/opt/strixd/runners")
        .join(launch.slot.engine.as_str())
        .join("bin");
    let resolved_program = if launch.command.mode == strixd_core::ExecutionMode::Native
        && !launch.command.program.contains('/')
        && runner_bin_dir.join(&launch.command.program).is_file()
    {
        runner_bin_dir
            .join(&launch.command.program)
            .display()
            .to_string()
    } else {
        launch.command.program.clone()
    };
    let mut command = Command::new(&resolved_program);
    if launch.command.mode == strixd_core::ExecutionMode::Native && runner_bin_dir.is_dir() {
        command.env(
            "PATH",
            merged_runner_path(&runner_bin_dir, std::env::var_os("PATH").as_deref()),
        );
    }
    command
        .args(&launch.command.args)
        .envs(launch.command.env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    command
}

async fn container_terminate(runtime: &str, name: &str, signal: &str) -> bool {
    let verb = if signal == "-KILL" { "kill" } else { "stop" };
    let run = Command::new(runtime)
        .args([verb, name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    tokio::time::timeout(TERMINATE_CALL_TIMEOUT, run)
        .await
        .is_ok_and(|result| result.is_ok_and(|status| status.success()))
}

/// Sends `signal` (e.g. `-TERM`) to `pid` via the `kill` program.
/// Returns whether the program reported success. Bounded: a wedged
/// `kill` binary must not hang shutdown paths forever.
async fn send_signal(pid: u32, signal: &str) -> bool {
    let run = Command::new("kill")
        .args([signal, &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    tokio::time::timeout(SIGNAL_CALL_TIMEOUT, run)
        .await
        .is_ok_and(|result| result.is_ok_and(|status| status.success()))
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use strixd_core::{Engine, ExecutionMode};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use crate::adapters::{LaunchCommand, llama_cpp_adapter};

    fn slot() -> Slot {
        Slot {
            id: "slot-test".to_string(),
            recipe_id: "test/model".to_string(),
            engine: Engine::LlamaCpp,
            state: SlotState::Pending,
            pinned: false,
            estimated_ram_bytes: 1024,
            pid: None,
            last_used_at_unix_ms: 1_700_000_000_000,
            stalled: false,
            requests_served: 0,
            requests_failed: 0,
            last_ttft_ms: None,
            failure_reason: None,
        }
    }

    fn command(program: &str, args: &[&str]) -> LaunchCommand {
        LaunchCommand {
            program: program.to_string(),
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            env: Vec::new(),
            mode: ExecutionMode::Native,
            container_image: None,
            container_name: None,
        }
    }

    async fn spawn_health_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind health");
        let addr = listener.local_addr().expect("health addr");
        let handle = tokio::spawn(async move {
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
        });
        (format!("http://{addr}/health"), handle)
    }

    fn closed_health_url() -> String {
        // Port 1 on loopback refuses connections on any normal host;
        // the supervisor must time out quickly and kill the child.
        "http://127.0.0.1:1/health".to_string()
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
    async fn lifecycle_start_captures_logs_and_stops_gracefully() {
        let (health_url, server) = spawn_health_server().await;
        let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
        // `yes` is a coreutils binary spawned by argv (no shell); it
        // prints `y` lines until stopped, exercising the log pump.
        let launch = SlotLaunch::new(slot(), command("yes", &[]), health_url)
            .with_health(Duration::from_secs(5), Duration::from_millis(25));
        supervisor
            .start(launch)
            .await
            .expect("start yes under health");
        assert_eq!(supervisor.state(), Some(SlotState::Running));
        assert!(supervisor.is_running());
        assert_eq!(supervisor.adapter().engine(), Engine::LlamaCpp);
        let pid = supervisor
            .slot()
            .and_then(|s| s.pid)
            .expect("child pid recorded");
        assert!(
            std::fs::metadata(format!("/proc/{pid}")).is_ok(),
            "child alive"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let lines = supervisor.log_lines();
            if lines.iter().any(|line| line == "y") {
                break;
            }
            assert!(Instant::now() < deadline, "log pump never delivered a line");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let started = Instant::now();
        supervisor.stop().await.expect("stop");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "stop took {:?}",
            started.elapsed()
        );
        assert_eq!(supervisor.state(), Some(SlotState::Stopped));
        assert!(!supervisor.is_running());
        assert!(pid_gone(pid).await, "child pid {pid} must be reaped");
        // Stopping again is a no-op success.
        supervisor.stop().await.expect("idempotent stop");
        server.abort();
    }

    #[tokio::test]
    async fn sleep_child_reaches_running_via_sleep_argv() {
        // `sleep 30` by argv (not a shell) held by the health server.
        let (health_url, server) = spawn_health_server().await;
        let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
        let launch = SlotLaunch::new(slot(), command("sleep", &["30"]), health_url)
            .with_health(Duration::from_secs(5), Duration::from_millis(25));
        supervisor.start(launch).await.expect("start sleep");
        assert_eq!(supervisor.state(), Some(SlotState::Running));
        assert!(supervisor.is_running());
        supervisor.stop().await.expect("stop sleep");
        assert_eq!(supervisor.state(), Some(SlotState::Stopped));
        server.abort();
    }

    #[tokio::test]
    async fn stop_with_drifted_state_forces_stopped_after_confirmed_exit() {
        // S-06 forced path at the real call site: drift the record
        // to Pending (illegal -> Stopping and -> Stopped) while the
        // child is live; stop() must still terminate/reap the child
        // and land on Stopped via the confirmed-cleanup force.
        let (health_url, server) = spawn_health_server().await;
        let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
        let launch = SlotLaunch::new(slot(), command("sleep", &["30"]), health_url)
            .with_health(Duration::from_secs(5), Duration::from_millis(25));
        supervisor.start(launch).await.expect("start sleep");
        let pid = supervisor.slot().and_then(|s| s.pid).expect("pid recorded");
        if let Some(record) = supervisor.slot.as_mut() {
            record.state = SlotState::Pending;
        }
        supervisor
            .stop()
            .await
            .expect("drifted stop still confirms");
        assert_eq!(supervisor.state(), Some(SlotState::Stopped));
        assert!(pid_gone(pid).await, "child pid {pid} must be reaped");
        server.abort();
    }

    #[tokio::test]
    async fn health_failure_kills_child_and_marks_failed() {
        let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
        let launch = SlotLaunch::new(slot(), command("sleep", &["30"]), closed_health_url())
            .with_health(Duration::from_millis(300), Duration::from_millis(25));
        let error = supervisor
            .start(launch)
            .await
            .expect_err("closed health port must fail the launch");
        assert!(
            matches!(&error, RuntimeError::HealthTimeout { url, timeout_secs }
                if url == &closed_health_url() && *timeout_secs == 0),
            "got {error:?}"
        );
        assert_eq!(supervisor.state(), Some(SlotState::Failed));
        assert!(!supervisor.is_running());
        let pid = supervisor.slot().and_then(|s| s.pid).expect("pid recorded");
        assert!(
            pid_gone(pid).await,
            "failed child pid {pid} must not be orphaned"
        );
    }

    #[tokio::test]
    async fn wait_health_reports_false_on_timeout() {
        let (health_url, server) = spawn_health_server().await;
        let supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
        assert!(
            supervisor
                .wait_health(
                    &health_url,
                    Duration::from_secs(2),
                    Duration::from_millis(25)
                )
                .await
        );
        assert!(
            !supervisor
                .wait_health(
                    &closed_health_url(),
                    Duration::from_millis(150),
                    Duration::from_millis(25)
                )
                .await
        );
        server.abort();
    }

    /// Configurable fake upstream for layered readiness (S-04):
    /// `/health` always 200, `/v1/models` serves `models_body`
    /// after `models_delay`, chat completions serve `chat_body`.
    struct FakeUpstreamConfig {
        models_body: String,
        models_delay: Duration,
        chat_body: String,
    }

    async fn spawn_fake_upstream(
        config: FakeUpstreamConfig,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake upstream");
        let addr = listener.local_addr().expect("fake upstream addr");
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let models_body = config.models_body.clone();
                let models_delay = config.models_delay;
                let chat_body = config.chat_body.clone();
                tokio::spawn(async move {
                    let request = read_http_request(&mut socket).await;
                    let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                    let (status, body) = if path.starts_with("/v1/models") {
                        if !models_delay.is_zero() {
                            tokio::time::sleep(models_delay).await;
                        }
                        ("200 OK", models_body)
                    } else if path.starts_with("/v1/chat/completions") {
                        ("200 OK", chat_body)
                    } else {
                        ("200 OK", "ok".to_string())
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    /// Reads one HTTP request (headers + `Content-Length` body)
    /// with a bounded wait, returning what arrived.
    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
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

    const MODELS_OK: &str = r#"{"object":"list","data":[{"id":"fixture-model","object":"model"}]}"#;
    const CHAT_GARBAGE: &str = r#"{"choices":[{"message":{"role":"assistant","content":""}}]}"#;
    const CHAT_OK: &str =
        r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"pong"}}]}"#;

    fn readiness_launch(base: &str, timeout: Duration) -> SlotLaunch {
        SlotLaunch::new(slot(), command("sleep", &["30"]), format!("{base}/health"))
            .with_health(timeout, Duration::from_millis(25))
            .with_readiness(Some(format!("{base}/v1/models")))
            .with_sentinel_timeout(Duration::from_secs(2))
    }

    #[tokio::test]
    async fn readiness_empty_models_fails_and_reaps_child() {
        let (base, server) = spawn_fake_upstream(FakeUpstreamConfig {
            models_body: r#"{"object":"list","data":[]}"#.to_string(),
            models_delay: Duration::ZERO,
            chat_body: CHAT_OK.to_string(),
        })
        .await;
        let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
        let launch = readiness_launch(&base, Duration::from_millis(700));
        let error = supervisor
            .start(launch)
            .await
            .expect_err("empty models list must fail readiness");
        assert!(
            matches!(&error, RuntimeError::ReadinessFailed { url, .. }
                if url.ends_with("/v1/models")),
            "got {error:?}"
        );
        assert_eq!(supervisor.state(), Some(SlotState::Failed));
        let pid = supervisor.slot().and_then(|s| s.pid).expect("pid recorded");
        assert!(pid_gone(pid).await, "readiness-failed child must be reaped");
        server.abort();
    }

    #[tokio::test]
    async fn readiness_garbage_models_body_fails() {
        let (base, server) = spawn_fake_upstream(FakeUpstreamConfig {
            models_body: "ok".to_string(),
            models_delay: Duration::ZERO,
            chat_body: CHAT_OK.to_string(),
        })
        .await;
        let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
        let launch = readiness_launch(&base, Duration::from_millis(700));
        let error = supervisor
            .start(launch)
            .await
            .expect_err("garbage models body must fail readiness");
        assert!(
            matches!(&error, RuntimeError::ReadinessFailed { .. }),
            "got {error:?}"
        );
        assert_eq!(supervisor.state(), Some(SlotState::Failed));
        server.abort();
    }

    #[tokio::test]
    async fn readiness_slow_but_correct_models_reach_running_via_warming() {
        // Slow-but-correct within budget => Running, and the
        // Warming transition is observable on the state sink
        // between Starting and Running (S-04).
        let (base, server) = spawn_fake_upstream(FakeUpstreamConfig {
            models_body: MODELS_OK.to_string(),
            models_delay: Duration::from_millis(400),
            chat_body: CHAT_OK.to_string(),
        })
        .await;
        let (state_tx, state_rx) = std::sync::mpsc::channel::<Slot>();
        let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
        let launch = readiness_launch(&base, Duration::from_secs(5)).with_state_tx(state_tx);
        supervisor
            .start(launch)
            .await
            .expect("slow models must pass");
        assert_eq!(supervisor.state(), Some(SlotState::Running));
        let mut states = Vec::new();
        while let Ok(snapshot) = state_rx.try_recv() {
            states.push(snapshot.state);
        }
        let warming = states.iter().position(|state| *state == SlotState::Warming);
        let running = states.iter().position(|state| *state == SlotState::Running);
        assert!(
            warming.is_some_and(|index| running.is_some_and(|end| index < end)),
            "expected Starting -> Warming -> Running, got {states:?}"
        );
        supervisor.stop().await.expect("stop");
        server.abort();
    }

    #[tokio::test]
    async fn sentinel_on_garbage_completion_fails_distinct_and_reaps() {
        let (base, server) = spawn_fake_upstream(FakeUpstreamConfig {
            models_body: MODELS_OK.to_string(),
            models_delay: Duration::ZERO,
            chat_body: CHAT_GARBAGE.to_string(),
        })
        .await;
        let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
        let launch = readiness_launch(&base, Duration::from_secs(5)).with_sentinel(true);
        let error = supervisor
            .start(launch)
            .await
            .expect_err("garbage sentinel completion must fail");
        assert!(
            matches!(&error, RuntimeError::SentinelFailed { .. }),
            "got {error:?} (must be distinct from ReadinessFailed)"
        );
        assert_eq!(supervisor.state(), Some(SlotState::Failed));
        let pid = supervisor.slot().and_then(|s| s.pid).expect("pid recorded");
        assert!(pid_gone(pid).await, "sentinel-failed child must be reaped");
        server.abort();
    }

    #[tokio::test]
    async fn sentinel_off_garbage_would_be_completion_still_running() {
        // Documented tradeoff (S-04): sentinel off (default) does
        // not probe completions at all — the same garbage chat
        // body is irrelevant and the slot runs.
        let (base, server) = spawn_fake_upstream(FakeUpstreamConfig {
            models_body: MODELS_OK.to_string(),
            models_delay: Duration::ZERO,
            chat_body: CHAT_GARBAGE.to_string(),
        })
        .await;
        let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
        let launch = readiness_launch(&base, Duration::from_secs(5));
        supervisor
            .start(launch)
            .await
            .expect("sentinel off must reach Running");
        assert_eq!(supervisor.state(), Some(SlotState::Running));
        supervisor.stop().await.expect("stop");
        server.abort();
    }

    #[tokio::test]
    async fn sentinel_on_coherent_completion_reaches_running() {
        let (base, server) = spawn_fake_upstream(FakeUpstreamConfig {
            models_body: MODELS_OK.to_string(),
            models_delay: Duration::ZERO,
            chat_body: CHAT_OK.to_string(),
        })
        .await;
        let mut supervisor = SlotSupervisor::new(Box::new(llama_cpp_adapter()));
        let launch = readiness_launch(&base, Duration::from_secs(5)).with_sentinel(true);
        supervisor
            .start(launch)
            .await
            .expect("coherent sentinel must pass");
        assert_eq!(supervisor.state(), Some(SlotState::Running));
        supervisor.stop().await.expect("stop");
        server.abort();
    }

    #[test]
    fn models_and_sentinel_parsers_are_defensive() {
        assert_eq!(models_first_id(MODELS_OK).as_deref(), Some("fixture-model"));
        assert_eq!(models_first_id(r#"{"data":[{}]}"#).as_deref(), Some(""));
        for body in [
            "ok",
            "",
            "{}",
            r#"{"data":[]}"#,
            r#"{"data":{}}"#,
            r#"[{"id":"x"}]"#,
            "{not json",
        ] {
            assert_eq!(
                models_first_id(body),
                None,
                "body {body:?} must not be ready"
            );
        }
        assert!(sentinel_coherent(CHAT_OK));
        assert!(sentinel_coherent(r#"{"choices":[{"text":"hi"}]}"#));
        assert!(sentinel_coherent(
            r#"{"choices":[{"message":{"content":[{"type":"text","text":"hi"}]}}]}"#
        ));
        for body in [
            CHAT_GARBAGE,
            r#"{"choices":[]}"#,
            r#"{"choices":[{"message":{"content":"  "}}]}"#,
            "not json",
            "{}",
        ] {
            assert!(!sentinel_coherent(body), "body {body:?} must be incoherent");
        }
        assert_eq!(
            upstream_origin("http://127.0.0.1:19000/v1/models"),
            "http://127.0.0.1:19000"
        );
        assert_eq!(
            upstream_origin("http://[::1]:8080/ready"),
            "http://[::1]:8080"
        );
        assert_eq!(upstream_origin("http://127.0.0.1:1"), "http://127.0.0.1:1");
    }

    #[test]
    fn merged_runner_path_prepends_runner_bin_and_preserves_inherited_bytes() {
        use std::os::unix::ffi::OsStrExt;

        let runner_bin = Path::new("/opt/strixd/runners/gufo/bin");
        assert_eq!(
            merged_runner_path(runner_bin, None),
            OsString::from("/opt/strixd/runners/gufo/bin")
        );
        assert_eq!(
            merged_runner_path(runner_bin, Some(OsStr::new(""))),
            OsString::from("/opt/strixd/runners/gufo/bin")
        );
        let inherited = OsStr::from_bytes(b"/usr/bin:/opt/\xffbin");
        let merged = merged_runner_path(runner_bin, Some(inherited));
        assert_eq!(
            merged.as_os_str().as_bytes(),
            b"/opt/strixd/runners/gufo/bin:/usr/bin:/opt/\xffbin"
        );
    }
}
