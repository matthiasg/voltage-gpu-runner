//! Mock services for testing volt-runner without any real infrastructure:
//! hub, OpenAI-compatible engine, OTLP collector, Voltage API, artifact server.

pub mod collector;
pub mod engine;
pub mod hub;
pub mod voltage;

use std::net::SocketAddr;
use std::path::Path;

use axum::Router;
use sha2::{Digest, Sha256};

/// Serve a router on 127.0.0.1 with an ephemeral port.
pub async fn serve(app: Router) -> SocketAddr {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    addr
}

/// Static file server with Range support (for resumable downloads).
pub fn artifact_router(dir: &Path) -> Router {
    Router::new().fallback_service(tower_http::services::ServeDir::new(dir))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn sha256_file(p: &Path) -> String {
    sha256_hex(&std::fs::read(p).unwrap())
}
