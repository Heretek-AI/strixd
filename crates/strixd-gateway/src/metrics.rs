//! Process-local gateway counters exposed on Prometheus `/metrics`.

use std::sync::atomic::{AtomicU64, Ordering};

/// Atomic request/stream/slot counters. Helpers keep increment
/// sites one-liners so metrics cannot drift from the response
/// lifecycle.
#[derive(Default)]
pub(crate) struct GatewayMetrics {
    pub requests_total: AtomicU64,
    pub requests_ok: AtomicU64,
    pub requests_failed: AtomicU64,
    pub requests_cancelled: AtomicU64,
    pub stream_heartbeats_total: AtomicU64,
    pub stream_backpressure_events_total: AtomicU64,
    pub stream_deferred_headers_total: AtomicU64,
    pub slot_stall_events_total: AtomicU64,
    pub slot_device_lost_total: AtomicU64,
}

/// Plain snapshot for Prometheus rendering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GatewayMetricsSnapshot {
    pub requests_total: u64,
    pub requests_ok: u64,
    pub requests_failed: u64,
    pub requests_cancelled: u64,
    pub stream_heartbeats_total: u64,
    pub stream_backpressure_events_total: u64,
    pub stream_deferred_headers_total: u64,
    pub slot_stall_events_total: u64,
    pub slot_device_lost_total: u64,
}

impl GatewayMetrics {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn snapshot(&self) -> GatewayMetricsSnapshot {
        GatewayMetricsSnapshot {
            requests_total: self.requests_total.load(Ordering::Relaxed),
            requests_ok: self.requests_ok.load(Ordering::Relaxed),
            requests_failed: self.requests_failed.load(Ordering::Relaxed),
            requests_cancelled: self.requests_cancelled.load(Ordering::Relaxed),
            stream_heartbeats_total: self.stream_heartbeats_total.load(Ordering::Relaxed),
            stream_backpressure_events_total: self
                .stream_backpressure_events_total
                .load(Ordering::Relaxed),
            stream_deferred_headers_total: self
                .stream_deferred_headers_total
                .load(Ordering::Relaxed),
            slot_stall_events_total: self.slot_stall_events_total.load(Ordering::Relaxed),
            slot_device_lost_total: self.slot_device_lost_total.load(Ordering::Relaxed),
        }
    }
}
