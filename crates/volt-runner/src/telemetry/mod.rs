//! Telemetry: OTLP traces, logs and metrics.
//!
//! The runner builds OTLP protobuf messages directly (crate
//! `opentelemetry-proto`) instead of going through the OpenTelemetry SDK
//! pipeline. That keeps one data model for both delivery modes:
//!
//! * **push**: `POST {OTEL_EXPORTER_OTLP_ENDPOINT}/v1/{traces,logs,metrics}`
//!   as `application/x-protobuf` (or `application/json` for `http/json`).
//! * **pull**: the same requests serialized as OTLP/JSON go into a bounded
//!   in-memory ring that the hub drains through a loopback-only, token
//!   protected HTTP endpoint (normally through an SSH tunnel).
//!
//! The mode is chosen at startup by a single probe request and switches from
//! push to pull (one way) if pushing fails at runtime.

mod export;
pub mod layer;
pub mod pull;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
use opentelemetry_proto::tonic::logs::v1::LogRecord;
use opentelemetry_proto::tonic::metrics::v1::number_data_point;
use opentelemetry_proto::tonic::metrics::v1::{
    metric, AggregationTemporality, Gauge, Metric, NumberDataPoint, Sum,
};
use opentelemetry_proto::tonic::trace::v1::{span, status, Span, Status};
use tokio::sync::{mpsc, oneshot};

use crate::config::{Config, OtlpProtocol, Secret};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Push,
    Pull,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Push => "push",
            Mode::Pull => "pull",
        }
    }
}

pub(crate) enum Cmd {
    Span(Span),
    Log(LogRecord),
    Metrics(Vec<Metric>),
    Flush(oneshot::Sender<()>),
}

pub(crate) struct ExportSettings {
    pub endpoint: Option<String>,
    pub headers: Vec<(String, Secret)>,
    pub protocol: OtlpProtocol,
    pub token: Secret,
    pub pull_port: u16,
    pub resource: Vec<KeyValue>,
}

pub(crate) struct Inner {
    tx: mpsc::UnboundedSender<Cmd>,
    mode: AtomicU8,
    pub trace_id: [u8; 16],
    pub root_span_id: [u8; 8],
    pub ring: Arc<pull::Ring>,
    pub pull_addr: Mutex<Option<SocketAddr>>,
    pub settings: ExportSettings,
    start_ns: u64,
}

#[derive(Clone)]
pub struct Telemetry(pub(crate) Arc<Inner>);

static GLOBAL: OnceLock<Telemetry> = OnceLock::new();

/// The telemetry instance used by the tracing layer (if initialised).
pub fn global() -> Option<&'static Telemetry> {
    GLOBAL.get()
}

pub fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

pub fn kv_str(k: &str, v: impl Into<String>) -> KeyValue {
    KeyValue {
        key: k.to_string(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(v.into())),
        }),
    }
}

pub fn kv_i64(k: &str, v: i64) -> KeyValue {
    KeyValue {
        key: k.to_string(),
        value: Some(AnyValue {
            value: Some(any_value::Value::IntValue(v)),
        }),
    }
}

pub fn kv_f64(k: &str, v: f64) -> KeyValue {
    KeyValue {
        key: k.to_string(),
        value: Some(AnyValue {
            value: Some(any_value::Value::DoubleValue(v)),
        }),
    }
}

pub fn kv_bool(k: &str, v: bool) -> KeyValue {
    KeyValue {
        key: k.to_string(),
        value: Some(AnyValue {
            value: Some(any_value::Value::BoolValue(v)),
        }),
    }
}

impl Telemetry {
    /// Probe the OTLP endpoint, pick push or pull mode and start the exporter.
    pub async fn start(cfg: &Config, runner_id: &str) -> Telemetry {
        let resource = vec![
            kv_str("service.name", cfg.service_name.clone()),
            kv_str("service.version", env!("CARGO_PKG_VERSION")),
            kv_str("batch.id", cfg.batch_id.clone()),
            kv_str("runner.id", runner_id.to_string()),
            kv_str(
                "cloud.resource_id",
                cfg.voltage_pod_id.clone().unwrap_or_default(),
            ),
        ];
        let settings = ExportSettings {
            endpoint: cfg.otlp_endpoint.clone(),
            headers: cfg.otlp_headers.clone(),
            protocol: cfg.otlp_protocol,
            token: cfg.runner_token.clone(),
            pull_port: cfg.telemetry_pull_port,
            resource,
        };
        let probe_ok = match &settings.endpoint {
            Some(_) => export::probe(&settings).await,
            None => false,
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            tx,
            mode: AtomicU8::new(if probe_ok { 0 } else { 1 }),
            trace_id: rand::random(),
            root_span_id: rand::random(),
            ring: Arc::new(pull::Ring::new(cfg.telemetry_buffer_bytes)),
            pull_addr: Mutex::new(None),
            settings,
            start_ns: now_ns(),
        });
        let t = Telemetry(inner);
        if !probe_ok {
            if let Err(e) = t.enter_pull_mode().await {
                eprintln!("volt-runner: cannot start telemetry pull endpoint: {e:#}");
            }
        }
        tokio::spawn(export::run(rx, t.clone()));
        let _ = GLOBAL.set(t.clone());
        t
    }

    pub fn mode(&self) -> Mode {
        if self.0.mode.load(Ordering::SeqCst) == 0 {
            Mode::Push
        } else {
            Mode::Pull
        }
    }

    pub fn pull_addr(&self) -> Option<SocketAddr> {
        *self.0.pull_addr.lock().unwrap()
    }

    pub fn trace_id_hex(&self) -> String {
        hex::encode(self.0.trace_id)
    }

    pub(crate) async fn enter_pull_mode(&self) -> anyhow::Result<()> {
        self.0.mode.store(1, Ordering::SeqCst);
        if self.pull_addr().is_some() {
            return Ok(());
        }
        let addr = pull::serve(
            self.0.ring.clone(),
            self.0.settings.token.clone(),
            self.0.settings.pull_port,
        )
        .await?;
        *self.0.pull_addr.lock().unwrap() = Some(addr);
        tracing::warn!(target: "volt_runner", %addr, "telemetry switched to PULL mode");
        Ok(())
    }

    pub(crate) fn send(&self, c: Cmd) {
        let _ = self.0.tx.send(c);
    }

    /// Root span of this run; closed by `finish_root`.
    pub fn span(&self, name: &str) -> SpanGuard {
        SpanGuard::new(self.clone(), name, self.0.root_span_id.to_vec())
    }

    pub fn child(&self, name: &str, parent: &SpanGuard) -> SpanGuard {
        SpanGuard::new(self.clone(), name, parent.span_id.to_vec())
    }

    /// Emit the root span covering the whole run.
    pub fn finish_root(&self, outcome: &str) {
        let s = Span {
            trace_id: self.0.trace_id.to_vec(),
            span_id: self.0.root_span_id.to_vec(),
            name: "runner".into(),
            kind: span::SpanKind::Internal as i32,
            start_time_unix_nano: self.0.start_ns,
            end_time_unix_nano: now_ns(),
            attributes: vec![kv_str("runner.outcome", outcome)],
            ..Default::default()
        };
        self.send(Cmd::Span(s));
    }

    pub fn log(&self, severity: i32, severity_text: &str, body: String, attrs: Vec<KeyValue>) {
        let now = now_ns();
        self.send(Cmd::Log(LogRecord {
            time_unix_nano: now,
            observed_time_unix_nano: now,
            severity_number: severity,
            severity_text: severity_text.to_string(),
            body: Some(AnyValue {
                value: Some(any_value::Value::StringValue(body)),
            }),
            attributes: attrs,
            trace_id: self.0.trace_id.to_vec(),
            ..Default::default()
        }));
    }

    pub fn gauge(&self, name: &str, unit: &str, value: f64) -> Metric {
        Metric {
            name: name.into(),
            unit: unit.into(),
            data: Some(metric::Data::Gauge(Gauge {
                data_points: vec![NumberDataPoint {
                    time_unix_nano: now_ns(),
                    value: Some(number_data_point::Value::AsDouble(value)),
                    ..Default::default()
                }],
            })),
            ..Default::default()
        }
    }

    pub fn counter(&self, name: &str, unit: &str, value: i64) -> Metric {
        Metric {
            name: name.into(),
            unit: unit.into(),
            data: Some(metric::Data::Sum(Sum {
                data_points: vec![NumberDataPoint {
                    start_time_unix_nano: self.0.start_ns,
                    time_unix_nano: now_ns(),
                    value: Some(number_data_point::Value::AsInt(value)),
                    ..Default::default()
                }],
                aggregation_temporality: AggregationTemporality::Cumulative as i32,
                is_monotonic: true,
            })),
            ..Default::default()
        }
    }

    pub fn metrics(&self, m: Vec<Metric>) {
        self.send(Cmd::Metrics(m));
    }

    /// Export everything queued so far (bounded wait).
    pub async fn flush(&self, timeout: Duration) {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::Flush(tx));
        let _ = tokio::time::timeout(timeout, rx).await;
    }

    /// In pull mode: wait until the hub has fetched everything (or `grace`
    /// expires). Returns true if drained.
    pub async fn wait_drained(&self, grace: Duration) -> bool {
        if self.mode() != Mode::Pull {
            return true;
        }
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            self.flush(Duration::from_secs(5)).await;
            if self.0.ring.is_drained() {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

/// A span that is exported when dropped.
pub struct SpanGuard {
    tel: Telemetry,
    span_id: [u8; 8],
    parent: Vec<u8>,
    name: String,
    start: u64,
    attrs: Vec<KeyValue>,
    error: Option<String>,
}

impl SpanGuard {
    fn new(tel: Telemetry, name: &str, parent: Vec<u8>) -> Self {
        SpanGuard {
            tel,
            span_id: rand::random(),
            parent,
            name: name.to_string(),
            start: now_ns(),
            attrs: Vec::new(),
            error: None,
        }
    }
    pub fn attr(&mut self, kv: KeyValue) {
        self.attrs.push(kv);
    }
    pub fn error(&mut self, msg: impl Into<String>) {
        self.error = Some(msg.into());
    }
}

impl Drop for SpanGuard {
    fn drop(&mut self) {
        let status = match &self.error {
            Some(m) => Status {
                message: m.clone(),
                code: status::StatusCode::Error as i32,
            },
            None => Status {
                message: String::new(),
                code: status::StatusCode::Ok as i32,
            },
        };
        let s = Span {
            trace_id: self.tel.0.trace_id.to_vec(),
            span_id: self.span_id.to_vec(),
            parent_span_id: self.parent.clone(),
            name: std::mem::take(&mut self.name),
            kind: span::SpanKind::Internal as i32,
            start_time_unix_nano: self.start,
            end_time_unix_nano: now_ns(),
            attributes: std::mem::take(&mut self.attrs),
            status: Some(status),
            ..Default::default()
        };
        self.tel.send(Cmd::Span(s));
    }
}
