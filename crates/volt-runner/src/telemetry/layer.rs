//! `tracing` layer that forwards the runner's own log events as OTLP logs.

use std::fmt::Write as _;

use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::logs::v1::SeverityNumber;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

use super::{global, kv_str};

pub struct OtlpLogLayer;

#[derive(Default)]
struct Fields {
    message: String,
    attrs: Vec<KeyValue>,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            self.attrs.push(kv_str(field.name(), format!("{value:?}")));
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.attrs.push(kv_str(field.name(), value));
        }
    }
}

pub fn severity(level: &Level) -> (i32, &'static str) {
    match *level {
        Level::ERROR => (SeverityNumber::Error as i32, "ERROR"),
        Level::WARN => (SeverityNumber::Warn as i32, "WARN"),
        Level::INFO => (SeverityNumber::Info as i32, "INFO"),
        Level::DEBUG => (SeverityNumber::Debug as i32, "DEBUG"),
        Level::TRACE => (SeverityNumber::Trace as i32, "TRACE"),
    }
}

impl<S: Subscriber> Layer<S> for OtlpLogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        // Only our own events (never reqwest/hyper internals, avoids feedback loops).
        if !(meta.target().starts_with("volt_runner") || meta.target() == "engine") {
            return;
        }
        let Some(t) = global() else { return };
        let mut f = Fields::default();
        event.record(&mut f);
        f.attrs.push(kv_str("log.target", meta.target()));
        let (sev, text) = severity(meta.level());
        t.log(sev, text, f.message, f.attrs);
    }
}
