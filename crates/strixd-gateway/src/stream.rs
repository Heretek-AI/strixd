//! Gateway stream lifecycle helpers: SSE heartbeat keepalives,
//! bounded output budget, and deferred-header error framing.
//!
//! Adapted from `MBufo` `src/cli/serve/http_server.cpp` and
//! `text_generation_scheduler.hpp` (pinned
//! `235c2736e5a3eb2a1a9e14245f09733e7db81d3b`, MIT, Copyright (c)
//! 2026 gufo contributors): 15 s `: ping` heartbeat comments,
//! 5 s deferred stream headers, and bounded per-request output.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::StatusCode;
use futures_util::stream::{BoxStream, Stream, StreamExt};
use serde_json::json;
use tokio::sync::oneshot;
use tokio::time::Sleep;
use tracing::warn;

use crate::GatewayError;
use crate::liveness::{self, GatewayLiveness};
use crate::metrics::GatewayMetrics;

pub(crate) type ByteStreamItem = Result<Bytes, Box<dyn std::error::Error + Send + Sync>>;
pub(crate) type ByteStream = BoxStream<'static, ByteStreamItem>;

const SSE_HEARTBEAT_FRAME: &[u8] = b": ping\n\n";

struct HeartbeatState<S> {
    inner: Pin<Box<S>>,
    sleep: Pin<Box<Sleep>>,
    interval: Duration,
    done: bool,
    metrics: Option<Arc<GatewayMetrics>>,
}

struct BudgetState<S> {
    inner: Pin<Box<S>>,
    used: u64,
    max_bytes: u64,
    done: bool,
    metrics: Option<Arc<GatewayMetrics>>,
    slot_id: String,
}

/// Adds SSE `: ping` comments whenever the wrapped stream is idle
/// for `interval`. `interval == 0` disables heartbeats.
pub(crate) fn sse_heartbeat_stream<S>(
    stream: S,
    interval: Duration,
    metrics: Option<Arc<GatewayMetrics>>,
) -> ByteStream
where
    S: Stream<Item = ByteStreamItem> + Send + 'static,
{
    if interval.is_zero() {
        return Box::pin(stream);
    }
    let state = HeartbeatState {
        inner: Box::pin(stream),
        sleep: Box::pin(tokio::time::sleep(interval)),
        interval,
        done: false,
        metrics,
    };
    Box::pin(futures_util::stream::unfold(state, |mut st| async move {
        if st.done {
            return None;
        }
        tokio::select! {
            biased;
            item = st.inner.next() => match item {
                Some(item) => {
                    st.sleep
                        .as_mut()
                        .reset(tokio::time::Instant::now() + st.interval);
                    Some((item, st))
                }
                None => None,
            },
            () = st.sleep.as_mut() => {
                st.sleep
                    .as_mut()
                    .reset(tokio::time::Instant::now() + st.interval);
                if let Some(metrics) = &st.metrics {
                    metrics
                        .stream_heartbeats_total
                        .fetch_add(1, Ordering::Relaxed);
                }
                Some((Ok(Bytes::from_static(SSE_HEARTBEAT_FRAME)), st))
            }
        }
    }))
}

/// Enforces a per-response output byte ceiling. When exceeded the
/// stream yields one transport error and ends (dropping the
/// caller's guards, releasing the permit and slot mark). Zero
/// disables the ceiling.
pub(crate) fn output_budget_stream<S>(
    stream: S,
    max_bytes: u64,
    metrics: Option<Arc<GatewayMetrics>>,
    slot_id: &str,
) -> ByteStream
where
    S: Stream<Item = ByteStreamItem> + Send + 'static,
{
    if max_bytes == 0 {
        return Box::pin(stream);
    }
    let state = BudgetState {
        inner: Box::pin(stream),
        used: 0,
        max_bytes,
        done: false,
        metrics,
        slot_id: slot_id.to_string(),
    };
    Box::pin(futures_util::stream::unfold(state, |mut st| async move {
        if st.done {
            return None;
        }
        match st.inner.next().await {
            Some(Ok(bytes)) => {
                st.used = st.used.saturating_add(bytes.len() as u64);
                if st.used > st.max_bytes {
                    st.done = true;
                    if let Some(metrics) = &st.metrics {
                        metrics
                            .stream_backpressure_events_total
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    warn!(
                        slot_id = %st.slot_id,
                        output_bytes = st.used,
                        max_output_bytes = st.max_bytes,
                        "stream output budget exceeded; terminating response"
                    );
                    let error = std::io::Error::other(format!(
                        "stream output budget exceeded ({} > {} bytes)",
                        st.used, st.max_bytes
                    ));
                    return Some((Err(Box::new(error) as _), st));
                }
                Some((Ok(bytes), st))
            }
            Some(Err(error)) => Some((Err(error), st)),
            None => None,
        }
    }))
}

/// Wire dialect used for SSE error frames emitted after headers
/// have already been committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeferredErrorStyle {
    OpenAi,
    Anthropic,
}

impl DeferredErrorStyle {
    pub(crate) fn error_frame(self, message: &str) -> Bytes {
        match self {
            Self::OpenAi => {
                let value = json!({
                    "error": {
                        "message": message,
                        "type": "server_error",
                        "param": serde_json::Value::Null,
                        "code": "upstream_error",
                    }
                });
                Bytes::from(format!("data: {value}\n\n"))
            }
            Self::Anthropic => {
                let value = json!({
                    "type": "error",
                    "error": {"type": "api_error", "message": message}
                });
                Bytes::from(format!("event: error\ndata: {value}\n\n"))
            }
        }
    }
}

/// Streams an in-flight upstream response whose headers were
/// deferred behind SSE heartbeats. If the upstream returns a
/// non-success status or transport error after headers committed,
/// emits one protocol-appropriate SSE error frame and ends
/// without a clean terminal marker (`[DONE]` / `message_stop`).
pub(crate) fn deferred_sse_stream(
    pending: oneshot::Receiver<Result<reqwest::Response, GatewayError>>,
    style: DeferredErrorStyle,
    metrics: Option<Arc<GatewayMetrics>>,
    liveness_state: Option<(Arc<GatewayLiveness>, String)>,
) -> ByteStream {
    let (tx, rx) = tokio::sync::mpsc::channel::<ByteStreamItem>(8);
    tokio::spawn(async move {
        let result = tokio::select! {
            result = pending => result,
            () = tx.closed() => return,
        };
        let Ok(result) = result else {
            let _ = tx
                .send(Ok(style.error_frame("upstream request cancelled")))
                .await;
            return;
        };
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                let _ = tx
                    .send(Ok(style.error_frame(&format!("upstream error: {error}"))))
                    .await;
                return;
            }
        };
        let status = response.status();
        if !status.is_success() {
            if status == StatusCode::SERVICE_UNAVAILABLE
                && let Some((monitor, slot_id)) = liveness_state.as_ref()
                && let Ok(bytes) = response.bytes().await
                && liveness::body_indicates_device_lost(&bytes)
                && monitor.mark_device_lost(slot_id)
            {
                warn!(
                    slot_id = %slot_id,
                    "upstream reported device_lost after deferred stream headers"
                );
            }
            let _ = tx
                .send(Ok(style.error_frame(&format!(
                    "upstream returned HTTP {} after stream headers were committed",
                    status.as_u16()
                ))))
                .await;
            return;
        }
        let mut stream = response.bytes_stream();
        while let Some(item) = stream.next().await {
            let item = item
                .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { Box::new(error) });
            if tx.send(item).await.is_err() {
                // Client dropped the response body: drop the
                // upstream stream to cancel the engine request.
                break;
            }
        }
    });
    if let Some(metrics) = metrics {
        metrics
            .stream_deferred_headers_total
            .fetch_add(1, Ordering::Relaxed);
    }
    Box::pin(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use std::time::Duration;

    fn stream_of(items: Vec<ByteStreamItem>) -> impl Stream<Item = ByteStreamItem> {
        futures_util::stream::iter(items)
    }

    #[tokio::test]
    async fn heartbeat_emits_ping_while_idle_and_after_data() {
        let (tx, rx) = tokio::sync::mpsc::channel::<ByteStreamItem>(4);
        let raw = futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        let metrics = Arc::new(GatewayMetrics::new());
        let mut stream =
            sse_heartbeat_stream(raw, Duration::from_millis(25), Some(Arc::clone(&metrics)));
        let first = tokio::time::timeout(Duration::from_millis(200), stream.next())
            .await
            .expect("ping arrives")
            .expect("item")
            .expect("ok");
        assert_eq!(&first[..], SSE_HEARTBEAT_FRAME);
        tx.send(Ok(Bytes::from_static(b"data: x\n\n")))
            .await
            .unwrap();
        let data = stream.next().await.expect("data").expect("ok");
        assert_eq!(&data[..], b"data: x\n\n");
        drop(tx);
        assert!(stream.next().await.is_none());
        assert_eq!(metrics.snapshot().stream_heartbeats_total, 1);
    }

    #[tokio::test]
    async fn output_budget_terminates_when_exceeded_and_records_metric() {
        let metrics = Arc::new(GatewayMetrics::new());
        let mut stream = output_budget_stream(
            stream_of(vec![
                Ok(Bytes::from_static(b"1234")),
                Ok(Bytes::from_static(b"5678")),
            ]),
            6,
            Some(Arc::clone(&metrics)),
            "slot",
        );
        let first = stream.next().await.expect("first").expect("ok");
        assert_eq!(&first[..], b"1234");
        let second = stream.next().await.expect("error item");
        assert!(second.is_err(), "budget must terminate with error");
        assert!(stream.next().await.is_none());
        assert_eq!(metrics.snapshot().stream_backpressure_events_total, 1);
    }

    #[test]
    fn deferred_error_frames_match_dialect() {
        let openai = DeferredErrorStyle::OpenAi.error_frame("boom");
        let text = String::from_utf8_lossy(&openai);
        assert!(text.starts_with("data: {"), "{text}");
        assert!(!text.contains("[DONE]"));
        let anthropic = DeferredErrorStyle::Anthropic.error_frame("boom");
        let text = String::from_utf8_lossy(&anthropic);
        assert!(text.starts_with("event: error\ndata: {"), "{text}");
        assert!(!text.contains("message_stop"));
    }
}
