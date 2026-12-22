//! Pull mode: bounded in-memory ring of OTLP/JSON batches, served on a
//! loopback-only, bearer-token protected HTTP endpoint.
//!
//! `GET /v1/telemetry?cursor=N&max=M` returns batches with `seq >= N`.
//! Asking with cursor `N` also acknowledges (and frees) every batch `< N`.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::config::Secret;

struct Entry {
    seq: u64,
    signal: &'static str,
    json: String,
}

#[derive(Default)]
struct RingState {
    entries: VecDeque<Entry>,
    bytes: usize,
    next_seq: u64,
    dropped: u64,
    /// Highest cursor the client acknowledged.
    acked: u64,
}

pub struct Ring {
    cap: usize,
    st: Mutex<RingState>,
}

#[derive(Serialize)]
pub struct BatchOut {
    pub seq: u64,
    pub signal: &'static str,
    pub payload: Box<RawValue>,
}

#[derive(Serialize)]
pub struct FetchOut {
    pub next_cursor: u64,
    pub dropped: u64,
    pub pending: usize,
    pub batches: Vec<BatchOut>,
}

impl Ring {
    pub fn new(cap: usize) -> Self {
        Ring {
            cap,
            st: Mutex::new(RingState::default()),
        }
    }

    pub fn push(&self, signal: &'static str, json: String) {
        let mut st = self.st.lock().unwrap();
        let seq = st.next_seq;
        st.next_seq += 1;
        st.bytes += json.len();
        st.entries.push_back(Entry { seq, signal, json });
        while st.bytes > self.cap {
            match st.entries.pop_front() {
                Some(e) => {
                    st.bytes -= e.json.len();
                    st.dropped += 1;
                }
                None => break,
            }
        }
    }

    pub fn fetch(&self, cursor: u64, max: usize) -> FetchOut {
        let mut st = self.st.lock().unwrap();
        if cursor > st.acked {
            st.acked = cursor.min(st.next_seq);
        }
        while st.entries.front().map(|e| e.seq < cursor).unwrap_or(false) {
            let e = st.entries.pop_front().unwrap();
            st.bytes -= e.json.len();
        }
        let mut batches = Vec::new();
        let mut next_cursor = cursor.max(st.entries.front().map(|e| e.seq).unwrap_or(cursor));
        for e in st.entries.iter().take(max.max(1)) {
            if let Ok(raw) = RawValue::from_string(e.json.clone()) {
                batches.push(BatchOut {
                    seq: e.seq,
                    signal: e.signal,
                    payload: raw,
                });
            }
            next_cursor = e.seq + 1;
        }
        FetchOut {
            next_cursor,
            dropped: st.dropped,
            pending: st.entries.len(),
            batches,
        }
    }

    /// True when every batch ever produced has been acknowledged (or dropped).
    pub fn is_drained(&self) -> bool {
        let st = self.st.lock().unwrap();
        st.entries.is_empty() || st.acked >= st.next_seq
    }
}

#[derive(Deserialize)]
struct FetchQuery {
    #[serde(default)]
    cursor: u64,
    #[serde(default = "default_max")]
    max: usize,
}

fn default_max() -> usize {
    100
}

#[derive(Clone)]
struct AppState {
    ring: Arc<Ring>,
    token: Secret,
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn fetch(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FetchQuery>,
) -> Response {
    let ok = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| constant_time_eq(t.as_bytes(), st.token.expose().as_bytes()))
        .unwrap_or(false);
    if !ok || st.token.is_empty() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(st.ring.fetch(q.cursor, q.max.min(1000))).into_response()
}

/// Bind 127.0.0.1:port (0 = ephemeral) and serve in the background.
pub async fn serve(ring: Arc<Ring>, token: Secret, port: u16) -> anyhow::Result<SocketAddr> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let addr = listener.local_addr()?;
    let app = Router::new()
        .route("/v1/telemetry", get(fetch))
        .with_state(AppState { ring, token });
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_cursor_and_eviction() {
        let r = Ring::new(30);
        r.push("traces", "{\"a\":1}".into()); // 7 bytes, seq 0
        r.push("logs", "{\"b\":2}".into()); // seq 1
        let f = r.fetch(0, 10);
        assert_eq!(f.batches.len(), 2);
        assert_eq!(f.next_cursor, 2);
        assert!(!r.is_drained());
        let f = r.fetch(2, 10);
        assert!(f.batches.is_empty());
        assert_eq!(f.pending, 0);
        assert!(r.is_drained());
        // eviction: cap 30 bytes, push 5 x 7 bytes -> oldest dropped
        for _ in 0..5 {
            r.push("logs", "{\"c\":3}".into());
        }
        let f = r.fetch(2, 10);
        assert_eq!(f.dropped, 1);
        assert_eq!(f.batches.len(), 4);
        assert_eq!(f.batches[0].seq, 3);
        assert_eq!(f.next_cursor, 7);
    }

    #[test]
    fn max_limits_batches() {
        let r = Ring::new(1000);
        for _ in 0..5 {
            r.push("logs", "{}".into());
        }
        let f = r.fetch(0, 2);
        assert_eq!(f.batches.len(), 2);
        assert_eq!(f.next_cursor, 2);
        assert_eq!(f.pending, 5);
        let f = r.fetch(2, 2);
        assert_eq!(f.pending, 3);
    }
}
