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
use std::sync::atomic::{AtomicBool, Ordering};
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

/// Monotonic snapshot of one `Slot`'s retained log ring.
///
/// `lines` are oldest-first (at most [`LOG_RING_CAPACITY`] entries);
/// `next_seq` is the monotonic sequence number of the next line to be
/// appended (total lines ever pushed for this supervisor, never reset by
/// ring-trim or clear). A reader holding `next_seq` can detect appends
/// even after the ring length stops growing, and detect how far it fell
/// behind when the ring wraps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlotLogSnapshot {
    /// Retained lines, oldest first.
    pub lines: Vec<String>,
    /// Monotonic sequence number of the next line to be appended.
    pub next_seq: u64,
}

impl SlotLogSnapshot {
    /// Sequence number of `lines[0]` (`next_seq - lines.len()`).
    #[must_use]
    pub fn base_seq(&self) -> u64 {
        self.next_seq
            .saturating_sub(u64::try_from(self.lines.len()).unwrap_or(u64::MAX))
    }
}

/// Bounded log ring plus its monotonic append counter.
#[derive(Debug, Default)]
struct LogRing {
    lines: VecDeque<String>,
    next_seq: u64,
}

impl LogRing {
    fn push_line(&mut self, line: String) {
        self.lines.push_back(line);
        self.next_seq = self.next_seq.saturating_add(1);
        while self.lines.len() > LOG_RING_CAPACITY {
            self.lines.pop_front();
        }
    }

    fn clear_lines(&mut self) {
        // Keep `next_seq`: a reader must observe new lines after a
        // restart/clear as a gap rather than a rewind.
        self.lines.clear();
    }

    fn snapshot(&self) -> SlotLogSnapshot {
        SlotLogSnapshot {
            lines: self.lines.iter().cloned().collect(),
            next_seq: self.next_seq,
        }
    }
}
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
    /// Cooperative startup cancellation (#239): when set and latched,
    /// `start()` kills/reaps the spawned child and returns promptly
    /// instead of waiting out the health/readiness/sentinel budget.
    pub cancel: Option<Arc<AtomicBool>>,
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
            cancel: None,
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

    /// Installs a cooperative startup cancellation flag (#239).
    #[must_use]
    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    fn cancel_requested(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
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
    logs: Arc<Mutex<LogRing>>,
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
            logs: Arc::new(Mutex::new(LogRing::default())),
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
        self.log_snapshot().lines
    }

    /// Snapshot of the retained log ring with its monotonic sequence head.
    #[must_use]
    pub fn log_snapshot(&self) -> SlotLogSnapshot {
        lock_logs(&self.logs).snapshot()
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
        lock_logs(&self.logs).clear_lines();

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
        if launch.cancel_requested() {
            self.set_state(SlotState::Failed, false);
            return Err(RuntimeError::InvalidLaunch(
                "slot startup cancelled before spawn".to_string(),
            ));
        }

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
            if launch.cancel_requested() {
                return Err(self.fail_cancelled().await);
            }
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
            tokio::select! {
                () = wait_for_cancel(launch.cancel.clone()) => {}
                () = tokio::time::sleep(launch.health_interval) => {}
            }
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
            if launch.cancel_requested() {
                return Err(self.fail_cancelled().await);
            }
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
            tokio::select! {
                () = wait_for_cancel(launch.cancel.clone()) => {}
                () = tokio::time::sleep(launch.health_interval.min(remaining)) => {}
            }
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
        if launch.cancel_requested() {
            return Err(self.fail_cancelled().await);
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
        let outcome = tokio::select! {
            biased;
            () = wait_for_cancel(launch.cancel.clone()) => None,
            result = tokio::time::timeout(budget, send) => Some(result),
        };
        let Some(outcome) = outcome else {
            return Err(self.fail_cancelled().await);
        };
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

    async fn fail_cancelled(&mut self) -> RuntimeError {
        self.fail_after_spawn(RuntimeError::InvalidLaunch(
            "slot startup cancelled".to_string(),
        ))
        .await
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

impl Drop for SlotSupervisor {
    fn drop(&mut self) {
        // #239: a dropped supervisor must not leave its Engine child
        // running. `kill_on_drop(true)` already SIGKILLs the direct
        // child; for native launches also signal the whole process
        // group synchronously so grandchildren/helpers die too. For
        // container launches, best-effort remove the named container
        // before the run client is dropped.
        let Some(mut child) = self.child.take() else {
            return;
        };
        if child.try_wait().is_ok_and(|status| status.is_some()) {
            return;
        }
        if let Some(name) = self.container_name.clone() {
            if let Some(runtime) = self.container_runtime.clone() {
                let mut command = new_std_command(&runtime);
                apply_child_env_std(&mut command, None);
                let _ = command
                    .args(["rm", "-f", name.as_str()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            return;
        }
        if let Some(pid) = child.id() {
            let _ = kill_group_blocking(pid, "-KILL");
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

/// Resolves when `cancel` is latched; never resolves when `None`.
async fn wait_for_cancel(cancel: Option<Arc<AtomicBool>>) {
    match cancel {
        Some(flag) => {
            while !flag.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

fn lock_logs(logs: &Arc<Mutex<LogRing>>) -> std::sync::MutexGuard<'_, LogRing> {
    logs.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn spawn_pump<R>(reader: R, logs: Arc<Mutex<LogRing>>) -> JoinHandle<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            lock_logs(&logs).push_line(line);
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

/// Fallback `PATH` when the daemon environment has none (tini/minimal
/// service environments): engines still need coreutils and `/bin/sh`.
const DEFAULT_CHILD_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Daemon environment keys explicitly forwarded to Engine and
/// container-runtime children (#261). Everything else — including
/// gateway bearer credentials (`STRIXD_API_KEYS`, `STRIXD_UI_TOKEN`)
/// and unrelated host secrets — is withheld via `env_clear`.
const CHILD_ENV_ALLOWLIST: &[&str] = &[
    "LD_LIBRARY_PATH",
    "HOME",
    "TMPDIR",
    "TMP",
    "TEMP",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "ROCM_PATH",
    "HSA_OVERRIDE_GFX_VERSION",
    "HSA_ENABLE_SDMA",
    "HSA_XNACK",
    "ROCR_VISIBLE_DEVICES",
    "HIP_VISIBLE_DEVICES",
    "GPU_DEVICE_ORDINAL",
    "USER",
];

fn new_tokio_command(program: &str) -> Command {
    Command::new(program)
}

fn new_std_command(program: &str) -> std::process::Command {
    std::process::Command::new(program)
}

fn child_path(runner_bin_dir: Option<&Path>) -> OsString {
    let inherited = std::env::var_os("PATH").filter(|value| !value.is_empty());
    match runner_bin_dir.filter(|dir| dir.is_dir()) {
        Some(dir) => merged_runner_path(dir, inherited.as_deref().map(OsStr::new)),
        None => inherited.unwrap_or_else(|| OsString::from(DEFAULT_CHILD_PATH)),
    }
}

/// Minimal cleared environment for a child process: `PATH` (with the
/// packaged runner bin directory prepended for native launches) plus
/// the explicitly allowlisted runtime/ROCm variables observed in the
/// daemon environment.
fn minimal_child_env(runner_bin_dir: Option<&Path>) -> Vec<(OsString, OsString)> {
    let mut env = vec![(OsString::from("PATH"), child_path(runner_bin_dir))];
    for key in CHILD_ENV_ALLOWLIST {
        if let Some(value) = std::env::var_os(key).filter(|value| !value.is_empty()) {
            env.push((OsString::from(key), value));
        }
    }
    env
}

fn apply_child_env_tokio(
    command: &mut Command,
    runner_bin_dir: Option<&Path>,
    extra: &[(String, String)],
) {
    command.env_clear();
    command.envs(minimal_child_env(runner_bin_dir));
    command.envs(
        extra
            .iter()
            .map(|(key, value)| (OsString::from(key), OsString::from(value))),
    );
}

fn apply_child_env_std(command: &mut std::process::Command, runner_bin_dir: Option<&Path>) {
    command.env_clear();
    command.envs(minimal_child_env(runner_bin_dir));
}

fn kill_group_blocking(pid: u32, signal: &str) -> bool {
    let group = format!("-{pid}");
    let mut command = new_std_command("kill");
    apply_child_env_std(&mut command, None);
    command
        .args([signal, "--", &group])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Builds the child `Command`, resolving packaged native runner binaries under
/// `/opt/strixd/runners/<engine>/bin` and prepending that directory to `PATH`.
/// The daemon environment is cleared first (#261); only the minimal runtime
/// allowlist plus `launch.command.env` reach the child. The child runs in its
/// own process group and is killed on drop (#239).
fn build_spawn_command(launch: &SlotLaunch) -> Command {
    let native = launch.command.mode == strixd_core::ExecutionMode::Native;
    let runner_bin_dir = std::path::PathBuf::from("/opt/strixd/runners")
        .join(launch.slot.engine.as_str())
        .join("bin");
    let resolved_program = if native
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
    let mut command = new_tokio_command(&resolved_program);
    let runner_env_dir = (native && runner_bin_dir.is_dir()).then_some(runner_bin_dir.as_path());
    apply_child_env_tokio(&mut command, runner_env_dir, &launch.command.env);
    // Identity marker for boot-time orphan reconciliation (#239).
    command.env(
        crate::reconcile::SLOT_OWNER_ENV,
        format!("{}:{}", launch.slot.id, launch.slot.engine.as_str()),
    );
    command
        .args(&launch.command.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    command
}

async fn container_terminate(runtime: &str, name: &str, signal: &str) -> bool {
    let verb = if signal == "-KILL" { "kill" } else { "stop" };
    let mut command = new_tokio_command(runtime);
    apply_child_env_tokio(&mut command, None, &[]);
    let run = command
        .args([verb, name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    tokio::time::timeout(TERMINATE_CALL_TIMEOUT, run)
        .await
        .is_ok_and(|result| result.is_ok_and(|status| status.success()))
}

/// Best-effort bounded removal of a named container via the runtime
/// CLI (`podman|docker rm -f`), used by stale-slot orphan cleanup.
pub(crate) async fn container_remove(runtime: &str, name: &str) -> bool {
    let mut command = new_tokio_command(runtime);
    apply_child_env_tokio(&mut command, None, &[]);
    let run = command
        .args(["rm", "-f", name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    tokio::time::timeout(TERMINATE_CALL_TIMEOUT, run)
        .await
        .is_ok_and(|result| result.is_ok_and(|status| status.success()))
}

async fn send_signal_target(target: &str, signal: &str) -> bool {
    let mut command = new_tokio_command("kill");
    apply_child_env_tokio(&mut command, None, &[]);
    let run = command
        .args([signal, "--", target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    tokio::time::timeout(SIGNAL_CALL_TIMEOUT, run)
        .await
        .is_ok_and(|result| result.is_ok_and(|status| status.success()))
}

/// Sends `signal` (e.g. `-TERM`) to the native child's process group
/// (the child is its own group leader, `process_group(0)`; #239) via
/// the `kill` program. Returns whether the program reported success.
/// Bounded: a wedged `kill` binary must not hang shutdown paths forever.
pub(crate) async fn send_signal(pid: u32, signal: &str) -> bool {
    send_signal_target(&format!("-{pid}"), signal).await
}

/// Sends `signal` to one PID directly (legacy non-group-leader
/// orphans from older daemon builds).
pub(crate) async fn send_signal_pid(pid: u32, signal: &str) -> bool {
    send_signal_target(&pid.to_string(), signal).await
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests;
