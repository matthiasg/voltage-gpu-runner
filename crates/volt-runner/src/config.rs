//! Runner configuration, read from environment variables (optionally merged
//! from an env file). Every variable is documented in README.md.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};

/// A secret string that never prints its value.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Self {
        Secret(s.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            f.write_str("<empty>")
        } else {
            f.write_str("<redacted>")
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OtlpProtocol {
    HttpProtobuf,
    HttpJson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WipeMode {
    /// Overwrite every file with zeros, then delete.
    Overwrite,
    /// Delete only.
    Delete,
    /// Leave files in place (debugging only).
    None,
}

/// What to do when the CPU lacks the flags of the optimized engine build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineFallback {
    /// Use the catalog's fallback build (the official upstream archive).
    Official,
    /// Abort (preflight failure).
    None,
    /// Always use the fallback build, even on a capable CPU.
    Always,
}

/// Where the engine and artifacts come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A bundle manifest (v0.1 mode).
    Bundle { url: String, sha256: Option<String> },
    /// A model from the catalog.
    Model {
        model: String,
        catalog: String,
        catalog_sha256: Option<String>,
        fallback: EngineFallback,
        /// Test hook: read the preflight facts from this JSON file instead
        /// of probing the machine.
        facts_file: Option<PathBuf>,
    },
}

/// Catalog used when `MODEL` is set and `CATALOG` is not.
pub const DEFAULT_CATALOG: &str =
    "https://github.com/matthiasg/voltage-gpu-runner/releases/latest/download/catalog.json";

#[derive(Debug, Clone)]
pub struct Config {
    pub job_url: String,
    pub runner_token: Secret,
    pub batch_id: String,
    pub source: Source,

    pub otlp_endpoint: Option<String>,
    pub otlp_headers: Vec<(String, Secret)>,
    pub otlp_protocol: OtlpProtocol,
    pub service_name: String,
    pub telemetry_buffer_bytes: usize,
    pub telemetry_pull_port: u16,
    pub pull_drain_grace: Duration,

    pub voltage_api_url: String,
    pub voltage_api_key: Secret,
    pub voltage_pod_id: Option<String>,
    pub dry_run: bool,
    pub shutdown_fallback: bool,

    pub max_runtime: Duration,
    pub idle_timeout: Duration,
    pub report_retries: u32,
    pub report_backoff_base: Duration,
    pub report_backoff_max: Duration,
    pub report_retry_budget: Duration,
    pub heartbeat_interval: Duration,
    pub item_timeout: Duration,
    pub concurrency: usize,
    /// CONCURRENCY was given explicitly (otherwise a catalog model may set it).
    pub concurrency_set: bool,
    pub work_dir: PathBuf,
    pub wipe_mode: WipeMode,
    pub hourly_price: Option<f64>,
    pub price_currency: String,
}

/// Parse a duration: humantime syntax ("90s", "15m", "2h 30m") or a bare
/// number meaning seconds.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    if let Ok(secs) = s.parse::<f64>() {
        if secs < 0.0 || !secs.is_finite() {
            bail!("negative or invalid duration: {s}");
        }
        return Ok(Duration::from_secs_f64(secs));
    }
    humantime::parse_duration(s).map_err(|e| anyhow!("invalid duration {s:?}: {e}"))
}

pub fn parse_bool(s: &str) -> Result<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" | "" => Ok(false),
        other => bail!("invalid boolean {other:?}"),
    }
}

/// Minimal percent-decoding for OTEL_EXPORTER_OTLP_HEADERS values
/// (the OTel spec says values are URL-encoded, e.g. `Bearer%20xyz`).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `key1=value1,key2=value2` (OTEL_EXPORTER_OTLP_HEADERS format).
pub fn parse_otlp_headers(s: &str) -> Result<Vec<(String, Secret)>> {
    let mut out = Vec::new();
    for part in s.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (k, v) = part
            .split_once('=')
            .ok_or_else(|| anyhow!("OTEL_EXPORTER_OTLP_HEADERS entry without '=': {part:?}"))?;
        let k = percent_decode(k.trim());
        if k.is_empty() {
            bail!("OTEL_EXPORTER_OTLP_HEADERS entry with empty key");
        }
        out.push((k, Secret::new(percent_decode(v.trim()))));
    }
    Ok(out)
}

/// Source of variables: a merged map (process env wins over env file).
pub struct Vars(HashMap<String, String>);

impl Vars {
    pub fn from_process_and_file(file: Option<HashMap<String, String>>) -> Self {
        let mut m = file.unwrap_or_default();
        for (k, v) in std::env::vars() {
            m.insert(k, v);
        }
        Vars(m)
    }
    pub fn from_map(m: HashMap<String, String>) -> Self {
        Vars(m)
    }
    pub fn get(&self, k: &str) -> Option<String> {
        self.0
            .get(k)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    fn req(&self, k: &str) -> Result<String> {
        self.get(k)
            .ok_or_else(|| anyhow!("required variable {k} is missing"))
    }
    fn dur(&self, k: &str, default: Duration) -> Result<Duration> {
        match self.get(k) {
            Some(v) => parse_duration(&v).with_context(|| format!("variable {k}")),
            None => Ok(default),
        }
    }
    fn num<T: std::str::FromStr>(&self, k: &str, default: T) -> Result<T>
    where
        T::Err: fmt::Display,
    {
        match self.get(k) {
            Some(v) => v.parse::<T>().map_err(|e| anyhow!("variable {k}: {e}")),
            None => Ok(default),
        }
    }
}

/// Settings needed to self-delete even when the rest of the config is broken.
#[derive(Debug, Clone)]
pub struct DeleteSettings {
    pub voltage_api_url: String,
    pub voltage_api_key: Secret,
    pub voltage_pod_id: Option<String>,
    pub dry_run: bool,
    pub shutdown_fallback: bool,
}

impl DeleteSettings {
    pub fn from_vars(v: &Vars) -> Self {
        DeleteSettings {
            voltage_api_url: v
                .get("VOLTAGE_API_URL")
                .unwrap_or_else(|| "https://api.voltagegpu.com".into()),
            voltage_api_key: Secret::new(v.get("VOLTAGE_API_KEY").unwrap_or_default()),
            voltage_pod_id: v.get("VOLTAGE_POD_ID"),
            // Fail safe: an unparsable DRY_RUN counts as dry run.
            dry_run: v
                .get("DRY_RUN")
                .map(|s| parse_bool(&s).unwrap_or(true))
                .unwrap_or(false),
            shutdown_fallback: v
                .get("SHUTDOWN_FALLBACK")
                .map(|s| parse_bool(&s).unwrap_or(true))
                .unwrap_or(true),
        }
    }
}

impl Config {
    pub fn delete_settings(&self) -> DeleteSettings {
        DeleteSettings {
            voltage_api_url: self.voltage_api_url.clone(),
            voltage_api_key: self.voltage_api_key.clone(),
            voltage_pod_id: self.voltage_pod_id.clone(),
            dry_run: self.dry_run,
            shutdown_fallback: self.shutdown_fallback,
        }
    }

    pub fn from_vars(v: &Vars) -> Result<Config> {
        let job_url = v.req("JOB_URL")?.trim_end_matches('/').to_string();
        url::Url::parse(&job_url).context("JOB_URL is not a valid URL")?;
        let batch_id = v.req("BATCH_ID")?;
        if !batch_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            bail!("BATCH_ID may only contain [A-Za-z0-9._-]");
        }
        let otlp_protocol = match v.get("OTEL_EXPORTER_OTLP_PROTOCOL").as_deref() {
            None | Some("http/protobuf") => OtlpProtocol::HttpProtobuf,
            Some("http/json") => OtlpProtocol::HttpJson,
            Some("grpc") => {
                // Not implemented in v0.1: fall back to http/protobuf on the same endpoint.
                eprintln!("volt-runner: OTEL_EXPORTER_OTLP_PROTOCOL=grpc is not supported in v0.1, using http/protobuf");
                OtlpProtocol::HttpProtobuf
            }
            Some(other) => bail!("unsupported OTEL_EXPORTER_OTLP_PROTOCOL {other:?}"),
        };
        let wipe_mode = match v.get("WIPE_MODE").as_deref() {
            None | Some("overwrite") => WipeMode::Overwrite,
            Some("delete") => WipeMode::Delete,
            Some("none") => WipeMode::None,
            Some(other) => bail!("unsupported WIPE_MODE {other:?}"),
        };
        let hourly_price = match v.get("HOURLY_PRICE") {
            Some(p) => Some(p.parse::<f64>().map_err(|e| anyhow!("HOURLY_PRICE: {e}"))?),
            None => None,
        };
        let del = DeleteSettings::from_vars(v);
        let default_work = if cfg!(target_os = "linux") {
            PathBuf::from("/var/lib/volt-runner")
        } else {
            PathBuf::from("volt-work")
        };
        let source = match (v.get("BUNDLE"), v.get("MODEL")) {
            (Some(_), Some(_)) => bail!("set either BUNDLE or MODEL, not both"),
            (None, None) => bail!("required variable BUNDLE or MODEL is missing"),
            (Some(url), None) => Source::Bundle {
                url,
                sha256: v.get("BUNDLE_SHA256").map(|s| s.to_ascii_lowercase()),
            },
            (None, Some(model)) => {
                if !model
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                {
                    bail!("MODEL may only contain [A-Za-z0-9._-]");
                }
                let fallback = match v.get("ENGINE_FALLBACK").as_deref() {
                    None | Some("official") => EngineFallback::Official,
                    Some("none") => EngineFallback::None,
                    Some("always") => EngineFallback::Always,
                    Some(o) => bail!("unsupported ENGINE_FALLBACK {o:?} (official, none, always)"),
                };
                Source::Model {
                    model,
                    catalog: v.get("CATALOG").unwrap_or_else(|| DEFAULT_CATALOG.into()),
                    catalog_sha256: v.get("CATALOG_SHA256").map(|s| s.to_ascii_lowercase()),
                    fallback,
                    facts_file: v.get("PREFLIGHT_FACTS_FILE").map(PathBuf::from),
                }
            }
        };
        let cfg = Config {
            job_url,
            runner_token: Secret::new(v.req("RUNNER_TOKEN")?),
            batch_id,
            source,
            otlp_endpoint: v
                .get("OTEL_EXPORTER_OTLP_ENDPOINT")
                .map(|s| s.trim_end_matches('/').to_string()),
            otlp_headers: match v.get("OTEL_EXPORTER_OTLP_HEADERS") {
                Some(h) => parse_otlp_headers(&h)?,
                None => Vec::new(),
            },
            otlp_protocol,
            service_name: v
                .get("OTEL_SERVICE_NAME")
                .unwrap_or_else(|| "voltage-gpu-runner".into()),
            telemetry_buffer_bytes: v.num::<usize>("TELEMETRY_BUFFER_MB", 64)?.max(1) * 1024 * 1024,
            telemetry_pull_port: v.num::<u16>("TELEMETRY_PULL_PORT", 4319)?,
            pull_drain_grace: v.dur("PULL_DRAIN_GRACE", Duration::from_secs(120))?,
            voltage_api_url: del.voltage_api_url.trim_end_matches('/').to_string(),
            voltage_api_key: del.voltage_api_key,
            voltage_pod_id: del.voltage_pod_id,
            dry_run: del.dry_run,
            shutdown_fallback: del.shutdown_fallback,
            max_runtime: v.dur("MAX_RUNTIME", Duration::from_secs(6 * 3600))?,
            idle_timeout: v.dur("IDLE_TIMEOUT", Duration::from_secs(15 * 60))?,
            report_retries: v.num::<u32>("REPORT_RETRIES", 5)?,
            report_backoff_base: v.dur("REPORT_BACKOFF_BASE", Duration::from_secs(2))?,
            report_backoff_max: v.dur("REPORT_BACKOFF_MAX", Duration::from_secs(120))?,
            report_retry_budget: v.dur("REPORT_RETRY_BUDGET", Duration::from_secs(600))?,
            heartbeat_interval: v.dur("HEARTBEAT_INTERVAL", Duration::from_secs(60))?,
            item_timeout: v.dur("ITEM_TIMEOUT", Duration::from_secs(600))?,
            concurrency: v.num::<usize>("CONCURRENCY", 1)?.clamp(1, 256),
            concurrency_set: v.get("CONCURRENCY").is_some(),
            work_dir: v.get("WORK_DIR").map(PathBuf::from).unwrap_or(default_work),
            wipe_mode,
            hourly_price,
            price_currency: v
                .get("HOURLY_PRICE_CURRENCY")
                .unwrap_or_else(|| "USD".into()),
        };
        if cfg.heartbeat_interval.is_zero() {
            bail!("HEARTBEAT_INTERVAL must be > 0");
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("1.5").unwrap(), Duration::from_millis(1500));
        assert_eq!(parse_duration("15m").unwrap(), Duration::from_secs(900));
        assert_eq!(parse_duration("2h 30m").unwrap(), Duration::from_secs(9000));
        assert!(parse_duration("-1").is_err());
        assert!(parse_duration("soon").is_err());
    }

    #[test]
    fn otlp_headers() {
        let h = parse_otlp_headers("authorization=Bearer%20abc, x-scope = team1 ,").unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].0, "authorization");
        assert_eq!(h[0].1.expose(), "Bearer abc");
        assert_eq!(h[1].0, "x-scope");
        assert_eq!(h[1].1.expose(), "team1");
        assert!(parse_otlp_headers("novalue").is_err());
        // a value containing '=' keeps everything after the first '='
        let h = parse_otlp_headers("k=a=b").unwrap();
        assert_eq!(h[0].1.expose(), "a=b");
    }

    #[test]
    fn secret_debug_is_redacted() {
        let s = Secret::new("hunter2");
        assert_eq!(format!("{s:?}"), "<redacted>");
    }

    #[test]
    fn config_minimal_and_missing() {
        let mut m = HashMap::new();
        m.insert("JOB_URL".into(), "https://hub.example/".into());
        m.insert("RUNNER_TOKEN".into(), "t".into());
        m.insert("BATCH_ID".into(), "b-1".into());
        m.insert("BUNDLE".into(), "https://hub.example/bundle.json".into());
        let c = Config::from_vars(&Vars::from_map(m.clone())).unwrap();
        assert_eq!(c.job_url, "https://hub.example");
        assert_eq!(c.report_retries, 5);
        assert_eq!(c.heartbeat_interval, Duration::from_secs(60));
        assert_eq!(c.service_name, "voltage-gpu-runner");
        assert!(!c.dry_run);
        m.remove("RUNNER_TOKEN");
        assert!(Config::from_vars(&Vars::from_map(m)).is_err());
    }

    #[test]
    fn model_source() {
        let mut m = HashMap::new();
        m.insert("JOB_URL".into(), "https://hub.example".into());
        m.insert("RUNNER_TOKEN".into(), "t".into());
        m.insert("BATCH_ID".into(), "b-1".into());
        m.insert("MODEL".into(), "nano".into());
        let c = Config::from_vars(&Vars::from_map(m.clone())).unwrap();
        match &c.source {
            Source::Model {
                model,
                catalog,
                fallback,
                ..
            } => {
                assert_eq!(model, "nano");
                assert_eq!(catalog, DEFAULT_CATALOG);
                assert_eq!(*fallback, EngineFallback::Official);
            }
            other => panic!("{other:?}"),
        }
        assert!(!c.concurrency_set);
        let mut m2 = m.clone();
        m2.insert("ENGINE_FALLBACK".into(), "none".into());
        m2.insert("CONCURRENCY".into(), "3".into());
        let c = Config::from_vars(&Vars::from_map(m2)).unwrap();
        assert!(c.concurrency_set);
        assert!(matches!(
            c.source,
            Source::Model {
                fallback: EngineFallback::None,
                ..
            }
        ));
        let mut bad = m.clone();
        bad.insert("ENGINE_FALLBACK".into(), "maybe".into());
        assert!(Config::from_vars(&Vars::from_map(bad)).is_err());
        let mut both = m.clone();
        both.insert("BUNDLE".into(), "https://hub.example/b.json".into());
        assert!(Config::from_vars(&Vars::from_map(both)).is_err());
        let mut evil = m;
        evil.insert("MODEL".into(), "../x".into());
        assert!(Config::from_vars(&Vars::from_map(evil)).is_err());
    }

    #[test]
    fn dry_run_fail_safe() {
        let mut m = HashMap::new();
        m.insert("DRY_RUN".into(), "maybe".into());
        assert!(DeleteSettings::from_vars(&Vars::from_map(m)).dry_run);
    }
}
