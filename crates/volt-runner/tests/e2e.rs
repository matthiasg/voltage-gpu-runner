//! End-to-end tests: the real `volt-runner` binary against in-process mocks
//! (hub, artifact server, OTLP collector, Voltage API) and the `mock-engine`
//! binary served as a downloadable artifact.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use serde_json::{json, Value};

use mock_services::collector::MockCollector;
use mock_services::hub::MockHub;
use mock_services::voltage::MockVoltage;
use mock_services::{artifact_router, serve, sha256_hex};

const TOKEN: &str = "tok-test";
const BATCH: &str = "batch-1";
const ENGINE_NAME: &str = if cfg!(windows) {
    "mock-engine.exe"
} else {
    "mock-engine"
};

fn runner_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_volt-runner"))
}

/// The mock-engine binary lives next to volt-runner in the target dir.
fn mock_engine_bin() -> PathBuf {
    let p = runner_bin().parent().unwrap().join(ENGINE_NAME);
    if !p.exists() {
        let st = std::process::Command::new(env!("CARGO"))
            .args([
                "build",
                "-j",
                "4",
                "-p",
                "mock-services",
                "--bin",
                "mock-engine",
            ])
            .status()
            .expect("cargo build mock-engine");
        assert!(st.success(), "building mock-engine failed");
    }
    assert!(p.exists(), "mock-engine not found at {}", p.display());
    p
}

fn free_closed_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn items() -> Vec<Value> {
    vec![
        json!({"id": "item-0", "kind": "chat", "request": {"model": "m", "messages": [{"role": "user", "content": "hello there"}]}}),
        json!({"id": "item-1", "kind": "chat", "request": {"model": "m", "stream": true, "messages": [{"role": "user", "content": "stream please"}]}}),
        json!({"id": "item-2", "request": {"model": "m", "messages": [{"role": "user", "content": "third one here"}]}}),
        json!({"id": "item-3", "kind": "embeddings", "request": {"model": "e", "input": "embed me"}}),
        json!({"id": "item-4", "path": "/v1/embeddings", "request": {"model": "e", "input": "and me too"}}),
    ]
}

struct Harness {
    dir: PathBuf,
    work_dir: PathBuf,
    hub: MockHub,
    hub_url: String,
    voltage: MockVoltage,
    voltage_url: String,
    collector: MockCollector,
    collector_url: String,
    bundle_url: String,
    model_bytes: Vec<u8>,
}

impl Harness {
    /// `corrupt_model`: manifest declares a wrong sha256 for the model.
    async fn new(name: &str, corrupt_model: bool) -> Harness {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join("e2e")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        let art = dir.join("artifacts-src");
        let work_dir = dir.join("work");
        std::fs::create_dir_all(&art).unwrap();

        // engine
        std::fs::copy(mock_engine_bin(), art.join(ENGINE_NAME)).unwrap();
        let engine_bytes = std::fs::read(art.join(ENGINE_NAME)).unwrap();
        // model: 3 MiB deterministic
        let model_bytes: Vec<u8> = (0..3 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(art.join("model.bin"), &model_bytes).unwrap();
        // tuning archive
        let mut tar_gz = Vec::new();
        {
            let enc = flate2::write::GzEncoder::new(&mut tar_gz, flate2::Compression::default());
            let mut b = tar::Builder::new(enc);
            let data = br#"{"tile": 128}"#;
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, "tuning/config.json", &data[..])
                .unwrap();
            b.into_inner().unwrap().finish().unwrap().flush().unwrap();
        }
        std::fs::write(art.join("tuning.tar.gz"), &tar_gz).unwrap();

        let model_sha = if corrupt_model {
            "ab".repeat(32)
        } else {
            sha256_hex(&model_bytes)
        };
        let manifest = json!({
            "schema": 1,
            "artifacts": [
                {"name": ENGINE_NAME, "url": ENGINE_NAME, "sha256": sha256_hex(&engine_bytes),
                 "size": engine_bytes.len(), "executable": true},
                {"name": "model.bin", "url": "model.bin", "sha256": model_sha, "size": model_bytes.len()},
                {"name": "tuning.tar.gz", "url": "tuning.tar.gz", "sha256": sha256_hex(&tar_gz),
                 "size": tar_gz.len(), "unpack": "tar.gz"}
            ],
            "engine": {
                "command": [format!("{{artifact:{ENGINE_NAME}}}"), "--port", "{port}", "--model", "{artifact:model.bin}"],
                "env": {"TUNING_DIR": "{artifact:tuning.tar.gz}"},
                "port": 0,
                "health_url": "http://127.0.0.1:{port}/health",
                "startup_timeout": "60s"
            }
        });
        std::fs::write(
            art.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let art_addr = serve(artifact_router(&art)).await;
        let hub = MockHub::new(TOKEN, BATCH, items());
        let hub_addr = serve(hub.router()).await;
        let voltage = MockVoltage::default();
        let voltage_addr = serve(voltage.router()).await;
        let collector = MockCollector::default();
        let collector_addr = serve(collector.router()).await;

        Harness {
            dir,
            work_dir,
            hub,
            hub_url: format!("http://{hub_addr}"),
            voltage,
            voltage_url: format!("http://{voltage_addr}"),
            collector,
            collector_url: format!("http://{collector_addr}"),
            bundle_url: format!("http://{art_addr}/manifest.json"),
            model_bytes,
        }
    }

    fn command(&self, extra: &[(&str, String)]) -> tokio::process::Command {
        let mut c = tokio::process::Command::new(runner_bin());
        for k in [
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "OTEL_EXPORTER_OTLP_HEADERS",
            "OTEL_EXPORTER_OTLP_PROTOCOL",
            "OTEL_SERVICE_NAME",
            "DRY_RUN",
            "HOURLY_PRICE",
        ] {
            c.env_remove(k);
        }
        let base: Vec<(&str, String)> = vec![
            ("JOB_URL", self.hub_url.clone()),
            ("RUNNER_TOKEN", TOKEN.into()),
            ("BATCH_ID", BATCH.into()),
            ("BUNDLE", self.bundle_url.clone()),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", self.collector_url.clone()),
            (
                "OTEL_EXPORTER_OTLP_HEADERS",
                "authorization=Bearer%20otlp-secret".into(),
            ),
            ("VOLTAGE_API_URL", self.voltage_url.clone()),
            ("VOLTAGE_API_KEY", "volt-key".into()),
            ("VOLTAGE_POD_ID", "pod-123".into()),
            ("HEARTBEAT_INTERVAL", "1s".into()),
            ("WORK_DIR", self.work_dir.display().to_string()),
            ("REPORT_BACKOFF_BASE", "50ms".into()),
            ("REPORT_BACKOFF_MAX", "200ms".into()),
            ("IDLE_TIMEOUT", "30s".into()),
            ("MAX_RUNTIME", "90s".into()),
            ("TELEMETRY_PULL_PORT", "0".into()),
            ("PULL_DRAIN_GRACE", "2s".into()),
            ("HOURLY_PRICE", "3.6".into()),
            ("SHUTDOWN_FALLBACK", "false".into()),
            ("RUST_LOG", "info".into()),
        ];
        for (k, v) in base.into_iter().chain(extra.iter().cloned()) {
            c.env(k, v);
        }
        c.kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        c
    }

    async fn run(&self, extra: &[(&str, String)]) -> Output {
        let child = self.command(extra).spawn().expect("spawn volt-runner");
        let out = tokio::time::timeout(Duration::from_secs(120), child.wait_with_output())
            .await
            .expect("volt-runner timed out")
            .expect("volt-runner output");
        dump(&self.dir, &out);
        out
    }
}

fn dump(dir: &Path, out: &Output) {
    let _ = std::fs::write(dir.join("runner.stderr.log"), &out.stderr);
    let _ = std::fs::write(dir.join("runner.stdout.log"), &out.stdout);
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn happy_path_push_telemetry_resume_and_self_delete() {
    let h = Harness::new("happy", false).await;
    // Pre-seed a partial model download to exercise resume.
    std::fs::create_dir_all(h.work_dir.join("artifacts")).unwrap();
    std::fs::write(
        h.work_dir.join("artifacts").join("model.bin.part"),
        &h.model_bytes[..1024 * 1024],
    )
    .unwrap();

    let out = h.run(&[]).await;
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{err}");
    assert!(err.contains("resuming download"), "no resume in log");
    assert!(
        err.contains("tuning.tar.gz.d"),
        "tuning archive not unpacked"
    );

    {
        let st = h.hub.state();
        assert_eq!(st.results.len(), 5);
        assert_eq!(st.unauthorized, 0);
        for (id, r) in &st.results {
            assert_eq!(r["status"], "ok", "{id}: {r}");
            let out: Value = serde_json::from_str(r["output"].as_str().unwrap()).unwrap();
            assert!(
                r["usage"]["total_tokens"].as_u64().unwrap() > 0,
                "{id} usage"
            );
            assert!(r["cost_estimate"].as_f64().is_some());
            if id == "item-1" {
                assert_eq!(
                    out["stream_seen"],
                    json!(false),
                    "stream must be forced off"
                );
            }
            if id == "item-3" || id == "item-4" {
                assert_eq!(out["object"], "list");
            }
        }
        let hb0 = &st.heartbeats[0];
        assert_eq!(hb0["seq"], 0);
        assert_eq!(hb0["telemetry_mode"], "push");
        assert_eq!(st.finals.len(), 1);
        let f = &st.finals[0];
        assert_eq!(f["status"], "completed", "{f}");
        assert_eq!(f["results_acked"], 5);
        assert_eq!(f["lost_results"], json!([]));
        assert!(f["cost_estimate"]["total"].as_f64().unwrap() > 0.0);
        // 2 MiB resumed + engine + tuning (the 1 MiB pre-seeded part is not re-downloaded).
        // Exact, from the served files: the debug mock-engine is ~4 MB on Windows but far
        // larger on Linux (debug info), so a fixed bound does not work on both.
        let src = h.dir.join("artifacts-src");
        let served: u64 = [ENGINE_NAME, "model.bin", "tuning.tar.gz"]
            .iter()
            .map(|n| std::fs::metadata(src.join(n)).unwrap().len())
            .sum();
        assert_eq!(
            f["bytes_downloaded"].as_u64().unwrap(),
            served - 1024 * 1024
        );
    }

    let calls = h.voltage.calls();
    assert_eq!(calls.len(), 1, "exactly one DELETE expected");
    assert_eq!(calls[0].pod_id, "pod-123");
    assert_eq!(calls[0].api_key.as_deref(), Some("volt-key"));
    assert!(!h.work_dir.exists(), "work dir must be wiped");

    let c = h.collector.get();
    for name in [
        "download",
        "download.artifact",
        "verify",
        "unpack",
        "engine_start",
        "item",
        "report",
        "final_report",
        "wipe",
        "runner",
        "delete",
    ] {
        assert!(
            c.span_names.iter().any(|n| n == name),
            "span {name} missing: {:?}",
            c.span_names
        );
    }
    assert_eq!(c.span_names.iter().filter(|n| *n == "item").count(), 5);
    for m in [
        "runner.heartbeat",
        "runner.items_done",
        "runner.bytes_downloaded",
        "runner.cost_estimate",
    ] {
        assert!(c.metric_names.iter().any(|n| n == m), "metric {m} missing");
    }
    assert!(
        c.log_bodies
            .iter()
            .any(|l| l.contains("mock-engine: listening")),
        "engine output not in OTLP logs"
    );
    assert!(c.auth_headers.iter().all(|a| a == "Bearer otlp-secret"));
    assert!(c
        .resource_service_names
        .iter()
        .all(|s| s == "voltage-gpu-runner"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_checksum_aborts_reports_and_deletes() {
    let h = Harness::new("badsha", true).await;
    let out = h.run(&[]).await;
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "stderr:\n{err}");
    let st = h.hub.state();
    assert_eq!(
        st.next_calls, 0,
        "no job may be fetched after a failed verify"
    );
    assert_eq!(st.finals.len(), 1);
    assert_eq!(st.finals[0]["status"], "failed");
    assert!(
        st.finals[0]["reason"]
            .as_str()
            .unwrap()
            .contains("sha256 mismatch"),
        "{}",
        st.finals[0]
    );
    assert!(!err.contains("starting engine"));
    let calls = h.voltage.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].pod_id, "pod-123");
    assert!(!h.work_dir.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unacked_results_are_retried() {
    let h = Harness::new("retry", false).await;
    {
        let mut st = h.hub.state();
        st.fail_results.insert("item-2".into(), 2); // two HTTP 500s
        st.bad_ack.insert("item-4".into(), 1); // one ack with the wrong sha
    }
    let out = h.run(&[]).await;
    assert_eq!(out.status.code(), Some(0), "stderr:\n{}", stderr(&out));
    let st = h.hub.state();
    assert_eq!(st.results.len(), 5);
    let posts2: Vec<u16> = st
        .result_posts
        .iter()
        .filter(|(i, _)| i == "item-2")
        .map(|(_, s)| *s)
        .collect();
    assert_eq!(posts2, vec![500, 500, 200]);
    let posts4 = st
        .result_posts
        .iter()
        .filter(|(i, _)| i == "item-4")
        .count();
    assert_eq!(posts4, 2, "bad ack must trigger a re-post");
    assert_eq!(st.finals[0]["status"], "completed");
    assert_eq!(st.finals[0]["lost_results"], json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn results_lost_after_retries_still_deletes() {
    let h = Harness::new("lost", false).await;
    h.hub.state().reject_all_results = true;
    let out = h.run(&[("REPORT_RETRIES", "2".into())]).await;
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(3), "stderr:\n{err}");
    assert!(err.contains("RESULT LOST"));
    let st = h.hub.state();
    // 1 initial + 2 retries per item
    assert_eq!(st.result_posts.len(), 15);
    assert_eq!(st.finals[0]["status"], "completed_with_lost_results");
    assert_eq!(st.finals[0]["lost_results"].as_array().unwrap().len(), 5);
    assert_eq!(h.voltage.calls().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_mode_when_collector_down_and_dry_run() {
    let h = Harness::new("pull", false).await;
    let dead = format!("http://127.0.0.1:{}", free_closed_port());
    let child = h
        .command(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", dead),
            ("DRY_RUN", "1".into()),
            ("PULL_DRAIN_GRACE", "30s".into()),
        ])
        .spawn()
        .unwrap();

    // Find the pull endpoint from the heartbeat.
    let mut addr = None;
    for _ in 0..200 {
        if let Some(a) = h
            .hub
            .state()
            .heartbeats
            .first()
            .and_then(|hb| hb["telemetry_pull_addr"].as_str().map(String::from))
        {
            addr = Some(a);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let addr = addr.expect("no telemetry_pull_addr in heartbeat");
    assert_eq!(h.hub.state().heartbeats[0]["telemetry_mode"], "pull");

    let client = reqwest::Client::new();
    let url = format!("http://{addr}/v1/telemetry");
    let r = client.get(&url).bearer_auth("wrong").send().await.unwrap();
    assert_eq!(r.status().as_u16(), 401);
    let r = client.get(&url).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 401);

    // Drain like the hub would (through an SSH tunnel in production).
    let mut cursor = 0u64;
    let mut spans: Vec<String> = Vec::new();
    let mut signals = std::collections::HashSet::new();
    let waiter = tokio::spawn(async move { child.wait_with_output().await });
    loop {
        match client
            .get(format!("{url}?cursor={cursor}&max=50"))
            .bearer_auth(TOKEN)
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => {
                let v: Value = r.json().await.unwrap();
                for b in v["batches"].as_array().unwrap() {
                    signals.insert(b["signal"].as_str().unwrap().to_string());
                    if b["signal"] == "traces" {
                        for rs in b["payload"]["resourceSpans"].as_array().unwrap() {
                            for ss in rs["scopeSpans"].as_array().unwrap() {
                                for sp in ss["spans"].as_array().unwrap() {
                                    spans.push(sp["name"].as_str().unwrap().to_string());
                                    assert_eq!(
                                        sp["traceId"].as_str().unwrap().len(),
                                        32,
                                        "hex trace id"
                                    );
                                }
                            }
                        }
                    }
                }
                cursor = v["next_cursor"].as_u64().unwrap();
            }
            _ => {}
        }
        if waiter.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let out = tokio::time::timeout(Duration::from_secs(60), waiter)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    dump(&h.dir, &out);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(0), "stderr:\n{err}");
    assert!(err.contains("DRY_RUN: would DELETE"), "dry-run log missing");
    assert!(
        h.voltage.calls().is_empty(),
        "DRY_RUN must never call the Voltage API"
    );
    assert!(
        !err.contains("pull-mode telemetry not fully drained"),
        "runner did not see the drain"
    );
    for name in [
        "download",
        "verify",
        "engine_start",
        "item",
        "report",
        "final_report",
        "wipe",
    ] {
        assert!(
            spans.iter().any(|n| n == name),
            "span {name} missing in pull data: {spans:?}"
        );
    }
    assert!(
        signals.contains("logs") && signals.contains("metrics"),
        "{signals:?}"
    );
    assert_eq!(h.collector.get().requests, 0);
    assert_eq!(h.hub.state().results.len(), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_timeout_ends_run() {
    let h = Harness::new("idle", false).await;
    h.hub.state().always_wait = true;
    let out = h.run(&[("IDLE_TIMEOUT", "2s".into())]).await;
    assert_eq!(out.status.code(), Some(1), "stderr:\n{}", stderr(&out));
    let st = h.hub.state();
    assert_eq!(st.finals[0]["status"], "idle_timeout");
    assert!(st.next_calls > 2);
    assert_eq!(h.voltage.calls().len(), 1);
    assert!(!h.work_dir.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_runtime_ends_run() {
    let h = Harness::new("maxrt", false).await;
    h.hub.state().always_wait = true;
    let out = h
        .run(&[("MAX_RUNTIME", "4s".into()), ("IDLE_TIMEOUT", "60s".into())])
        .await;
    assert_eq!(out.status.code(), Some(1), "stderr:\n{}", stderr(&out));
    assert_eq!(h.hub.state().finals[0]["status"], "max_runtime");
    assert_eq!(h.voltage.calls().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hub_can_request_stop() {
    let h = Harness::new("hubstop", false).await;
    {
        let mut st = h.hub.state();
        st.always_wait = true;
        st.stop_on_heartbeat = true;
    }
    let out = h.run(&[]).await;
    assert_eq!(out.status.code(), Some(1), "stderr:\n{}", stderr(&out));
    assert_eq!(h.hub.state().finals[0]["status"], "hub_stop");
    assert_eq!(h.voltage.calls().len(), 1);
}

#[test]
fn env_file_check_config_redacts_and_consumes() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("e2e")
        .join("envfile");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("runner.env");
    std::fs::write(
        &f,
        "# test\nJOB_URL=https://hub.example\nRUNNER_TOKEN=super-secret-token\nBATCH_ID=b1\n\
         BUNDLE=https://hub.example/b1/manifest.json\nVOLTAGE_API_KEY='volt-secret'\n\
         OTEL_EXPORTER_OTLP_HEADERS=authorization=Bearer%20otlp-secret\n",
    )
    .unwrap();
    let out = std::process::Command::new(runner_bin())
        .args([
            "--env-file",
            f.to_str().unwrap(),
            "--consume-env-file",
            "--check-config",
        ])
        .env_remove("RUNNER_TOKEN")
        .env_remove("VOLTAGE_API_KEY")
        .env_remove("OTEL_EXPORTER_OTLP_HEADERS")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("https://hub.example"));
    assert!(stdout.contains("<redacted>"));
    for secret in ["super-secret-token", "volt-secret", "otlp-secret"] {
        assert!(
            !stdout.contains(secret),
            "secret {secret} leaked in --check-config"
        );
    }
    assert!(!f.exists(), "--consume-env-file must delete the file");
}
