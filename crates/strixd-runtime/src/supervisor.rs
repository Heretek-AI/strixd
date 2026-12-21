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
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use strixd_core::{Slot, SlotState};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::adapters::EngineAdapter;
use crate::error::RuntimeError;

/// Maximum number of log lines retained per `Slot`.
const LOG_RING_CAPACITY: usize = 500;
/// Hard bound for reaping a (`SIGKILL`-ed) child.
const REAP_TIMEOUT: Duration = Duration::from_secs(5);

/// Grace period between `SIGTERM` and `SIGKILL` in [`SlotSupervisor::stop`].
const STOP_GRACE: Duration = Duration::from_secs(5);
/// Poll interval while waiting for a signalled child to exit.
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Bound for draining log pumps to EOF after child exit.
const PUMP_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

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
}

impl SlotLaunch {
    /// A launch with a 300-second health timeout and 1-second poll
    /// interval (model loads are slow).
    #[must_use]
    pub fn new(slot: Slot, command: crate::adapters::LaunchCommand, health_url: String) -> Self {
        Self {
            slot,
            command,
            health_url,
            health_timeout: Duration::from_secs(300),
            health_interval: Duration::from_secs(1),
        }
    }

    /// Overrides the health-wait parameters.
    #[must_use]
    pub const fn with_health(mut self, timeout: Duration, interval: Duration) -> Self {
        self.health_timeout = timeout;
        self.health_interval = interval;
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
}

impl SlotSupervisor {
    /// Creates a supervisor for one `Slot` using `adapter` (kept for
    /// callers that pair command-building with supervision).
    #[must_use]
    pub fn new(adapter: Box<dyn EngineAdapter>) -> Self {
        Self {
            adapter,
            // Bounded per-poll (2s): an accept-and-stall peer must
            // not wedge health polling past its deadline. Fail fast
            // on build error rather than falling back unbounded.
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(2))
                .connect_timeout(Duration::from_secs(2))
                .build()
                .expect("health client build (bounded timeouts are required)"),
            child: None,
            slot: None,
            container_name: None,
            container_runtime: None,
            logs: Arc::new(Mutex::new(VecDeque::new())),
            pump_tasks: Vec::new(),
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
        let mut slot = launch.slot;
        slot.state = SlotState::Starting;
        slot.pid = None;
        self.slot = Some(slot);

        let mut command = Command::new(&launch.command.program);
        command
            .args(&launch.command.args)
            .envs(launch.command.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                self.set_state(SlotState::Failed);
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
                self.set_state(SlotState::Failed);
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
                    self.set_state(SlotState::Failed);
                    return Err(RuntimeError::TerminationUnconfirmed {
                        slot_id: self
                            .slot
                            .as_ref()
                            .map_or_else(String::new, |slot| slot.id.clone()),
                        detail: "health-timeout SIGKILL could not be confirmed".to_string(),
                    });
                }
                self.drain_pumps().await;
                self.set_state(SlotState::Failed);
                return Err(RuntimeError::HealthTimeout {
                    url: launch.health_url.clone(),
                    timeout_secs: launch.health_timeout.as_secs(),
                });
            }
            tokio::time::sleep(launch.health_interval).await;
        }
        self.set_state(SlotState::Running);
        Ok(())
    }

    /// Gracefully stops the child: `SIGTERM` (via the `kill`
    /// program), up to [`STOP_GRACE`] to exit, then `SIGKILL`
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
        self.set_state(SlotState::Stopping);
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
        self.set_state(SlotState::Stopped);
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

    /// `try_wait` without state changes; reaps the child on exit.
    fn poll_child(&mut self) -> Option<std::process::ExitStatus> {
        let status = self
            .child
            .as_mut()
            .and_then(|child| child.try_wait().ok().flatten());
        if status.is_some()
            && matches!(
                self.slot.as_ref().map(|slot| slot.state),
                Some(SlotState::Starting | SlotState::Running)
            )
        {
            self.set_state(SlotState::Failed);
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

    fn set_state(&mut self, state: SlotState) {
        if let Some(slot) = self.slot.as_mut() {
            slot.state = state;
            slot.last_used_at_unix_ms = now_unix_ms();
        }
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
/// the child exited within [`REAP_TIMEOUT`].
async fn wait_bounded(child: &mut Child) -> bool {
    tokio::time::timeout(REAP_TIMEOUT, child.wait())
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
async fn container_terminate(runtime: &str, name: &str, signal: &str) -> bool {
    let verb = if signal == "-KILL" { "kill" } else { "stop" };
    let run = Command::new(runtime)
        .args([verb, name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    tokio::time::timeout(Duration::from_secs(10), run)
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
    tokio::time::timeout(Duration::from_secs(2), run)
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
}
