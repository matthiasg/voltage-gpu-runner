//! Mock hub implementing the runner protocol (see README "Hub protocol").

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

#[derive(Default)]
pub struct HubState {
    pub token: String,
    pub batch: String,
    pub queue: VecDeque<Value>,
    /// item id -> accepted result body
    pub results: HashMap<String, Value>,
    /// every POST /results: (item id, HTTP status returned)
    pub result_posts: Vec<(String, u16)>,
    /// item id -> number of upcoming result posts to fail with HTTP 500
    pub fail_results: HashMap<String, u32>,
    /// item id -> number of upcoming result posts to answer with a wrong ack sha
    pub bad_ack: HashMap<String, u32>,
    /// reject every result (HTTP 500)
    pub reject_all_results: bool,
    /// answer /next with 202 (nothing yet) forever
    pub always_wait: bool,
    pub next_calls: u64,
    /// the `worker` field of every authorized /next call
    pub next_workers: Vec<u64>,
    pub heartbeats: Vec<Value>,
    pub finals: Vec<Value>,
    pub unauthorized: u64,
    /// reply `stop: true` to heartbeats
    pub stop_on_heartbeat: bool,
}

#[derive(Clone)]
pub struct MockHub(pub Arc<Mutex<HubState>>);

impl MockHub {
    pub fn new(token: &str, batch: &str, items: Vec<Value>) -> Self {
        MockHub(Arc::new(Mutex::new(HubState {
            token: token.into(),
            batch: batch.into(),
            queue: items.into(),
            ..Default::default()
        })))
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/v1/runner/{batch}/next", post(next))
            .route("/v1/runner/{batch}/results", post(results))
            .route("/v1/runner/{batch}/heartbeat", post(heartbeat))
            .route("/v1/runner/{batch}/final", post(final_report))
            .with_state(self.clone())
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, HubState> {
        self.0.lock().unwrap()
    }
}

fn authorized(st: &HubState, headers: &HeaderMap, batch: &str) -> bool {
    let want = format!("Bearer {}", st.token);
    headers.get("authorization").and_then(|v| v.to_str().ok()) == Some(want.as_str())
        && batch == st.batch
}

async fn next(
    State(h): State<MockHub>,
    Path(batch): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let mut st = h.state();
    if !authorized(&st, &headers, &batch) {
        st.unauthorized += 1;
        return StatusCode::UNAUTHORIZED.into_response();
    }
    st.next_calls += 1;
    if let Some(w) = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v["worker"].as_u64())
    {
        st.next_workers.push(w);
    }
    if st.always_wait {
        return (StatusCode::ACCEPTED, [("retry-after", "0.2")]).into_response();
    }
    match st.queue.pop_front() {
        Some(item) => Json(item).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

async fn results(
    State(h): State<MockHub>,
    Path(batch): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut st = h.state();
    if !authorized(&st, &headers, &batch) {
        st.unauthorized += 1;
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let id = body["item_id"].as_str().unwrap_or_default().to_string();
    if st.reject_all_results {
        st.result_posts.push((id, 500));
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Some(n) = st.fail_results.get_mut(&id) {
        if *n > 0 {
            *n -= 1;
            st.result_posts.push((id, 500));
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    // Verify the hash over the exact output bytes.
    let output = body["output"].as_str().unwrap_or_default();
    let sha = crate::sha256_hex(output.as_bytes());
    if body["output_sha256"].as_str() != Some(sha.as_str()) {
        st.result_posts.push((id, 422));
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    }
    if let Some(n) = st.bad_ack.get_mut(&id) {
        if *n > 0 {
            *n -= 1;
            st.result_posts.push((id.clone(), 200));
            return Json(json!({"item_id": id, "sha256": "0".repeat(64)})).into_response();
        }
    }
    st.result_posts.push((id.clone(), 200));
    st.results.insert(id.clone(), body);
    Json(json!({"item_id": id, "sha256": sha})).into_response()
}

async fn heartbeat(
    State(h): State<MockHub>,
    Path(batch): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut st = h.state();
    if !authorized(&st, &headers, &batch) {
        st.unauthorized += 1;
        return StatusCode::UNAUTHORIZED.into_response();
    }
    st.heartbeats.push(body);
    Json(json!({"stop": st.stop_on_heartbeat})).into_response()
}

async fn final_report(
    State(h): State<MockHub>,
    Path(batch): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut st = h.state();
    if !authorized(&st, &headers, &batch) {
        st.unauthorized += 1;
        return StatusCode::UNAUTHORIZED.into_response();
    }
    st.finals.push(body);
    Json(json!({"ok": true})).into_response()
}
