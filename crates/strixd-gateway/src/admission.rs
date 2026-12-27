//! Fair bounded per-Slot admission queue (S-30 + MB-05).
//!
//! Adapted from `MBufo` `src/core/admission_queue.hpp`
//! (`235c2736e5a3eb2a1a9e14245f09733e7db81d3b`, MIT, Copyright
//! (c) 2026 gufo contributors). This Rust port keeps the S-30
//! contract (per-Slot `max_inflight`, cancellation-safe waiter
//! cleanup, response-lifetime permits) and adds `MBufo`'s bounded
//! global/per-client queues, per-client round-robin fairness,
//! request deadlines, stable rejection reasons, and counters.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

/// Default global pending queue limit (serve default; `MBufo`
/// `--max-pending` 16).
pub(crate) const DEFAULT_MAX_PENDING: usize = 16;
/// Default per-client pending limit. `MBufo`'s serve CLI defaults
/// the per-client cap to `--max-pending` (16), not the header's
/// direct-construction default 4.
pub(crate) const DEFAULT_MAX_PENDING_PER_CLIENT: usize = 16;
/// Client id used for loopback / anonymous requests.
pub(crate) const ANONYMOUS_CLIENT: &str = "anonymous";

/// Admission queue policy. Zero disables the corresponding cap
/// (unbounded pending queue for that dimension).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionPolicy {
    /// Global pending admission-waiter cap (0 disables the cap).
    pub max_pending: usize,
    /// Per-client pending admission-waiter cap (0 disables the cap).
    pub max_pending_per_client: usize,
}

impl Default for AdmissionPolicy {
    fn default() -> Self {
        Self {
            max_pending: DEFAULT_MAX_PENDING,
            max_pending_per_client: DEFAULT_MAX_PENDING_PER_CLIENT,
        }
    }
}

/// Stable admission rejection taxonomy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdmissionRejection {
    /// Global pending queue is at `max_pending` -> HTTP 429
    /// `queue_full` (retryable).
    QueueFull,
    /// This client's pending bucket is at `max_pending_per_client`
    /// -> HTTP 429 `client_queue_full` (retryable).
    ClientQueueFull,
    /// The admission wait budget elapsed -> HTTP 503
    /// `admission_timeout` (S-30 legacy taxonomy, retryable).
    AdmissionTimeout,
    /// The per-request deadline elapsed while queued -> HTTP 408
    /// `deadline_exceeded` (non-retryable).
    DeadlineExceeded,
}

impl AdmissionRejection {
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::QueueFull => "queue_full",
            Self::ClientQueueFull => "client_queue_full",
            Self::AdmissionTimeout => "admission_timeout",
            Self::DeadlineExceeded => "deadline_exceeded",
        }
    }

    pub(crate) const fn http_status(self) -> axum::http::StatusCode {
        match self {
            Self::QueueFull | Self::ClientQueueFull => axum::http::StatusCode::TOO_MANY_REQUESTS,
            Self::AdmissionTimeout => axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Self::DeadlineExceeded => axum::http::StatusCode::REQUEST_TIMEOUT,
        }
    }

    pub(crate) const fn retry_after(self) -> Option<&'static str> {
        match self {
            Self::QueueFull | Self::ClientQueueFull | Self::AdmissionTimeout => Some("1"),
            Self::DeadlineExceeded => None,
        }
    }

    pub(crate) fn message(self, slot_id: &str) -> String {
        match self {
            Self::QueueFull => {
                format!("slot {slot_id} admission queue is full (queue_full); retry shortly")
            }
            Self::ClientQueueFull => {
                format!(
                    "slot {slot_id} per-client admission queue is full (client_queue_full); retry shortly"
                )
            }
            Self::AdmissionTimeout => {
                format!("slot {slot_id} admission timeout: max_inflight exhausted; retry shortly")
            }
            Self::DeadlineExceeded => {
                format!("slot {slot_id} request deadline exceeded while queued (deadline_exceeded)")
            }
        }
    }
}

/// One admission attempt. `deadline` is an absolute per-request
/// deadline; `timeout` is the S-30 admission wait budget.
pub(crate) struct AdmissionRequest {
    pub slot_id: String,
    pub max_inflight: Option<u32>,
    pub client: String,
    pub timeout: Duration,
    pub deadline: Option<Instant>,
    pub policy: AdmissionPolicy,
}

/// Result of an admission attempt. A granted permit must be held
/// for the whole response lifetime.
pub(crate) enum AdmissionOutcome {
    Granted(AdmissionPermit),
    Rejected(AdmissionRejection),
}

impl std::fmt::Debug for AdmissionOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Granted(_) => f.write_str("Granted"),
            Self::Rejected(reason) => f.debug_tuple("Rejected").field(reason).finish(),
        }
    }
}

/// Atomic admission counters exposed to `/metrics`.
#[derive(Default)]
struct AdmissionMetrics {
    queued_total: AtomicU64,
    admitted_total: AtomicU64,
    shed_queue_full: AtomicU64,
    shed_client_queue_full: AtomicU64,
    shed_admission_timeout: AtomicU64,
    shed_deadline_exceeded: AtomicU64,
}

/// Snapshot of admission counters for observability.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AdmissionMetricsSnapshot {
    pub queued_total: u64,
    pub admitted_total: u64,
    pub shed_queue_full: u64,
    pub shed_client_queue_full: u64,
    pub shed_admission_timeout: u64,
    pub shed_deadline_exceeded: u64,
    pub queue_depth: u64,
    pub running: u64,
}

impl AdmissionMetrics {
    fn snapshot(&self, queue_depth: u64, running: u64) -> AdmissionMetricsSnapshot {
        AdmissionMetricsSnapshot {
            queued_total: self.queued_total.load(Ordering::Relaxed),
            admitted_total: self.admitted_total.load(Ordering::Relaxed),
            shed_queue_full: self.shed_queue_full.load(Ordering::Relaxed),
            shed_client_queue_full: self.shed_client_queue_full.load(Ordering::Relaxed),
            shed_admission_timeout: self.shed_admission_timeout.load(Ordering::Relaxed),
            shed_deadline_exceeded: self.shed_deadline_exceeded.load(Ordering::Relaxed),
            queue_depth,
            running,
        }
    }

    fn record_rejection(&self, reason: AdmissionRejection) {
        let counter = match reason {
            AdmissionRejection::QueueFull => &self.shed_queue_full,
            AdmissionRejection::ClientQueueFull => &self.shed_client_queue_full,
            AdmissionRejection::AdmissionTimeout => &self.shed_admission_timeout,
            AdmissionRejection::DeadlineExceeded => &self.shed_deadline_exceeded,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// Per-Slot queue state: running permit count and non-empty
/// client buckets in round-robin order.
#[derive(Default)]
struct AdmissionSlot {
    running: u32,
    queued: usize,
    buckets: HashMap<String, VecDeque<Waiter>>,
    order: VecDeque<String>,
}

struct Waiter {
    id: u64,
    tx: oneshot::Sender<()>,
}

impl AdmissionSlot {
    fn client_depth(&self, client: &str) -> usize {
        self.buckets.get(client).map_or(0, VecDeque::len)
    }
}

/// Per-Slot admission registry shared across gateway clones.
pub(crate) struct SlotAdmission {
    slots: Mutex<HashMap<String, AdmissionSlot>>,
    next_waiter_id: AtomicU64,
    metrics: AdmissionMetrics,
}

/// One held admission permit. Dropping it releases the slot to
/// the next round-robin waiter (or frees the count). Unlimited
/// permits (`counted == false`) release as a no-op.
pub(crate) struct AdmissionPermit {
    registry: Arc<SlotAdmission>,
    slot_id: String,
    counted: bool,
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        if self.counted {
            self.registry.release(&self.slot_id);
        }
    }
}

impl SlotAdmission {
    pub(crate) fn new() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            next_waiter_id: AtomicU64::new(1),
            metrics: AdmissionMetrics::default(),
        }
    }

    fn lock_slots(&self) -> MutexGuard<'_, HashMap<String, AdmissionSlot>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn permit(self: &Arc<Self>, slot_id: &str, counted: bool) -> AdmissionPermit {
        AdmissionPermit {
            registry: Arc::clone(self),
            slot_id: slot_id.to_string(),
            counted,
        }
    }

    /// S-30 compatibility wrapper: anonymous client, default
    /// policy, admission wait timeout only. Returns `None` on any
    /// rejection. New callers use [`Self::admit`].
    #[cfg(test)]
    pub(crate) async fn acquire(
        self: &Arc<Self>,
        slot_id: &str,
        max_inflight: Option<u32>,
        timeout: Duration,
    ) -> Option<AdmissionPermit> {
        match self
            .admit(AdmissionRequest {
                slot_id: slot_id.to_string(),
                max_inflight,
                client: ANONYMOUS_CLIENT.to_string(),
                timeout,
                deadline: None,
                policy: AdmissionPolicy::default(),
            })
            .await
        {
            AdmissionOutcome::Granted(permit) => Some(permit),
            AdmissionOutcome::Rejected(_) => None,
        }
    }

    /// Fair bounded admission with round-robin per-client buckets,
    /// global/per-client queue caps, wait timeout and request
    /// deadline.
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn admit(self: &Arc<Self>, request: AdmissionRequest) -> AdmissionOutcome {
        let slot_id = request.slot_id.as_str();
        let client = if request.client.is_empty() {
            ANONYMOUS_CLIENT
        } else {
            request.client.as_str()
        };
        let Some(max) = request.max_inflight.filter(|max| *max > 0) else {
            if request.deadline.is_some_and(|d| Instant::now() >= d) {
                self.metrics
                    .record_rejection(AdmissionRejection::DeadlineExceeded);
                return AdmissionOutcome::Rejected(AdmissionRejection::DeadlineExceeded);
            }
            self.metrics.admitted_total.fetch_add(1, Ordering::Relaxed);
            return AdmissionOutcome::Granted(self.permit(slot_id, false));
        };
        let now = Instant::now();
        if request.deadline.is_some_and(|d| now >= d) {
            self.metrics
                .record_rejection(AdmissionRejection::DeadlineExceeded);
            return AdmissionOutcome::Rejected(AdmissionRejection::DeadlineExceeded);
        }
        let wait_deadline = if request.timeout.is_zero() {
            None
        } else {
            Some(now + request.timeout)
        };
        let effective_deadline = match (wait_deadline, request.deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let waiter_id = self.next_waiter_id.fetch_add(1, Ordering::Relaxed);
        let (tx, mut rx) = oneshot::channel::<()>();
        {
            let mut slots = self.lock_slots();
            let slot = slots.entry(slot_id.to_string()).or_default();
            if slot.queued == 0 && slot.running < max {
                slot.running += 1;
                self.metrics.admitted_total.fetch_add(1, Ordering::Relaxed);
                return AdmissionOutcome::Granted(self.permit(slot_id, true));
            }
            if request.policy.max_pending > 0 && slot.queued >= request.policy.max_pending {
                self.metrics.record_rejection(AdmissionRejection::QueueFull);
                return AdmissionOutcome::Rejected(AdmissionRejection::QueueFull);
            }
            if request.policy.max_pending_per_client > 0
                && slot.client_depth(client) >= request.policy.max_pending_per_client
            {
                self.metrics
                    .record_rejection(AdmissionRejection::ClientQueueFull);
                return AdmissionOutcome::Rejected(AdmissionRejection::ClientQueueFull);
            }
            if !slot.buckets.contains_key(client) {
                slot.order.push_back(client.to_string());
            }
            slot.buckets
                .entry(client.to_string())
                .or_default()
                .push_back(Waiter { id: waiter_id, tx });
            slot.queued += 1;
            self.metrics.queued_total.fetch_add(1, Ordering::Relaxed);
        }
        let mut cleanup = WaiterCleanup {
            admission: self.as_ref(),
            slot_id: slot_id.to_string(),
            client: client.to_string(),
            waiter_id,
            armed: true,
        };
        let timed_out = async {
            match effective_deadline {
                Some(deadline) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            granted = &mut rx => {
                cleanup.armed = false;
                if granted.is_ok() {
                    self.metrics.admitted_total.fetch_add(1, Ordering::Relaxed);
                    AdmissionOutcome::Granted(self.permit(slot_id, true))
                } else {
                    self.metrics.record_rejection(AdmissionRejection::AdmissionTimeout);
                    AdmissionOutcome::Rejected(AdmissionRejection::AdmissionTimeout)
                }
            }
            () = timed_out => {
                cleanup.armed = false;
                let mut slots = self.lock_slots();
                let removed = slots.get_mut(slot_id).is_some_and(|slot| {
                    remove_queued_waiter(slot, client, waiter_id)
                });
                if let Some(slot) = slots.get_mut(slot_id)
                    && removed
                {
                    slot.queued = slot.queued.saturating_sub(1);
                    remove_empty_bucket(slot, client);
                    let empty = slot.running == 0 && slot.queued == 0;
                    if empty {
                        slots.remove(slot_id);
                    }
                }
                if removed {
                    let expired_deadline = request
                        .deadline
                        .is_some_and(|deadline| Instant::now() >= deadline)
                        || effective_deadline.is_some_and(|deadline| {
                            Instant::now() >= deadline
                                && request.timeout.is_zero()
                        });
                    let reason = if expired_deadline && request.deadline.is_some() {
                        AdmissionRejection::DeadlineExceeded
                    } else {
                        AdmissionRejection::AdmissionTimeout
                    };
                    self.metrics.record_rejection(reason);
                    AdmissionOutcome::Rejected(reason)
                } else if slots.contains_key(slot_id) {
                    // The releaser popped and granted this waiter
                    // under the same lock (send is synchronous):
                    // the count already transferred.
                    self.metrics.admitted_total.fetch_add(1, Ordering::Relaxed);
                    AdmissionOutcome::Granted(self.permit(slot_id, true))
                } else {
                    self.metrics.record_rejection(AdmissionRejection::AdmissionTimeout);
                    AdmissionOutcome::Rejected(AdmissionRejection::AdmissionTimeout)
                }
            }
        }
    }

    /// Release one counted permit: hand the count to the next
    /// round-robin client waiter whose receiver is still alive,
    /// else free it.
    fn release(&self, slot_id: &str) {
        let mut slots = self.lock_slots();
        release_locked(&mut slots, slot_id);
    }

    pub(crate) fn metrics_snapshot(&self) -> AdmissionMetricsSnapshot {
        let slots = self.lock_slots();
        let queue_depth: u64 = slots.values().map(|slot| slot.queued as u64).sum();
        let running: u64 = slots.values().map(|slot| u64::from(slot.running)).sum();
        self.metrics.snapshot(queue_depth, running)
    }

    /// Per-slot `(running, queued)` snapshot for status/metrics.
    pub(crate) fn slot_snapshot(&self, slot_id: &str) -> (u32, usize) {
        let slots = self.lock_slots();
        slots
            .get(slot_id)
            .map_or((0, 0), |slot| (slot.running, slot.queued))
    }

    #[cfg(test)]
    pub(crate) fn queued_depth(&self, slot_id: &str) -> usize {
        let slots = self.lock_slots();
        slots.get(slot_id).map_or(0, |slot| slot.queued)
    }
}

fn remove_queued_waiter(slot: &mut AdmissionSlot, client: &str, waiter_id: u64) -> bool {
    let Some(bucket) = slot.buckets.get_mut(client) else {
        return false;
    };
    let Some(pos) = bucket.iter().position(|waiter| waiter.id == waiter_id) else {
        return false;
    };
    bucket.remove(pos);
    true
}

fn remove_empty_bucket(slot: &mut AdmissionSlot, client: &str) {
    if slot.buckets.get(client).is_some_and(VecDeque::is_empty) {
        slot.buckets.remove(client);
        slot.order.retain(|existing| existing != client);
    }
}

/// Release logic under an already-held registry lock. Transfers
/// the running count to the next live waiter in round-robin
/// client order, skipping dropped receivers.
fn release_locked(slots: &mut HashMap<String, AdmissionSlot>, slot_id: &str) {
    let Some(slot) = slots.get_mut(slot_id) else {
        return;
    };
    loop {
        let Some(client) = slot.order.pop_front() else {
            slot.running = slot.running.saturating_sub(1);
            if slot.running == 0 && slot.queued == 0 {
                slots.remove(slot_id);
            }
            return;
        };
        let mut granted = false;
        let mut bucket_empty = false;
        if let Some(bucket) = slot.buckets.get_mut(&client) {
            while let Some(waiter) = bucket.pop_front() {
                slot.queued = slot.queued.saturating_sub(1);
                if waiter.tx.send(()).is_ok() {
                    granted = true;
                    break;
                }
            }
            bucket_empty = bucket.is_empty();
        }
        if bucket_empty {
            slot.buckets.remove(&client);
        } else {
            slot.order.push_back(client);
        }
        if granted {
            return;
        }
    }
}

/// Cancellation cleanup for one queued waiter: if the admit
/// future is dropped while queued, remove the entry immediately;
/// if it was already granted (count transferred) but no permit
/// was constructed yet, hand the count onward exactly like a
/// permit drop, so capacity never leaks.
struct WaiterCleanup<'a> {
    admission: &'a SlotAdmission,
    slot_id: String,
    client: String,
    waiter_id: u64,
    armed: bool,
}

impl Drop for WaiterCleanup<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut slots = self.admission.lock_slots();
        let Some(slot) = slots.get_mut(&self.slot_id) else {
            return;
        };
        if remove_queued_waiter(slot, &self.client, self.waiter_id) {
            slot.queued = slot.queued.saturating_sub(1);
            remove_empty_bucket(slot, &self.client);
            if slot.running == 0 && slot.queued == 0 {
                slots.remove(&self.slot_id);
            }
        } else {
            release_locked(&mut slots, &self.slot_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct QueueFixture {
        registry: Arc<SlotAdmission>,
        policy: AdmissionPolicy,
    }

    impl QueueFixture {
        fn new(max_pending: usize, max_pending_per_client: usize) -> Self {
            Self {
                registry: Arc::new(SlotAdmission::new()),
                policy: AdmissionPolicy {
                    max_pending,
                    max_pending_per_client,
                },
            }
        }

        async fn admit(
            &self,
            slot: &str,
            max_inflight: u32,
            client: &str,
            timeout: Duration,
        ) -> AdmissionOutcome {
            self.registry
                .admit(AdmissionRequest {
                    slot_id: slot.to_string(),
                    max_inflight: Some(max_inflight),
                    client: client.to_string(),
                    timeout,
                    deadline: None,
                    policy: self.policy,
                })
                .await
        }
    }

    #[tokio::test]
    async fn per_client_cap_rejects_only_noisy_client() {
        let fixture = QueueFixture::new(8, 2);
        let registry = &fixture.registry;
        registry
            .lock_slots()
            .entry("slot".to_string())
            .or_default()
            .running = 1;
        let mut handles = Vec::new();
        for _ in 0..2 {
            let registry = Arc::clone(registry);
            handles.push(tokio::spawn(async move {
                registry
                    .admit(AdmissionRequest {
                        slot_id: "slot".to_string(),
                        max_inflight: Some(1),
                        client: "client-a".to_string(),
                        timeout: Duration::from_secs(5),
                        deadline: None,
                        policy: AdmissionPolicy {
                            max_pending: 8,
                            max_pending_per_client: 2,
                        },
                    })
                    .await
            }));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let third = fixture
            .admit("slot", 1, "client-a", Duration::from_secs(5))
            .await;
        assert!(matches!(
            third,
            AdmissionOutcome::Rejected(AdmissionRejection::ClientQueueFull)
        ));
        // Another client still enters its own bucket (noisy client
        // cannot consume the global queue or starve others).
        let other = Arc::clone(registry);
        let other_handle = tokio::spawn(async move {
            other
                .admit(AdmissionRequest {
                    slot_id: "slot".to_string(),
                    max_inflight: Some(1),
                    client: "client-b".to_string(),
                    timeout: Duration::from_millis(30),
                    deadline: None,
                    policy: AdmissionPolicy {
                        max_pending: 8,
                        max_pending_per_client: 2,
                    },
                })
                .await
        });
        let result = other_handle.await.unwrap();
        assert!(matches!(
            result,
            AdmissionOutcome::Rejected(AdmissionRejection::AdmissionTimeout)
        ));
        for handle in handles {
            handle.abort();
        }
    }

    #[tokio::test]
    async fn global_cap_rejects_new_clients() {
        let fixture = QueueFixture::new(2, 2);
        let registry = &fixture.registry;
        registry
            .lock_slots()
            .entry("slot".to_string())
            .or_default()
            .running = 1;
        let mut joins = Vec::new();
        for client in ["a", "b"] {
            let registry = Arc::clone(registry);
            joins.push(tokio::spawn(async move {
                registry
                    .admit(AdmissionRequest {
                        slot_id: "slot".to_string(),
                        max_inflight: Some(1),
                        client: client.to_string(),
                        timeout: Duration::from_secs(5),
                        deadline: None,
                        policy: AdmissionPolicy {
                            max_pending: 2,
                            max_pending_per_client: 2,
                        },
                    })
                    .await
            }));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let rejected = fixture.admit("slot", 1, "c", Duration::from_secs(5)).await;
        assert!(matches!(
            rejected,
            AdmissionOutcome::Rejected(AdmissionRejection::QueueFull)
        ));
        for join in joins {
            join.abort();
        }
    }

    #[tokio::test]
    async fn round_robin_alternates_clients() {
        let fixture = QueueFixture::new(8, 4);
        let registry = Arc::clone(&fixture.registry);
        registry
            .lock_slots()
            .entry("slot".to_string())
            .or_default()
            .running = 1;
        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let mut handles = Vec::new();
        for (client, label) in [("a", "a1"), ("a", "a2"), ("b", "b1")] {
            let registry = Arc::clone(&registry);
            let order = Arc::clone(&order);
            handles.push(tokio::spawn(async move {
                if let AdmissionOutcome::Granted(permit) = registry
                    .admit(AdmissionRequest {
                        slot_id: "slot".to_string(),
                        max_inflight: Some(1),
                        client: client.to_string(),
                        timeout: Duration::from_secs(5),
                        deadline: None,
                        policy: AdmissionPolicy {
                            max_pending: 8,
                            max_pending_per_client: 4,
                        },
                    })
                    .await
                {
                    order.lock().unwrap().push(label);
                    drop(permit);
                }
            }));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Release initial holder: expect a1, then b1, then a2.
        registry.release("slot");
        for _ in 0..50 {
            if order.lock().unwrap().len() == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(&*order.lock().unwrap(), &["a1", "b1", "a2"]);
        for handle in handles {
            handle.await.unwrap();
        }
    }

    #[tokio::test]
    async fn deadline_expires_with_408_and_no_permit_leak() {
        let fixture = QueueFixture::new(8, 8);
        let registry = &fixture.registry;
        registry
            .lock_slots()
            .entry("slot".to_string())
            .or_default()
            .running = 1;
        let deadline = Instant::now() + Duration::from_millis(40);
        let outcome = registry
            .admit(AdmissionRequest {
                slot_id: "slot".to_string(),
                max_inflight: Some(1),
                client: "a".to_string(),
                timeout: Duration::from_secs(5),
                deadline: Some(deadline),
                policy: AdmissionPolicy::default(),
            })
            .await;
        match outcome {
            AdmissionOutcome::Rejected(reason) => {
                assert_eq!(reason, AdmissionRejection::DeadlineExceeded);
                assert_eq!(reason.http_status().as_u16(), 408);
                assert_eq!(reason.code(), "deadline_exceeded");
                assert_eq!(reason.retry_after(), None);
            }
            AdmissionOutcome::Granted(_) => panic!("must reject"),
        }
        assert_eq!(registry.queued_depth("slot"), 0);
        assert_eq!(registry.slot_snapshot("slot"), (1, 0));
    }

    #[tokio::test]
    async fn metrics_count_queue_sheds() {
        let fixture = QueueFixture::new(1, 1);
        let registry = &fixture.registry;
        registry
            .lock_slots()
            .entry("slot".to_string())
            .or_default()
            .running = 1;
        let hold = tokio::spawn({
            let registry = Arc::clone(registry);
            async move {
                registry
                    .admit(AdmissionRequest {
                        slot_id: "slot".to_string(),
                        max_inflight: Some(1),
                        client: "a".to_string(),
                        timeout: Duration::from_millis(200),
                        deadline: None,
                        policy: AdmissionPolicy {
                            max_pending: 1,
                            max_pending_per_client: 1,
                        },
                    })
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let queue_full = registry
            .admit(AdmissionRequest {
                slot_id: "slot".to_string(),
                max_inflight: Some(1),
                client: "b".to_string(),
                timeout: Duration::from_millis(20),
                deadline: None,
                policy: AdmissionPolicy {
                    max_pending: 1,
                    max_pending_per_client: 1,
                },
            })
            .await;
        assert!(matches!(
            queue_full,
            AdmissionOutcome::Rejected(AdmissionRejection::QueueFull)
        ));
        let client_full = registry
            .admit(AdmissionRequest {
                slot_id: "slot".to_string(),
                max_inflight: Some(1),
                client: "a".to_string(),
                timeout: Duration::from_millis(20),
                deadline: None,
                policy: AdmissionPolicy {
                    max_pending: 4,
                    max_pending_per_client: 1,
                },
            })
            .await;
        assert!(matches!(
            client_full,
            AdmissionOutcome::Rejected(AdmissionRejection::ClientQueueFull)
        ));
        hold.abort();
        let snapshot = registry.metrics_snapshot();
        assert_eq!(snapshot.shed_queue_full, 1);
        assert_eq!(snapshot.shed_client_queue_full, 1);
        assert_eq!(snapshot.queued_total, 1);
    }
}
