//! Mock OTLP/HTTP collector: decodes protobuf (or JSON) exports and records
//! span names, log bodies and metric names.

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use axum::Router;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value;
use prost::Message;

#[derive(Default, Debug)]
pub struct Collected {
    pub requests: u64,
    pub auth_headers: Vec<String>,
    pub span_names: Vec<String>,
    pub log_bodies: Vec<String>,
    pub metric_names: Vec<String>,
    pub resource_service_names: Vec<String>,
}

#[derive(Clone, Default)]
pub struct MockCollector(pub Arc<Mutex<Collected>>);

fn decode<M: Message + Default + serde::de::DeserializeOwned>(
    h: &HeaderMap,
    b: &Bytes,
) -> Option<M> {
    let json = h
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.starts_with("application/json"))
        .unwrap_or(false);
    if json {
        serde_json::from_slice(b).ok()
    } else {
        M::decode(b.as_ref()).ok()
    }
}

impl MockCollector {
    pub fn router(&self) -> Router {
        Router::new()
            .route("/v1/traces", post(traces))
            .route("/v1/logs", post(logs))
            .route("/v1/metrics", post(metrics))
            .with_state(self.clone())
    }
    pub fn get(&self) -> std::sync::MutexGuard<'_, Collected> {
        self.0.lock().unwrap()
    }
}

fn note(c: &mut Collected, h: &HeaderMap) {
    c.requests += 1;
    if let Some(a) = h.get("authorization").and_then(|v| v.to_str().ok()) {
        c.auth_headers.push(a.to_string());
    }
}

async fn traces(State(s): State<MockCollector>, h: HeaderMap, b: Bytes) -> &'static str {
    let mut c = s.get();
    note(&mut c, &h);
    if let Some(r) = decode::<ExportTraceServiceRequest>(&h, &b) {
        for rs in r.resource_spans {
            if let Some(res) = rs.resource {
                for kv in res.attributes {
                    if kv.key == "service.name" {
                        if let Some(any_value::Value::StringValue(v)) =
                            kv.value.and_then(|v| v.value)
                        {
                            c.resource_service_names.push(v);
                        }
                    }
                }
            }
            for ss in rs.scope_spans {
                for sp in ss.spans {
                    c.span_names.push(sp.name);
                }
            }
        }
    }
    ""
}

async fn logs(State(s): State<MockCollector>, h: HeaderMap, b: Bytes) -> &'static str {
    let mut c = s.get();
    note(&mut c, &h);
    if let Some(r) = decode::<ExportLogsServiceRequest>(&h, &b) {
        for rl in r.resource_logs {
            for sl in rl.scope_logs {
                for lr in sl.log_records {
                    if let Some(any_value::Value::StringValue(v)) = lr.body.and_then(|b| b.value) {
                        c.log_bodies.push(v);
                    }
                }
            }
        }
    }
    ""
}

async fn metrics(State(s): State<MockCollector>, h: HeaderMap, b: Bytes) -> &'static str {
    let mut c = s.get();
    note(&mut c, &h);
    if let Some(r) = decode::<ExportMetricsServiceRequest>(&h, &b) {
        for rm in r.resource_metrics {
            for sm in rm.scope_metrics {
                for m in sm.metrics {
                    c.metric_names.push(m.name);
                }
            }
        }
    }
    ""
}
