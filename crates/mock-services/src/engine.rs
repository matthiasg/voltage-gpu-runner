//! Mock OpenAI-compatible engine: deterministic chat completions and
//! embeddings, a /health endpoint.

use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

pub fn router(model: String) -> Router {
    let m1 = model.clone();
    let m2 = model;
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route(
            "/v1/chat/completions",
            post(move |Json(req): Json<Value>| {
                let model = m1.clone();
                async move {
                    let last = req["messages"]
                        .as_array()
                        .and_then(|a| a.last())
                        .and_then(|m| m["content"].as_str())
                        .unwrap_or("")
                        .to_string();
                    let prompt_tokens = last.split_whitespace().count() as u64;
                    let text = format!("echo: {last}");
                    let completion_tokens = text.split_whitespace().count() as u64;
                    Json(json!({
                        "id": "chatcmpl-mock",
                        "object": "chat.completion",
                        "model": model,
                        "stream_seen": req.get("stream").cloned().unwrap_or(Value::Null),
                        "choices": [{"index": 0, "finish_reason": "stop",
                                     "message": {"role": "assistant", "content": text}}],
                        "usage": {"prompt_tokens": prompt_tokens,
                                  "completion_tokens": completion_tokens,
                                  "total_tokens": prompt_tokens + completion_tokens}
                    }))
                }
            }),
        )
        .route(
            "/v1/embeddings",
            post(move |Json(req): Json<Value>| {
                let model = m2.clone();
                async move {
                    let input = req["input"].as_str().unwrap_or("").to_string();
                    let n = input.len() as f64;
                    Json(json!({
                        "object": "list",
                        "model": model,
                        "data": [{"object": "embedding", "index": 0,
                                  "embedding": [n, n / 2.0, 1.0, 0.0]}],
                        "usage": {"prompt_tokens": input.split_whitespace().count(),
                                  "total_tokens": input.split_whitespace().count()}
                    }))
                }
            }),
        )
}
