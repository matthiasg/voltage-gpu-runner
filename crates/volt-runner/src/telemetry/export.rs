//! Exporter task: batches records and pushes them, or parks them in the
//! pull ring.

use std::time::Duration;

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::InstrumentationScope;
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::metrics::v1::{Metric, ResourceMetrics, ScopeMetrics};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use prost::Message;
use tokio::sync::mpsc;

use super::{Cmd, ExportSettings, Mode, Telemetry};
use crate::config::OtlpProtocol;

const MAX_BATCH: usize = 512;

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("http client")
}

fn scope() -> Option<InstrumentationScope> {
    Some(InstrumentationScope {
        name: "volt-runner".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        ..Default::default()
    })
}

fn resource(s: &ExportSettings) -> Option<Resource> {
    Some(Resource {
        attributes: s.resource.clone(),
        ..Default::default()
    })
}

/// One encoded batch for one signal.
pub(crate) struct Encoded {
    pub signal: &'static str,
    pub protobuf: Vec<u8>,
    pub json: String,
}

fn encode<M: Message + serde::Serialize>(signal: &'static str, m: &M) -> Encoded {
    Encoded {
        signal,
        protobuf: m.encode_to_vec(),
        json: serde_json::to_string(m).unwrap_or_else(|_| "{}".into()),
    }
}

async fn post(
    c: &reqwest::Client,
    s: &ExportSettings,
    signal: &str,
    e: &Encoded,
) -> anyhow::Result<()> {
    let base = s
        .endpoint
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("no OTLP endpoint"))?;
    let url = format!("{base}/v1/{signal}");
    let (ct, body) = match s.protocol {
        OtlpProtocol::HttpProtobuf => ("application/x-protobuf", e.protobuf.clone()),
        OtlpProtocol::HttpJson => ("application/json", e.json.clone().into_bytes()),
    };
    let mut req = c.post(url).header("content-type", ct).body(body);
    for (k, v) in &s.headers {
        req = req.header(k.as_str(), v.expose());
    }
    let resp = req.send().await?;
    if !resp.status().is_success() {
        anyhow::bail!("collector returned HTTP {}", resp.status());
    }
    Ok(())
}

/// Startup probe: an empty trace export must be accepted.
pub(crate) async fn probe(s: &ExportSettings) -> bool {
    let e = encode("traces", &ExportTraceServiceRequest::default());
    match post(&client(), s, "traces", &e).await {
        Ok(()) => true,
        Err(err) => {
            eprintln!("volt-runner: OTLP probe failed ({err:#}); using pull mode");
            false
        }
    }
}

struct Batch {
    spans: Vec<Span>,
    logs: Vec<LogRecord>,
    metrics: Vec<Metric>,
}

impl Batch {
    fn len(&self) -> usize {
        self.spans.len() + self.logs.len() + self.metrics.len()
    }
    fn take(&mut self, s: &ExportSettings) -> Vec<Encoded> {
        let mut out = Vec::new();
        if !self.spans.is_empty() {
            let req = ExportTraceServiceRequest {
                resource_spans: vec![ResourceSpans {
                    resource: resource(s),
                    scope_spans: vec![ScopeSpans {
                        scope: scope(),
                        spans: std::mem::take(&mut self.spans),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            };
            out.push(encode("traces", &req));
        }
        if !self.logs.is_empty() {
            let req = ExportLogsServiceRequest {
                resource_logs: vec![ResourceLogs {
                    resource: resource(s),
                    scope_logs: vec![ScopeLogs {
                        scope: scope(),
                        log_records: std::mem::take(&mut self.logs),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            };
            out.push(encode("logs", &req));
        }
        if !self.metrics.is_empty() {
            let req = ExportMetricsServiceRequest {
                resource_metrics: vec![ResourceMetrics {
                    resource: resource(s),
                    scope_metrics: vec![ScopeMetrics {
                        scope: scope(),
                        metrics: std::mem::take(&mut self.metrics),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            };
            out.push(encode("metrics", &req));
        }
        out
    }
}

async fn deliver(t: &Telemetry, c: &reqwest::Client, batches: Vec<Encoded>) {
    for e in batches {
        if t.mode() == Mode::Push {
            let mut ok = post(c, &t.0.settings, e.signal, &e).await.is_ok();
            if !ok {
                tokio::time::sleep(Duration::from_secs(1)).await;
                ok = post(c, &t.0.settings, e.signal, &e).await.is_ok();
            }
            if ok {
                continue;
            }
            eprintln!("volt-runner: OTLP push failed twice; switching telemetry to pull mode");
            if let Err(err) = t.enter_pull_mode().await {
                eprintln!("volt-runner: cannot start pull endpoint: {err:#}");
            }
        }
        t.0.ring.push(e.signal, e.json);
    }
}

pub(crate) async fn run(mut rx: mpsc::UnboundedReceiver<Cmd>, t: Telemetry) {
    let c = client();
    let mut b = Batch {
        spans: Vec::new(),
        logs: Vec::new(),
        metrics: Vec::new(),
    };
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                None => {
                    let e = b.take(&t.0.settings);
                    deliver(&t, &c, e).await;
                    break;
                }
                Some(Cmd::Span(s)) => b.spans.push(s),
                Some(Cmd::Log(l)) => b.logs.push(l),
                Some(Cmd::Metrics(m)) => b.metrics.extend(m),
                Some(Cmd::Flush(done)) => {
                    // Drain whatever else is already queued first.
                    while let Ok(c2) = rx.try_recv() {
                        match c2 {
                            Cmd::Span(s) => b.spans.push(s),
                            Cmd::Log(l) => b.logs.push(l),
                            Cmd::Metrics(m) => b.metrics.extend(m),
                            Cmd::Flush(d2) => { let _ = d2.send(()); }
                        }
                    }
                    let e = b.take(&t.0.settings);
                    deliver(&t, &c, e).await;
                    let _ = done.send(());
                }
            },
            _ = tick.tick() => {
                if b.len() > 0 {
                    let e = b.take(&t.0.settings);
                    deliver(&t, &c, e).await;
                }
            }
        }
        if b.len() >= MAX_BATCH {
            let e = b.take(&t.0.settings);
            deliver(&t, &c, e).await;
        }
    }
}
