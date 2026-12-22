//! The batch lifecycle: download -> verify -> engine -> job loop -> final
//! report -> wipe -> self-delete.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::bundle::{self, Manifest};
use crate::catalog;
use crate::config::{Config, Source};
use crate::download;
use crate::engine::{self, Engine};
use crate::hub::{Hub, Item, Next, ResultMsg, Usage};
use crate::preflight;
use crate::reporter::{Counters, Reporter, RetryPolicy};
use crate::telemetry::{kv_bool, kv_f64, kv_i64, kv_str, SpanGuard, Telemetry};
use crate::terminate::{self, DeleteOutcome};

#[derive(Debug, Clone, PartialEq)]
pub enum EndReason {
    Completed,
    Failed(String),
    MaxRuntime,
    IdleTimeout,
    Signal,
    HubStop,
}

impl EndReason {
    pub fn status(&self) -> &'static str {
        match self {
            EndReason::Completed => "completed",
            EndReason::Failed(_) => "failed",
            EndReason::MaxRuntime => "max_runtime",
            EndReason::IdleTimeout => "idle_timeout",
            EndReason::Signal => "signal",
            EndReason::HubStop => "hub_stop",
        }
    }
    pub fn detail(&self) -> String {
        match self {
            EndReason::Failed(m) => m.clone(),
            other => other.status().to_string(),
        }
    }
}

struct Control {
    cancel: CancellationToken,
    reason: Mutex<Option<EndReason>>,
}

impl Control {
    /// First caller wins.
    fn end(&self, r: EndReason) {
        let mut g = self.reason.lock().unwrap();
        if g.is_none() {
            tracing::warn!(target: "volt_runner", reason = %r.detail(), "ending run");
            *g = Some(r);
        }
        self.cancel.cancel();
    }
    fn reason(&self) -> EndReason {
        self.reason
            .lock()
            .unwrap()
            .clone()
            .unwrap_or(EndReason::Failed("unknown".into()))
    }
}

struct Progress {
    phase: Mutex<&'static str>,
    items_done: AtomicU64,
    items_failed: AtomicU64,
    bytes_downloaded: Arc<AtomicU64>,
    last_activity: Mutex<Instant>,
    started: Instant,
}

impl Progress {
    fn set_phase(&self, p: &'static str) {
        *self.phase.lock().unwrap() = p;
    }
    fn touch(&self) {
        *self.last_activity.lock().unwrap() = Instant::now();
    }
    fn idle_for(&self) -> Duration {
        self.last_activity.lock().unwrap().elapsed()
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn cost_so_far(cfg: &Config, elapsed: Duration) -> Option<f64> {
    cfg.hourly_price.map(|p| p * elapsed.as_secs_f64() / 3600.0)
}

async fn wait_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
        tokio::select! {
            _ = term.recv() => {},
            _ = int.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

struct Shared {
    cfg: Arc<Config>,
    /// Effective worker count (CONCURRENCY, or the catalog model's default).
    concurrency: std::sync::atomic::AtomicUsize,
    runner_id: String,
    tel: Telemetry,
    hub: Hub,
    prog: Arc<Progress>,
    counters: Arc<Counters>,
    ctl: Arc<Control>,
}

fn heartbeat_body(s: &Shared, seq: u64) -> Value {
    let elapsed = s.prog.started.elapsed();
    let cost = cost_so_far(&s.cfg, elapsed).map(|c| {
        json!({
            "hourly_price": s.cfg.hourly_price,
            "currency": s.cfg.price_currency,
            "so_far": c,
        })
    });
    json!({
        "runner_id": s.runner_id,
        "batch_id": s.cfg.batch_id,
        "seq": seq,
        "version": env!("CARGO_PKG_VERSION"),
        "phase": *s.prog.phase.lock().unwrap(),
        "telemetry_mode": s.tel.mode().as_str(),
        "telemetry_pull_addr": s.tel.pull_addr().map(|a| a.to_string()),
        "trace_id": s.tel.trace_id_hex(),
        "items_done": s.prog.items_done.load(Ordering::Relaxed),
        "items_failed": s.prog.items_failed.load(Ordering::Relaxed),
        "results_acked": s.counters.acked.load(Ordering::Relaxed),
        "results_unacked": s.counters.unacked.load(Ordering::Relaxed),
        "results_lost": s.counters.lost.load(Ordering::Relaxed),
        "bytes_downloaded": s.prog.bytes_downloaded.load(Ordering::Relaxed),
        "elapsed_s": elapsed.as_secs_f64(),
        "cost_estimate": cost,
    })
}

fn emit_metrics(s: &Shared) {
    let t = &s.tel;
    let mut m = vec![
        t.gauge("runner.heartbeat", "1", 1.0),
        t.counter(
            "runner.items_done",
            "{item}",
            s.prog.items_done.load(Ordering::Relaxed) as i64,
        ),
        t.counter(
            "runner.items_failed",
            "{item}",
            s.prog.items_failed.load(Ordering::Relaxed) as i64,
        ),
        t.counter(
            "runner.bytes_downloaded",
            "By",
            s.prog.bytes_downloaded.load(Ordering::Relaxed) as i64,
        ),
        t.gauge(
            "runner.results_unacked",
            "{result}",
            s.counters.unacked.load(Ordering::Relaxed) as f64,
        ),
        t.counter(
            "runner.results_lost",
            "{result}",
            s.counters.lost.load(Ordering::Relaxed) as i64,
        ),
    ];
    if let Some(c) = cost_so_far(&s.cfg, s.prog.started.elapsed()) {
        m.push(t.gauge("runner.cost_estimate", &s.cfg.price_currency, c));
    }
    t.metrics(m);
}

async fn heartbeat_loop(s: Arc<Shared>, stop: CancellationToken) {
    let mut seq = 0u64;
    loop {
        let body = heartbeat_body(&s, seq);
        emit_metrics(&s);
        match s.hub.heartbeat(&body).await {
            Ok(reply) if reply.stop => s.ctl.end(EndReason::HubStop),
            Ok(_) => {}
            Err(e) => tracing::warn!(target: "volt_runner", "heartbeat failed: {e:#}"),
        }
        seq += 1;
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep(s.cfg.heartbeat_interval) => {}
        }
    }
}

/// Run the whole lifecycle. Returns the process exit code.
pub async fn run(cfg: Config) -> i32 {
    let cfg = Arc::new(cfg);
    let runner_id = hex::encode(rand::random::<[u8; 8]>());
    let started = Instant::now();
    let started_unix_ms = unix_ms();
    let tel = Telemetry::start(&cfg, &runner_id).await;
    tracing::info!(
        target: "volt_runner",
        runner_id = %runner_id,
        batch = %cfg.batch_id,
        telemetry_mode = tel.mode().as_str(),
        dry_run = cfg.dry_run,
        "volt-runner {} starting",
        env!("CARGO_PKG_VERSION")
    );

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()
        .expect("http client");
    let hub = Hub::new(
        client.clone(),
        &cfg.job_url,
        &cfg.batch_id,
        cfg.runner_token.clone(),
    );
    let ctl = Arc::new(Control {
        cancel: CancellationToken::new(),
        reason: Mutex::new(None),
    });
    let prog = Arc::new(Progress {
        phase: Mutex::new("starting"),
        items_done: AtomicU64::new(0),
        items_failed: AtomicU64::new(0),
        bytes_downloaded: Arc::new(AtomicU64::new(0)),
        last_activity: Mutex::new(Instant::now()),
        started,
    });
    let reporter = Reporter::start(
        hub.clone(),
        RetryPolicy {
            retries: cfg.report_retries,
            base: cfg.report_backoff_base,
            max_delay: cfg.report_backoff_max,
            budget: cfg.report_retry_budget,
        },
        tel.clone(),
    );
    let shared = Arc::new(Shared {
        concurrency: std::sync::atomic::AtomicUsize::new(cfg.concurrency),
        cfg: cfg.clone(),
        runner_id: runner_id.clone(),
        tel: tel.clone(),
        hub: hub.clone(),
        prog: prog.clone(),
        counters: reporter.counters.clone(),
        ctl: ctl.clone(),
    });

    // Heartbeat (first beat immediately, carries the telemetry mode).
    let hb_stop = CancellationToken::new();
    let hb = tokio::spawn(heartbeat_loop(shared.clone(), hb_stop.clone()));

    // Hard limits.
    {
        let ctl = ctl.clone();
        let max = cfg.max_runtime;
        tokio::spawn(async move {
            tokio::time::sleep(max).await;
            ctl.end(EndReason::MaxRuntime);
        });
    }
    {
        let ctl = ctl.clone();
        tokio::spawn(async move {
            wait_signal().await;
            ctl.end(EndReason::Signal);
        });
    }

    // Main pipeline; cancellation drops in-flight work (the hub re-queues
    // unanswered items after its lease timeout).
    let mut engine: Option<Engine> = None;
    let tx = reporter.sender();
    let natural = tokio::select! {
        r = pipeline(&shared, &client, &mut engine, tx) => Some(r),
        _ = ctl.cancel.cancelled() => None,
    };
    if let Some(r) = natural {
        ctl.end(r);
    }
    let reason = ctl.reason();
    if let Some(mut e) = engine.take() {
        prog.set_phase("engine_stop");
        e.stop().await;
    }

    // Flush unacknowledged results.
    prog.set_phase("reporting");
    let flush_window = match reason {
        EndReason::Completed | EndReason::IdleTimeout | EndReason::HubStop => {
            cfg.report_retry_budget + Duration::from_secs(30)
        }
        EndReason::Signal => Duration::from_secs(20).min(cfg.report_retry_budget),
        _ => Duration::from_secs(60).min(cfg.report_retry_budget),
    };
    let summary = reporter.finish(Instant::now() + flush_window).await;

    let mut status = reason.status().to_string();
    if reason == EndReason::Completed && !summary.lost.is_empty() {
        status = "completed_with_lost_results".into();
    }
    let elapsed = started.elapsed();
    let final_body = json!({
        "runner_id": runner_id,
        "batch_id": cfg.batch_id,
        "status": status,
        "reason": reason.detail(),
        "items_done": prog.items_done.load(Ordering::Relaxed),
        "items_failed": prog.items_failed.load(Ordering::Relaxed),
        "results_acked": summary.acked,
        "lost_results": summary.lost,
        "bytes_downloaded": prog.bytes_downloaded.load(Ordering::Relaxed),
        "started_at_unix_ms": started_unix_ms,
        "elapsed_s": elapsed.as_secs_f64(),
        "cost_estimate": cost_so_far(&cfg, elapsed).map(|c| json!({
            "hourly_price": cfg.hourly_price, "currency": cfg.price_currency, "total": c
        })),
        "telemetry_mode": tel.mode().as_str(),
        "trace_id": tel.trace_id_hex(),
        "dry_run": cfg.dry_run,
    });
    prog.set_phase("final");
    {
        let mut span = tel.span("final_report");
        span.attr(kv_str("runner.status", status.clone()));
        let mut ok = false;
        for attempt in 0..4u32 {
            match hub.final_report(&final_body).await {
                Ok(()) => {
                    ok = true;
                    break;
                }
                Err(e) => {
                    tracing::warn!(target: "volt_runner", attempt, "final report failed: {e:#}");
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                }
            }
        }
        if !ok {
            span.error("final report not delivered");
            tracing::error!(target: "volt_runner", "final report could not be delivered: {final_body}");
        }
    }
    hb_stop.cancel();
    let _ = hb.await;
    emit_metrics(&shared);

    // Wipe.
    prog.set_phase("wipe");
    {
        let _span = tel.span("wipe");
        terminate::wipe(&cfg.work_dir, cfg.wipe_mode).await;
    }

    // Telemetry out before the machine disappears.
    tel.finish_root(&status);
    tel.flush(Duration::from_secs(15)).await;
    if !tel.wait_drained(cfg.pull_drain_grace).await {
        tracing::warn!(target: "volt_runner", "pull-mode telemetry not fully drained before delete");
    }

    // Self-delete.
    let outcome = {
        let mut span = tel.span("delete");
        span.attr(kv_bool("dry_run", cfg.dry_run));
        let o = terminate::self_delete(&cfg.delete_settings()).await;
        span.attr(kv_str("delete.outcome", format!("{o:?}")));
        if o == DeleteOutcome::Failed {
            span.error("self-delete failed");
        }
        o
    };
    tel.flush(Duration::from_secs(5)).await;
    tracing::info!(target: "volt_runner", status = %status, delete = ?outcome, "volt-runner done");

    match status.as_str() {
        "completed" => 0,
        "completed_with_lost_results" => 3,
        _ => 1,
    }
}

async fn pipeline(
    s: &Arc<Shared>,
    client: &reqwest::Client,
    engine_slot: &mut Option<Engine>,
    tx: mpsc::UnboundedSender<ResultMsg>,
) -> EndReason {
    let cfg = &s.cfg;
    let tel = &s.tel;
    s.prog.set_phase("download");
    let artifacts_dir = cfg.work_dir.join("artifacts");
    if let Err(e) = tokio::fs::create_dir_all(&artifacts_dir).await {
        return EndReason::Failed(format!("cannot create work dir: {e}"));
    }

    // Manifest (bundle) or plan (catalog + preflight), then artifacts.
    let mut dl = tel.span("download");
    let (manifest, base, trusted_origins) = match obtain_manifest(s, client).await {
        Ok(v) => v,
        Err(e) => {
            dl.error(format!("{e:#}"));
            tracing::error!(target: "volt_runner", "{e:#}");
            return EndReason::Failed(format!("{e:#}"));
        }
    };
    let mut paths: HashMap<String, PathBuf> = HashMap::new();
    for a in &manifest.artifacts {
        let url = match bundle::resolve_url(base.as_ref(), &a.url) {
            Ok(u) => u,
            Err(e) => return EndReason::Failed(format!("artifact {}: {e:#}", a.name)),
        };
        let token = trusted_origins
            .contains(&url.origin())
            .then(|| cfg.runner_token.expose());
        let mut span = tel.child("download.artifact", &dl);
        span.attr(kv_str("artifact.name", a.key()));
        let target_dir = match &a.dir {
            Some(d) => artifacts_dir.join(d),
            None => artifacts_dir.clone(),
        };
        span.attr(kv_i64("artifact.size", a.size as i64));
        let fetched =
            match download::fetch(client, url, token, a, &target_dir, &s.prog.bytes_downloaded)
                .await
            {
                Ok(f) => f,
                Err(e) => {
                    span.error(format!("{e:#}"));
                    dl.error(format!("{e:#}"));
                    return EndReason::Failed(format!("download: {e:#}"));
                }
            };
        span.attr(kv_bool("artifact.cached", fetched.cached));
        drop(span);
        let mut vspan = tel.child("verify", &dl);
        vspan.attr(kv_str("artifact.name", a.name.clone()));
        vspan.attr(kv_str("artifact.sha256", fetched.sha256.clone()));
        let path = match download::verify_and_commit(&fetched, a).await {
            Ok(p) => p,
            Err(e) => {
                vspan.error(format!("{e:#}"));
                dl.error(format!("{e:#}"));
                tracing::error!(target: "volt_runner", "verification failed: {e:#}");
                return EndReason::Failed(format!("verify: {e:#}"));
            }
        };
        drop(vspan);
        let path = if let Some(kind) = &a.unpack {
            let dest = target_dir.join(format!("{}.d", a.name));
            let mut uspan = tel.child("unpack", &dl);
            uspan.attr(kv_str("artifact.name", a.name.clone()));
            if let Err(e) = download::unpack(path.clone(), kind.clone(), dest.clone()).await {
                uspan.error(format!("{e:#}"));
                return EndReason::Failed(format!("unpack {}: {e:#}", a.name));
            }
            dest
        } else {
            path
        };
        tracing::info!(target: "volt_runner", artifact = %a.key(), path = %path.display(), "artifact ready");
        paths.insert(a.key(), path);
    }
    dl.attr(kv_i64(
        "bytes_downloaded",
        s.prog.bytes_downloaded.load(Ordering::Relaxed) as i64,
    ));
    drop(dl);

    // Engine.
    s.prog.set_phase("engine_start");
    let startup_timeout = match manifest.startup_timeout() {
        Ok(t) => t,
        Err(e) => return EndReason::Failed(format!("engine.startup_timeout: {e:#}")),
    };
    {
        let mut span = tel.span("engine_start");
        let e = match engine::spawn(&manifest.engine, &cfg.work_dir, &artifacts_dir, &paths) {
            Ok(e) => e,
            Err(err) => {
                span.error(format!("{err:#}"));
                return EndReason::Failed(format!("engine spawn: {err:#}"));
            }
        };
        span.attr(kv_str("engine.base_url", e.base_url.clone()));
        let e = engine_slot.insert(e);
        if let Err(err) = e.wait_healthy(client, startup_timeout).await {
            span.error(format!("{err:#}"));
            return EndReason::Failed(format!("engine start: {err:#}"));
        }
    }
    tracing::info!(target: "volt_runner", "engine healthy");

    // Job loop.
    s.prog.set_phase("running");
    s.prog.touch();
    let base_url = engine_slot.as_ref().unwrap().base_url.clone();
    let engine_client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .build()
        .expect("http client");
    let mut set = JoinSet::new();
    for i in 0..s.concurrency.load(Ordering::Relaxed) {
        set.spawn(worker(
            i,
            s.clone(),
            engine_client.clone(),
            base_url.clone(),
            tx.clone(),
        ));
    }
    drop(tx);
    let engine = engine_slot.as_mut().unwrap();
    loop {
        tokio::select! {
            st = engine.child.wait() => {
                let msg = match st {
                    Ok(st) => format!("engine exited unexpectedly with {st}"),
                    Err(e) => format!("engine wait failed: {e}"),
                };
                tracing::error!(target: "volt_runner", "{msg}");
                return EndReason::Failed(msg);
            }
            r = set.join_next() => match r {
                None => return EndReason::Completed,
                Some(Ok(WorkerEnd::Done)) => {}
                Some(Ok(WorkerEnd::Idle)) => return EndReason::IdleTimeout,
                Some(Err(e)) => return EndReason::Failed(format!("worker crashed: {e}")),
            }
        }
    }
}

/// Load the bundle manifest, or (catalog mode) run the preflight checks and
/// plan the model. Returns the manifest, the base URL for relative artifact
/// URLs, and the origins the bearer token may be sent to.
async fn obtain_manifest(
    s: &Arc<Shared>,
    client: &reqwest::Client,
) -> anyhow::Result<(Manifest, Option<url::Url>, Vec<url::Origin>)> {
    let cfg = &s.cfg;
    let job_origin = url::Url::parse(&cfg.job_url).ok().map(|u| u.origin());
    match &cfg.source {
        Source::Bundle { url, sha256 } => {
            let (m, base) = bundle::load(client, url, cfg.runner_token.expose(), sha256.as_deref())
                .await
                .map_err(|e| e.context("bundle"))?;
            // The bearer token is only sent to the hub's own origin(s), never
            // to third-party artifact hosts.
            let origins = [Some(cfg.job_url.as_str()), Some(url.as_str())]
                .into_iter()
                .flatten()
                .filter_map(|u| url::Url::parse(u).ok())
                .map(|u| u.origin())
                .collect();
            Ok((m, base, origins))
        }
        Source::Model {
            model,
            catalog: cat_src,
            catalog_sha256,
            fallback,
            facts_file,
        } => {
            // The token goes to the catalog only when it is served by the hub.
            let cat_origin = url::Url::parse(cat_src).ok().map(|u| u.origin());
            let token = (cat_origin.is_some() && cat_origin == job_origin)
                .then(|| cfg.runner_token.expose());
            let cat = catalog::load(client, cat_src, token, catalog_sha256.as_deref())
                .await
                .map_err(|e| e.context("catalog"))?;
            let mut span = s.tel.span("preflight");
            span.attr(kv_str("model", model.clone()));
            let libs = cat
                .cublas
                .as_ref()
                .map(|c| c.libs.clone())
                .unwrap_or_default();
            let facts = match facts_file {
                Some(p) => {
                    tracing::warn!(target: "volt_runner", file = %p.display(), "PREFLIGHT_FACTS_FILE set: using recorded machine facts (testing only)");
                    let text = tokio::fs::read_to_string(p).await?;
                    serde_json::from_str::<preflight::Facts>(&text)?
                }
                None => {
                    let wd = cfg.work_dir.clone();
                    tokio::task::spawn_blocking(move || {
                        preflight::gather(&preflight::SystemProbe, &wd, &libs)
                    })
                    .await?
                    .map_err(|e| {
                        span.error(format!("{e:#}"));
                        e.context("preflight")
                    })?
                }
            };
            if let Some(g) = facts.gpus.first() {
                tracing::info!(target: "volt_runner", gpu = %g.name, driver = %g.driver, compute_cap = %g.compute_cap,
                    vram_mib = g.memory_total_mib, disk_free_gib = facts.disk_free_bytes >> 30,
                    cublas_present = facts.cublas_present, "machine facts");
            }
            let ld = std::env::var("LD_LIBRARY_PATH").ok();
            let p = catalog::plan(&cat, model, &facts, *fallback, ld.as_deref()).map_err(|e| {
                span.error(format!("{e:#}"));
                e.context("preflight")
            })?;
            for n in &p.notes {
                tracing::warn!(target: "volt_runner", "{n}");
            }
            span.attr(kv_str("engine.build", p.build_id.clone()));
            span.attr(kv_bool("engine.fallback", p.fallback_used));
            span.attr(kv_bool("cublas.download", p.cublas_download));
            tracing::info!(target: "volt_runner", model = %p.model, engine = %p.engine, version = %p.engine_version,
                build = %p.build_id, fallback = p.fallback_used, cublas_download = p.cublas_download,
                artifacts = p.manifest.artifacts.len(), disk_needed_gib = p.disk_needed >> 30,
                "preflight passed: engine build {}{}", p.build_id, if p.fallback_used { " (fallback)" } else { "" });
            if !cfg.concurrency_set {
                if let Some(c) = p.concurrency {
                    s.concurrency.store(c.clamp(1, 256), Ordering::Relaxed);
                }
            }
            let origins = job_origin.into_iter().collect();
            Ok((p.manifest, None, origins))
        }
    }
}

enum WorkerEnd {
    Done,
    Idle,
}

async fn worker(
    i: usize,
    s: Arc<Shared>,
    engine_client: reqwest::Client,
    base_url: String,
    tx: mpsc::UnboundedSender<ResultMsg>,
) -> WorkerEnd {
    let mut backoff = Duration::from_millis(500);
    loop {
        let idle_left = s.cfg.idle_timeout.saturating_sub(s.prog.idle_for());
        match s.hub.next(&s.runner_id, i).await {
            Ok(Next::Item(item)) => {
                backoff = Duration::from_millis(500);
                s.prog.touch();
                let msg = process_item(&s, &engine_client, &base_url, item).await;
                s.prog.touch();
                let _ = tx.send(msg);
            }
            Ok(Next::Done) => return WorkerEnd::Done,
            Ok(Next::Wait(d)) => {
                if idle_left.is_zero() {
                    return WorkerEnd::Idle;
                }
                tokio::time::sleep(d.min(idle_left).max(Duration::from_millis(50))).await;
            }
            Err(e) => {
                tracing::warn!(target: "volt_runner", worker = i, "hub /next failed: {e:#}");
                if idle_left.is_zero() {
                    return WorkerEnd::Idle;
                }
                tokio::time::sleep(backoff.min(idle_left)).await;
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
    }
}

fn parse_usage(text: &str) -> Usage {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let u = &v["usage"];
    let g = |k: &str| u[k].as_u64().unwrap_or(0);
    let mut usage = Usage {
        prompt_tokens: g("prompt_tokens"),
        completion_tokens: g("completion_tokens"),
        total_tokens: g("total_tokens"),
    };
    if usage.total_tokens == 0 {
        usage.total_tokens = usage.prompt_tokens + usage.completion_tokens;
    }
    usage
}

async fn process_item(
    s: &Shared,
    client: &reqwest::Client,
    base_url: &str,
    item: Item,
) -> ResultMsg {
    let mut span: SpanGuard = s.tel.span("item");
    span.attr(kv_str("item.id", item.id.clone()));
    span.attr(kv_str(
        "item.kind",
        item.kind.clone().unwrap_or_else(|| "chat".into()),
    ));
    let started_at_unix_ms = unix_ms();
    let t0 = Instant::now();

    let (engine_status, output, error) =
        match engine::endpoint_path(item.kind.as_deref(), item.path.as_deref()) {
            Err(e) => (0u16, String::new(), Some(format!("{e:#}"))),
            Ok(path) => {
                let mut body = item.request.clone();
                if let Some(obj) = body.as_object_mut() {
                    if obj.contains_key("stream") {
                        obj.insert("stream".into(), Value::Bool(false));
                    }
                }
                match client
                    .post(format!("{base_url}{path}"))
                    .timeout(s.cfg.item_timeout)
                    .json(&body)
                    .send()
                    .await
                {
                    Ok(r) => {
                        let st = r.status().as_u16();
                        match r.text().await {
                            Ok(t) if (200..300).contains(&st) => (st, t, None),
                            Ok(t) => (st, t, Some(format!("engine returned HTTP {st}"))),
                            Err(e) => {
                                (st, String::new(), Some(format!("reading engine body: {e}")))
                            }
                        }
                    }
                    Err(e) => (
                        0,
                        String::new(),
                        Some(format!("engine request failed: {e}")),
                    ),
                }
            }
        };
    let duration = t0.elapsed();
    let usage = parse_usage(&output);
    let sha = hex::encode(Sha256::digest(output.as_bytes()));
    let cost = s.cfg.hourly_price.map(|p| {
        p * duration.as_secs_f64() / 3600.0 / s.concurrency.load(Ordering::Relaxed) as f64
    });
    span.attr(kv_i64("engine.status", engine_status as i64));
    span.attr(kv_i64("usage.prompt_tokens", usage.prompt_tokens as i64));
    span.attr(kv_i64(
        "usage.completion_tokens",
        usage.completion_tokens as i64,
    ));
    if let Some(c) = cost {
        span.attr(kv_f64("cost_estimate", c));
    }
    let status = if error.is_none() {
        s.prog.items_done.fetch_add(1, Ordering::Relaxed);
        "ok"
    } else {
        s.prog.items_failed.fetch_add(1, Ordering::Relaxed);
        span.error(error.clone().unwrap_or_default());
        "error"
    };
    ResultMsg {
        runner_id: s.runner_id.clone(),
        item_id: item.id,
        status: status.into(),
        engine_status,
        output,
        output_sha256: sha,
        error,
        usage,
        started_at_unix_ms,
        duration_ms: duration.as_millis() as u64,
        cost_estimate: cost,
    }
}
