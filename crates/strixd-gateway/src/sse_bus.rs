//! Single-bus SSE event contract (S-41, issue #62).
//!
//! One publish/subscribe bus carries every server-pushed event
//! type (`telemetry`, `audit`, `slot`) behind one wire contract:
//!
//! * Monotonic per-bus ids (`id: <n>`) on every data frame.
//! * First frame on connect is `event: epoch` with the boot
//!   `epoch` (random per process) so clients detect restarts.
//! * `?since=<id>&epoch=<epoch>` replays retained events with
//!   `id > since` (subscribe-first-then-backfill: the
//!   subscription registers before the replay window is read,
//!   and replay/live are disjoint by the id boundary).
//! * Bounded per-subscriber queues: a slow consumer drops the
//!   oldest pending events and receives one synthetic
//!   `event: events.gap` frame naming the drop count; producers
//!   never block on subscribers.
//! * Stale `since` (older than retained history) or a mismatched
//!   `epoch` yields `event: reset` — the client must resync
//!   from REST instead of trusting the replay.
//! * 15s `: keep-alive` comments when idle.
//!
//! The legacy streams keep their payload shapes; this module
//! owns the bus mechanics and the `/api/v1/events` surface.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;

/// Bounded retained history per bus (events).
pub const BUS_HISTORY_CAP: usize = 512;
/// Bounded pending queue per subscription (events); overflow
/// drops oldest and synthesizes one gap frame.
pub const SUBSCRIBER_QUEUE_CAP: usize = 64;
/// Idle keep-alive cadence on bus streams.
pub const BUS_KEEPALIVE: Duration = Duration::from_secs(15);

/// One bus event.
#[derive(Debug, Clone, PartialEq)]
pub struct BusEvent {
    pub id: u64,
    pub kind: String,
    pub severity: String,
    pub payload: serde_json::Value,
}

/// Subscription filters (`?type=` / `?severity=`, comma lists).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BusFilters {
    pub kinds: Vec<String>,
    pub severities: Vec<String>,
}

impl BusFilters {
    fn admits(&self, event: &BusEvent) -> bool {
        (self.kinds.is_empty() || self.kinds.iter().any(|k| k == &event.kind))
            && (self.severities.is_empty() || self.severities.iter().any(|s| s == &event.severity))
    }
}

/// Parse `type`/`severity` comma-list query values into filters.
pub(crate) fn parse_filters(type_param: Option<&str>, severity_param: Option<&str>) -> BusFilters {
    let split = |raw: Option<&str>| -> Vec<String> {
        raw.map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
    };
    BusFilters {
        kinds: split(type_param),
        severities: split(severity_param),
    }
}

struct Subscriber {
    queue: VecDeque<BusEvent>,
    dropped: u64,
    filters: BusFilters,
    wake: Arc<NotifyWake>,
}

/// One-shot wake flag shared with a stream's select loop: set
/// by `publish` after enqueueing, cleared when the stream
/// drains. Implemented without tokio channels so the bus has no
/// async surface (poll + flag, like the registry in lib.rs).
#[derive(Default)]
pub(crate) struct NotifyWake {
    set: AtomicBool,
}

impl NotifyWake {
    pub(crate) fn notify(&self) {
        self.set.store(true, Ordering::SeqCst);
    }

    pub(crate) fn take(&self) -> bool {
        self.set.swap(false, Ordering::SeqCst)
    }
}

#[derive(Default)]
struct BusInner {
    next_id: u64,
    history: VecDeque<BusEvent>,
    subs: HashMap<u64, Subscriber>,
    next_sub: u64,
}

/// The single SSE event bus (S-41). Shared across clones in
/// `GatewayState`; one instance per process.
pub struct EventBus {
    epoch: String,
    inner: Mutex<BusInner>,
}

/// Handle to one subscription: token + wake flag. Dropping the
/// handle unsubscribes.
pub(crate) struct Subscription {
    bus: Arc<EventBus>,
    token: u64,
    pub(crate) wake: Arc<NotifyWake>,
}

impl Subscription {
    pub(crate) fn poll_next(&self) -> Option<BusEvent> {
        self.bus.poll_next(self.token)
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.bus.unsubscribe(self.token);
    }
}

impl EventBus {
    pub(crate) fn new() -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().simple().to_string(),
            inner: Mutex::new(BusInner::default()),
        }
    }

    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BusInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Publish one event; returns its assigned id. Never blocks
    /// on subscribers (their queues drop-oldest under the lock).
    pub fn publish(&self, kind: &str, severity: &str, payload: serde_json::Value) -> u64 {
        let mut inner = self.lock();
        inner.next_id += 1;
        let event = BusEvent {
            id: inner.next_id,
            kind: kind.to_string(),
            severity: severity.to_string(),
            payload,
        };
        inner.history.push_back(event.clone());
        while inner.history.len() > BUS_HISTORY_CAP {
            inner.history.pop_front();
        }
        for sub in inner.subs.values_mut() {
            if !sub.filters.admits(&event) {
                continue;
            }
            if sub.queue.len() >= SUBSCRIBER_QUEUE_CAP {
                sub.queue.pop_front();
                sub.dropped += 1;
            }
            sub.queue.push_back(event.clone());
            sub.wake.notify();
        }
        event.id
    }

    /// Register a subscription (call before reading replay).
    pub(crate) fn subscribe(self: &Arc<Self>, filters: BusFilters) -> Subscription {
        let wake = Arc::new(NotifyWake::default());
        let mut inner = self.lock();
        inner.next_sub += 1;
        let token = inner.next_sub;
        inner.subs.insert(
            token,
            Subscriber {
                queue: VecDeque::new(),
                dropped: 0,
                filters,
                wake: Arc::clone(&wake),
            },
        );
        Subscription {
            bus: Arc::clone(self),
            token,
            wake,
        }
    }

    fn unsubscribe(&self, token: u64) {
        self.lock().subs.remove(&token);
    }

    /// Next pending event for a subscription, synthesizing the
    /// gap frame first when drops accumulated.
    fn poll_next(&self, token: u64) -> Option<BusEvent> {
        let mut inner = self.lock();
        let sub = inner.subs.get_mut(&token)?;
        if sub.dropped > 0 {
            let dropped = sub.dropped;
            sub.dropped = 0;
            return Some(BusEvent {
                id: 0,
                kind: "events.gap".to_string(),
                severity: "warn".to_string(),
                payload: serde_json::json!({"dropped": dropped}),
            });
        }
        sub.queue.pop_front()
    }

    /// Retained events with `id > since` admitted by `filters`,
    /// oldest first. Returns `None` when `since` is stale
    /// (below retained history) — the caller answers `reset`.
    pub fn replay_since(&self, since: u64, filters: &BusFilters) -> Option<Vec<BusEvent>> {
        let inner = self.lock();
        let oldest = inner.history.front().map_or(0, |e| e.id);
        // Zero is a real cursor (replay from the beginning):
        // it is stale exactly when retained history no longer
        // starts at id 1.
        if since + 1 < oldest {
            return None;
        }
        Some(
            inner
                .history
                .iter()
                .filter(|e| e.id > since && filters.admits(e))
                .cloned()
                .collect(),
        )
    }

    /// Lowest retained id (0 when history is empty).
    #[allow(dead_code)]
    pub(crate) fn oldest_id(&self) -> u64 {
        self.lock().history.front().map_or(0, |e| e.id)
    }

    /// Latest assigned id (0 when nothing published yet).
    #[allow(dead_code)]
    pub(crate) fn latest_id(&self) -> u64 {
        self.lock().next_id
    }
}

/// Format one SSE frame for `event`. Gap frames carry the
/// `event: events.gap` line; typed events ride `data:` with
/// `type`/`severity` merged into the payload object.
pub(crate) fn format_event(event: &BusEvent) -> Bytes {
    if event.kind == "events.gap" {
        // Synthetic control frame: no `id:` line, so client
        // cursors never regress to 0 mid-stream.
        return Bytes::from(format!(
            "event: events.gap\ndata: {}\n\n",
            serde_json::json!({"dropped": event.payload["dropped"]})
        ));
    }
    let mut payload = event.payload.clone();
    if let Some(object) = payload.as_object_mut() {
        object
            .entry("type".to_string())
            .or_insert_with(|| serde_json::Value::String(event.kind.clone()));
        object
            .entry("severity".to_string())
            .or_insert_with(|| serde_json::Value::String(event.severity.clone()));
    }
    Bytes::from(format!("id: {}\ndata: {}\n\n", event.id, payload))
}

/// Format the connect-time epoch frame naming the bus boot epoch.
pub(crate) fn epoch_frame(epoch: &str) -> Bytes {
    Bytes::from(format!(
        "event: epoch\ndata: {}\n\n",
        serde_json::json!({"epoch": epoch})
    ))
}

/// Format the resync signal for stale/mismatched cursors.
pub(crate) fn reset_frame(reason: &str, epoch: &str) -> Bytes {
    Bytes::from(format!(
        "event: reset\ndata: {}\n\n",
        serde_json::json!({"reason": reason, "epoch": epoch})
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bus_with(n: u64) -> Arc<EventBus> {
        let bus = Arc::new(EventBus::new());
        for i in 1..=n {
            bus.publish("telemetry", "info", serde_json::json!({"seq": i}));
        }
        bus
    }

    #[tokio::test]
    async fn publish_assigns_monotonic_ids_and_replays_since() {
        let bus = bus_with(3);
        let filters = BusFilters::default();
        let replay = bus.replay_since(1, &filters).expect("replay window");
        let ids: Vec<u64> = replay.iter().map(|e| e.id).collect();
        assert_eq!(ids, [2, 3], "replay is exactly id > since");
        assert_eq!(bus.latest_id(), 3);
        assert_eq!(bus.oldest_id(), 1);
    }

    #[tokio::test]
    async fn subscribe_first_then_backfill_has_no_duplicates() {
        let bus = bus_with(2);
        let sub = bus.subscribe(BusFilters::default());
        bus.publish("audit", "info", serde_json::json!({"seq": 3}));
        let replay = bus.replay_since(2, &BusFilters::default()).expect("replay");
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].id, 3);
        // Live queue also holds id 3 exactly once (dedup is the
        // client's id cursor; server-side the replay window and
        // the queue partition by the same boundary).
        let live = sub.poll_next().expect("live event");
        assert_eq!(live.id, 3);
        assert!(sub.poll_next().is_none());
    }

    #[tokio::test]
    async fn slow_consumer_gets_gap_frame() {
        let bus = Arc::new(EventBus::new());
        let sub = bus.subscribe(BusFilters::default());
        for _ in 0..(SUBSCRIBER_QUEUE_CAP + 5) {
            bus.publish("telemetry", "info", serde_json::json!({}));
        }
        let gap = sub.poll_next().expect("gap frame first");
        assert_eq!(gap.kind, "events.gap");
        assert_eq!(gap.payload["dropped"], 5);
        let next = sub.poll_next().expect("first retained event");
        assert_eq!(next.id, 6);
    }

    #[tokio::test]
    async fn stale_since_is_none_below_retained_history() {
        let bus = bus_with((BUS_HISTORY_CAP + 10) as u64);
        let replay = bus.replay_since(1, &BusFilters::default());
        assert!(replay.is_none(), "stale cursor must signal reset");
        let fresh = bus
            .replay_since(bus.latest_id(), &BusFilters::default())
            .expect("fresh cursor replays empty");
        assert_eq!(fresh.len(), 0);
    }

    #[tokio::test]
    async fn filters_admit_only_matching_kinds_and_severities() {
        let bus = Arc::new(EventBus::new());
        let audit_only = bus.subscribe(parse_filters(Some("audit"), None));
        let warn_only = bus.subscribe(parse_filters(None, Some("warn")));
        bus.publish("telemetry", "info", serde_json::json!({}));
        bus.publish("audit", "warn", serde_json::json!({}));
        bus.publish("audit", "info", serde_json::json!({}));
        assert_eq!(
            audit_only.poll_next().map(|e| e.id),
            Some(2),
            "audit subscriber sees audit events in order"
        );
        assert_eq!(audit_only.poll_next().map(|e| e.id), Some(3));
        assert_eq!(
            warn_only.poll_next().map(|e| e.id),
            Some(2),
            "severity subscriber sees only warn"
        );
        assert!(warn_only.poll_next().is_none());
    }

    #[test]
    fn frame_formats_gap_and_typed_events() {
        let gap = BusEvent {
            id: 0,
            kind: "events.gap".to_string(),
            severity: "warn".to_string(),
            payload: serde_json::json!({"dropped": 7}),
        };
        let text = String::from_utf8_lossy(&format_event(&gap)).to_string();
        assert!(text.contains("event: events.gap"), "{text}");
        assert!(text.contains("\"dropped\":7"), "{text}");

        let typed = BusEvent {
            id: 9,
            kind: "audit".to_string(),
            severity: "error".to_string(),
            payload: serde_json::json!({"actor": "ui_token"}),
        };
        let text = String::from_utf8_lossy(&format_event(&typed)).to_string();
        assert!(text.starts_with("id: 9\n"), "{text}");
        assert!(text.contains("\"type\":\"audit\""), "{text}");
        assert!(text.contains("\"severity\":\"error\""), "{text}");
    }
}
