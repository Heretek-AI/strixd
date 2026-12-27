//! Single source of truth for `Slot` lifecycle time budgets (S-06).
//!
//! Every literal duration that bounds a `Slot` lifecycle phase —
//! spawn health wait, stop grace, reaping, upstream read-idle,
//! the watchdog probe, the opt-in sentinel — lives here exactly
//! once. Callers in `strixd-runtime`, `strixd-gateway`, and
//! `strixd-cli` import these constants; they never re-declare the
//! numbers. A parity test at the bottom of this module scans the
//! non-test sources of those crates and fails if a centralized
//! value is re-declared as a literal there.
//!
//! The derivation pattern follows Hal0's `slot_lifecycle_budget`
//! module (one budget module because the numbers drifted between
//! client and server); the values are strixd's own audited
//! numbers, centralized unchanged — Hal0's container numbers are
//! deliberately NOT imported.
//!
//! Boundary: crash-loop breaker policy (S-03) and the gateway
//! watchdog tick cadence (S-05) are NOT lifecycle budgets and stay
//! with their owners (the scheduler breaker constants, the
//! gateway `DEFAULT_WATCHDOG_INTERVAL`). This module owns the
//! time a `Slot` lifecycle operation itself may take, plus the
//! upstream HTTP client bounds that serve those operations.

use std::time::Duration;

/// Seconds a spawned `Engine` may take to answer its health URL.
pub const HEALTH_TIMEOUT_S: u64 = 300;
/// Health poll cadence while waiting within [`HEALTH_TIMEOUT`].
pub const HEALTH_INTERVAL_S: u64 = 1;
/// Grace between `SIGTERM` and `SIGKILL` when stopping a `Slot`.
pub const STOP_GRACE_S: u64 = 5;
/// Hard bound for reaping a signalled child after the grace.
pub const REAP_WAIT_S: u64 = 5;
/// Bound for draining log pumps to EOF after child exit.
pub const PUMP_DRAIN_TIMEOUT_S: u64 = 2;
/// Per-request timeout of the supervisor health client: one poll
/// must not wedge past its deadline on an accept-and-stall peer.
pub const HEALTH_REQUEST_TIMEOUT_S: u64 = 2;
/// Per-probe bound for watchdog health re-probes (S-05).
pub const WATCHDOG_PROBE_TIMEOUT_S: u64 = 2;
/// Bound for the single opt-in sentinel completion request (S-04).
pub const SENTINEL_TIMEOUT_S: u64 = 30;
/// Read-idle bound shared by the gateway upstream client and the
/// runtime fetch clients (downloader, registry manifest fetch).
pub const UPSTREAM_READ_IDLE_S: u64 = 30;
/// Connect bound for those upstream HTTP clients.
pub const UPSTREAM_CONNECT_TIMEOUT_S: u64 = 10;
/// Bound for one container-runtime terminate call (`stop`/`kill`)
/// issued by the supervisor during a `Slot` stop.
pub const TERMINATE_CALL_TIMEOUT_S: u64 = 10;
/// Bound for the native `kill` program call that delivers a signal.
pub const SIGNAL_CALL_TIMEOUT_S: u64 = 2;
/// Deferred stream-header delay (MB-05; `MBufo` 5s): how long a
/// stream request waits for upstream headers before the gateway
/// commits `200 text/event-stream` and emits heartbeats.
pub const STREAM_HEADERS_TIMEOUT_S: u64 = 5;

/// [`HEALTH_TIMEOUT_S`] as a [`Duration`].
pub const HEALTH_TIMEOUT: Duration = Duration::from_secs(HEALTH_TIMEOUT_S);
/// [`HEALTH_INTERVAL_S`] as a [`Duration`].
pub const HEALTH_INTERVAL: Duration = Duration::from_secs(HEALTH_INTERVAL_S);
/// [`STOP_GRACE_S`] as a [`Duration`].
pub const STOP_GRACE: Duration = Duration::from_secs(STOP_GRACE_S);
/// [`REAP_WAIT_S`] as a [`Duration`].
pub const REAP_WAIT: Duration = Duration::from_secs(REAP_WAIT_S);
/// [`PUMP_DRAIN_TIMEOUT_S`] as a [`Duration`].
pub const PUMP_DRAIN_TIMEOUT: Duration = Duration::from_secs(PUMP_DRAIN_TIMEOUT_S);
/// [`HEALTH_REQUEST_TIMEOUT_S`] as a [`Duration`].
pub const HEALTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(HEALTH_REQUEST_TIMEOUT_S);
/// [`WATCHDOG_PROBE_TIMEOUT_S`] as a [`Duration`].
pub const WATCHDOG_PROBE_TIMEOUT: Duration = Duration::from_secs(WATCHDOG_PROBE_TIMEOUT_S);
/// [`SENTINEL_TIMEOUT_S`] as a [`Duration`].
pub const SENTINEL_TIMEOUT: Duration = Duration::from_secs(SENTINEL_TIMEOUT_S);
/// [`UPSTREAM_READ_IDLE_S`] as a [`Duration`].
pub const UPSTREAM_READ_IDLE: Duration = Duration::from_secs(UPSTREAM_READ_IDLE_S);
/// [`UPSTREAM_CONNECT_TIMEOUT_S`] as a [`Duration`].
pub const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(UPSTREAM_CONNECT_TIMEOUT_S);
/// [`TERMINATE_CALL_TIMEOUT_S`] as a [`Duration`].
pub const TERMINATE_CALL_TIMEOUT: Duration = Duration::from_secs(TERMINATE_CALL_TIMEOUT_S);
/// [`SIGNAL_CALL_TIMEOUT_S`] as a [`Duration`].
pub const SIGNAL_CALL_TIMEOUT: Duration = Duration::from_secs(SIGNAL_CALL_TIMEOUT_S);
/// [`STREAM_HEADERS_TIMEOUT_S`] as a [`Duration`].
pub const STREAM_HEADERS_TIMEOUT: Duration = Duration::from_secs(STREAM_HEADERS_TIMEOUT_S);

/// Worst-case seconds one `Slot` load may take: the shared health
/// window (spawn poll, readiness probe) plus the opt-in sentinel's
/// own bound, which runs after readiness on its own clock (S-04).
pub const LOAD_BUDGET_S: u64 = HEALTH_TIMEOUT_S + SENTINEL_TIMEOUT_S;

/// Worst-case seconds one `Slot` unload may take: a terminate call
/// for `SIGTERM`, the stop grace, a terminate call for the
/// `SIGKILL` escalation, and the bounded reap. The terminate-call
/// bound is the container-runtime call worst case; the native
/// `kill` program call is strictly shorter.
pub const UNLOAD_BUDGET_S: u64 =
    TERMINATE_CALL_TIMEOUT_S + STOP_GRACE_S + TERMINATE_CALL_TIMEOUT_S + REAP_WAIT_S;

/// Pure derivation of a lifecycle caller's worst-case wait, in
/// seconds, for `loads` loads and `unloads` unloads performed in
/// series (the Hal0 `slot_lifecycle_timeout_s` pattern, with
/// strixd's own primitives): each load charges
/// [`LOAD_BUDGET_S`], each unload charges [`UNLOAD_BUDGET_S`].
/// Saturating, so extreme counts wrap-safe at `u64::MAX`.
#[must_use]
pub const fn lifecycle_timeout_s(loads: u64, unloads: u64) -> u64 {
    loads
        .saturating_mul(LOAD_BUDGET_S)
        .saturating_add(unloads.saturating_mul(UNLOAD_BUDGET_S))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn budget_values_match_audited_literals() {
        // The values centralized by S-06, pinned so a retune is a
        // deliberate edit here (and only here).
        assert_eq!(HEALTH_TIMEOUT_S, 300);
        assert_eq!(HEALTH_INTERVAL_S, 1);
        assert_eq!(STOP_GRACE_S, 5);
        assert_eq!(REAP_WAIT_S, 5);
        assert_eq!(PUMP_DRAIN_TIMEOUT_S, 2);
        assert_eq!(HEALTH_REQUEST_TIMEOUT_S, 2);
        assert_eq!(WATCHDOG_PROBE_TIMEOUT_S, 2);
        assert_eq!(SENTINEL_TIMEOUT_S, 30);
        assert_eq!(UPSTREAM_READ_IDLE_S, 30);
        assert_eq!(UPSTREAM_CONNECT_TIMEOUT_S, 10);
        assert_eq!(TERMINATE_CALL_TIMEOUT_S, 10);
        assert_eq!(SIGNAL_CALL_TIMEOUT_S, 2);
        assert_eq!(HEALTH_TIMEOUT, Duration::from_secs(300));
        assert_eq!(STOP_GRACE, Duration::from_secs(5));
        assert_eq!(REAP_WAIT, Duration::from_secs(5));
        assert_eq!(UPSTREAM_READ_IDLE, Duration::from_secs(30));
    }

    #[test]
    fn lifecycle_timeout_s_derives_from_primitives() {
        assert_eq!(LOAD_BUDGET_S, 330);
        assert_eq!(UNLOAD_BUDGET_S, 30);
        assert_eq!(lifecycle_timeout_s(0, 0), 0);
        assert_eq!(lifecycle_timeout_s(1, 0), 330);
        assert_eq!(lifecycle_timeout_s(0, 1), 30);
        assert_eq!(lifecycle_timeout_s(1, 1), 360);
        assert_eq!(lifecycle_timeout_s(2, 3), 750);
        assert_eq!(lifecycle_timeout_s(u64::MAX, u64::MAX), u64::MAX);
    }

    /// Parity scan (S-06): the audited lifecycle literals must not
    /// be re-declared in the non-test sources of the crates that
    /// consume this module. Scanned files are truncated at their
    /// first `#[cfg(test)]` marker, so test fixtures (short health
    /// timeouts, sleeps, deadlines) legitimately using durations
    /// are excluded by construction; this module itself is the
    /// one allowed home and is not scanned.
    ///
    /// Per-file pattern lists are precise: the scheduler keeps a
    /// scheduler-local 2-second control-reply bound for log
    /// queries, so the 2-second pattern is banned only in files
    /// with no remaining legitimate 2-second literal. The files
    /// below were audited (see `docs/NOTES.md`, S-06); the CLI
    /// carried no duration literals at all and is scanned so one
    /// cannot drift in unnoticed. Deliberately NOT scanned:
    /// `strixd-gateway/src/api.rs` (telemetry SSE cadence, not a
    /// `Slot` lifecycle bound) and the store/sysfs crates.
    #[test]
    fn lifecycle_literals_live_only_in_budget_module() {
        // (workspace-relative path, forbidden literal patterns)
        const SCANS: &[(&str, &[&str])] = &[
            (
                "crates/strixd-runtime/src/supervisor.rs",
                &[
                    "from_secs(300)",
                    "from_secs(30)",
                    "from_secs(1)",
                    "from_secs(5)",
                    "from_secs(10)",
                    "from_secs(2)",
                    "from_secs(35)",
                    "from_secs(40)",
                ],
            ),
            (
                "crates/strixd-runtime/src/scheduler.rs",
                &[
                    "from_secs(300)",
                    "from_secs(30)",
                    "from_secs(1)",
                    "from_secs(5)",
                    "from_secs(10)",
                    "from_secs(35)",
                    "from_secs(40)",
                ],
            ),
            (
                "crates/strixd-gateway/src/lib.rs",
                &[
                    "from_secs(300)",
                    "from_secs(30)",
                    "from_secs(1)",
                    "from_secs(5)",
                    "from_secs(10)",
                    "from_secs(2)",
                    "from_secs(35)",
                    "from_secs(40)",
                ],
            ),
            (
                "crates/strixd-cli/src/main.rs",
                &[
                    "from_secs(300)",
                    "from_secs(30)",
                    "from_secs(1)",
                    "from_secs(5)",
                    "from_secs(10)",
                    "from_secs(2)",
                    "from_secs(35)",
                    "from_secs(40)",
                ],
            ),
            (
                "crates/strixd-runtime/src/downloader.rs",
                &["from_secs(30)", "from_secs(10)", "from_secs(2)"],
            ),
            (
                "crates/strixd-runtime/src/registry.rs",
                &["from_secs(30)", "from_secs(10)", "from_secs(2)"],
            ),
        ];
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let workspace = manifest_dir
            .parent()
            .and_then(|crates| crates.parent())
            .expect("strixd-core manifest dir sits under the workspace crates dir");
        for (relative, forbidden) in SCANS {
            let path = workspace.join(relative);
            let metadata = fs::metadata(&path).unwrap_or_else(|error| {
                panic!("parity scan target {relative} unreadable: {error}")
            });
            assert!(
                metadata.is_file(),
                "parity scan target {relative} is not a file"
            );
            let source = fs::read_to_string(&path).unwrap_or_else(|error| {
                panic!("parity scan target {relative} unreadable: {error}")
            });
            let production = source
                .split("\n#[cfg(test)]")
                .next()
                .expect("source text splits at the test module");
            for pattern in *forbidden {
                assert!(
                    !production.contains(pattern),
                    "{relative} re-declares lifecycle literal `{pattern}`; \
                     use the matching constant from strixd_core::budget (S-06)"
                );
            }
        }
    }
}
