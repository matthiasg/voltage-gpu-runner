//! Mock of the single Voltage API call the runner makes:
//! `DELETE /api/volt/pods/{id}` with header `X-API-Key`.

use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::delete;
use axum::{Json, Router};
use serde_json::json;

#[derive(Debug, Clone)]
pub struct DeleteCall {
    pub pod_id: String,
    pub api_key: Option<String>,
}

#[derive(Clone, Default)]
pub struct MockVoltage(pub Arc<Mutex<Vec<DeleteCall>>>);

impl MockVoltage {
    pub fn router(&self) -> Router {
        Router::new()
            .route("/api/volt/pods/{id}", delete(del))
            .with_state(self.clone())
    }
    pub fn calls(&self) -> Vec<DeleteCall> {
        self.0.lock().unwrap().clone()
    }
}

async fn del(
    State(s): State<MockVoltage>,
    Path(id): Path<String>,
    h: HeaderMap,
) -> (StatusCode, Json<serde_json::Value>) {
    let key = h
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    s.0.lock().unwrap().push(DeleteCall {
        pod_id: id.clone(),
        api_key: key.clone(),
    });
    if key.is_none() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "missing key"})),
        );
    }
    (
        StatusCode::OK,
        Json(json!({"id": id, "status": "deleting"})),
    )
}
