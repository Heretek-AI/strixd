//! Gateway-side engine liveness state: sticky `device_lost` plus a
//! no-progress stall watchdog.
//!
//! Adapted from `MBufo` `src/cli/serve/text_generation_scheduler.cpp`
//! and `docs/server/security-and-lifecycle.md` (pinned
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b`, MIT, Copyright (c)
//! 2026 gufo contributors).
//!
//! `MBufo` distinguishes a permanently lost GPU context from a hung
//! device call: the former is a sticky `device_lost` state (503,
//! no `Retry-After`, process exits 75 to trigger restart), while
//! the latter is detected by a no-progress watchdog
//! (`--stall-timeout-ms`) that keeps `/health` green. strixd's
//! runtime `Slot.stalled` flag is observability-only (HTTP health
//! probe failures); this module adds gateway dispatch-gating state:
//!
//! * `device_lost` is sticky per Slot until an explicit unload /
//!   restart clears it; dispatch is refused pre-engine with 503
//!   `device_lost` and no `Retry-After`.
//! * `wedged` is inferred when at least one dispatched request is
//!   active for a Slot and no progress has been observed for
//!   `stall_timeout` (0 = disabled). Future dispatch to that Slot
//!   is refused with 503 `slot_unresponsive` + `Retry-After: 1`;
//!   the active stream's own S-33 idle/total bounds still apply.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;
use tracing::warn;

use crate::metrics::GatewayMetrics;

#[derive(Default)]
struct SlotLiveness {
    active: u32,
    last_progress: Option<Instant>,
    device_lost: bool,
    stall_reported: bool,
}

/// Serializable liveness view merged into slot status surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SlotLivenessSnapshot {
    pub active_requests: u32,
    pub device_lost: bool,
    pub wedged: bool,
    pub stalled_reported: bool,
}

pub(crate) struct GatewayLiveness {
    slots: Mutex<HashMap<String, SlotLiveness>>,
    stall_timeout: Duration,
    metrics: Arc<GatewayMetrics>,
}

impl GatewayLiveness {
    pub(crate) fn new(stall_timeout: Duration, metrics: Arc<GatewayMetrics>) -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            stall_timeout,
            metrics,
        }
    }

    fn lock_slots(&self) -> MutexGuard<'_, HashMap<String, SlotLiveness>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers the start of one dispatch on `slot_id`.
    pub(crate) fn begin(self: &Arc<Self>, slot_id: &str) -> ProgressGuard {
        let mut slots = self.lock_slots();
        let entry = slots.entry(slot_id.to_string()).or_default();
        entry.active = entry.active.saturating_add(1);
        entry.last_progress = Some(Instant::now());
        entry.stall_reported = false;
        ProgressGuard {
            monitor: Arc::clone(self),
            slot_id: slot_id.to_string(),
        }
    }

    fn progress(&self, slot_id: &str) {
        let mut slots = self.lock_slots();
        let entry = slots.entry(slot_id.to_string()).or_default();
        entry.last_progress = Some(Instant::now());
        entry.stall_reported = false;
    }

    fn end(&self, slot_id: &str) {
        let mut slots = self.lock_slots();
        if let Some(entry) = slots.get_mut(slot_id) {
            entry.active = entry.active.saturating_sub(1);
            if entry.active == 0 {
                entry.stall_reported = false;
                if !entry.device_lost {
                    slots.remove(slot_id);
                }
            }
        }
    }

    pub(crate) fn is_device_lost(&self, slot_id: &str) -> bool {
        self.lock_slots()
            .get(slot_id)
            .is_some_and(|entry| entry.device_lost)
    }

    /// Marks `slot_id` permanently device-lost; returns `true` only
    /// on the transition so callers can log/alert once.
    pub(crate) fn mark_device_lost(&self, slot_id: &str) -> bool {
        let mut slots = self.lock_slots();
        let entry = slots.entry(slot_id.to_string()).or_default();
        if entry.device_lost {
            return false;
        }
        entry.device_lost = true;
        self.metrics
            .slot_device_lost_total
            .fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Clears all liveness state for a Slot (explicit unload or
    /// fresh slot identity).
    pub(crate) fn clear_slot(&self, slot_id: &str) {
        self.lock_slots().remove(slot_id);
    }

    fn view(&self, slot_id: &str) -> SlotLivenessSnapshot {
        let now = Instant::now();
        let mut slots = self.lock_slots();
        let Some(entry) = slots.get_mut(slot_id) else {
            return SlotLivenessSnapshot {
                active_requests: 0,
                device_lost: false,
                wedged: false,
                stalled_reported: false,
            };
        };
        let wedged = Self::wedged_for(entry, self.stall_timeout, now);
        if wedged && !entry.stall_reported && !entry.device_lost {
            entry.stall_reported = true;
            self.metrics
                .slot_stall_events_total
                .fetch_add(1, Ordering::Relaxed);
            warn!(
                slot_id = %slot_id,
                active_requests = entry.active,
                stall_timeout_ms = self.stall_timeout.as_millis(),
                "slot made no dispatch progress within stall watchdog window; marked wedged"
            );
        }
        SlotLivenessSnapshot {
            active_requests: entry.active,
            device_lost: entry.device_lost,
            wedged,
            stalled_reported: entry.stall_reported,
        }
    }

    fn wedged_for(entry: &SlotLiveness, stall_timeout: Duration, now: Instant) -> bool {
        if stall_timeout.is_zero() || entry.device_lost || entry.active == 0 {
            return false;
        }
        entry
            .last_progress
            .is_some_and(|last| now.saturating_duration_since(last) >= stall_timeout)
    }

    /// Current liveness view; also records/logs the one-time stall
    /// event when the watchdog threshold is crossed.
    pub(crate) fn slot_view(&self, slot_id: &str) -> SlotLivenessSnapshot {
        self.view(slot_id)
    }

    pub(crate) fn is_wedged(&self, slot_id: &str) -> bool {
        self.view(slot_id).wedged
    }
}

/// Handle for one active dispatch; updates last-progress on each
/// upstream chunk and clears the active count on drop.
pub(crate) struct ProgressGuard {
    monitor: Arc<GatewayLiveness>,
    slot_id: String,
}

impl ProgressGuard {
    pub(crate) fn note_progress(&self) {
        self.monitor.progress(&self.slot_id);
    }
}

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        self.monitor.end(&self.slot_id);
    }
}

/// Whether an upstream 503 body describes a lost GPU context.
pub(crate) fn body_indicates_device_lost(bytes: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    let mut fields = Vec::new();
    for pointer in [
        "/error/code",
        "/error/type",
        "/error/message",
        "/message",
        "/detail",
        "/status",
        "/code",
    ] {
        if let Some(text) = value.pointer(pointer).and_then(Value::as_str) {
            fields.push(text.to_ascii_lowercase());
        }
    }
    fields.iter().any(|field| {
        field.contains("device_lost")
            || field.contains("device lost")
            || field.contains("gpu context lost")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_lost_is_sticky_and_clears_on_explicit_reset() {
        let metrics = Arc::new(GatewayMetrics::new());
        let monitor = Arc::new(GatewayLiveness::new(Duration::from_millis(50), metrics));
        assert!(monitor.mark_device_lost("slot-a"));
        assert!(
            !monitor.mark_device_lost("slot-a"),
            "sticky transition once"
        );
        assert!(monitor.is_device_lost("slot-a"));
        assert!(!monitor.is_wedged("slot-a"), "lost is distinct from wedged");
        let guard = monitor.begin("slot-a");
        guard.note_progress();
        drop(guard);
        assert!(
            monitor.is_device_lost("slot-a"),
            "still sticky after stream end"
        );
        monitor.clear_slot("slot-a");
        assert!(!monitor.is_device_lost("slot-a"));
    }

    #[test]
    fn no_progress_wedge_is_detected_and_resets_with_progress() {
        let metrics = Arc::new(GatewayMetrics::new());
        let monitor = Arc::new(GatewayLiveness::new(Duration::from_millis(30), metrics));
        let guard = monitor.begin("slot-a");
        assert!(!monitor.is_wedged("slot-a"));
        std::thread::sleep(Duration::from_millis(60));
        assert!(monitor.is_wedged("slot-a"));
        assert!(monitor.slot_view("slot-a").stalled_reported);
        guard.note_progress();
        assert!(!monitor.is_wedged("slot-a"));
        drop(guard);
        assert!(!monitor.is_wedged("slot-a"), "idle slot is never wedged");
    }

    #[test]
    fn stall_watchdog_disabled_by_default() {
        let metrics = Arc::new(GatewayMetrics::new());
        let monitor = Arc::new(GatewayLiveness::new(Duration::ZERO, metrics));
        let _guard = monitor.begin("slot-a");
        std::thread::sleep(Duration::from_millis(20));
        assert!(!monitor.is_wedged("slot-a"));
    }

    #[test]
    fn detects_device_lost_upstream_bodies() {
        assert!(body_indicates_device_lost(
            br#"{"error":{"code":"device_lost","message":"GPU context lost; restart required"}}"#
        ));
        assert!(body_indicates_device_lost(
            br#"{"error":{"message":"GPU context lost"}}"#
        ));
        assert!(!body_indicates_device_lost(
            br#"{"error":{"code":"backend_unavailable","message":"warming up"}}"#
        ));
        assert!(!body_indicates_device_lost(b"not json"));
    }
}
